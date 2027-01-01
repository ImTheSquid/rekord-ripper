//! Add, remove and reorder playlist entries, and create playlists.
//!
//! Writes what rekordbox 7.2.10 was measured writing. An entry's `ID` and
//! `UUID` are two uuid4s. Live entries are numbered 1..n without gaps, and a
//! removed entry is tombstoned (`rb_local_deleted = 1`) keeping its `TrackNo`.
//! A new playlist goes first among its siblings. `rb_data_status` marks what
//! sync has yet to send: 0 for a new row, 257 for a changed one, 258 for a
//! deleted one; sync puts back 256. Every changed row gets a USN, and the
//! playlist's node in `masterPlaylists6.xml` is created or touched.
//!
//! An [`Edit`] is planned against the current rows and applied in one
//! transaction that re-plans first, so a stale edit fails rather than landing
//! somewhere else. Each applied edit carries its inverse, which is the undo.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::analysis::random_numeric_id;
use crate::db::{MasterDb, db_string, now_db_string};
use crate::playlist_xml;

/// `djmdPlaylist.Attribute` for a folder.
const FOLDER: i64 = 1;
/// `djmdPlaylist.ParentID` at the top level.
const ROOT: &str = "root";

/// One change to the playlists.
///
/// Tracks are named by `djmdContent.ID`, never by entry: undoing a removal
/// writes new entries, and an older undo must still find its tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    /// Tracks not already in the playlist, placed before `before`'s first
    /// entry, or at the end.
    Insert {
        playlist: String,
        tracks: Vec<String>,
        before: Option<String>,
    },
    /// Every live entry of these tracks.
    Remove {
        playlist: String,
        tracks: Vec<String>,
    },
    /// Tracks put back at 1-based positions, duplicates kept. Undoes a `Remove`.
    Restore {
        playlist: String,
        slots: Vec<(usize, String)>,
    },
    /// Every live track in its new order, a duplicated track once per entry.
    Order {
        playlist: String,
        tracks: Vec<String>,
    },
    Create {
        name: String,
        parent: Option<String>,
    },
    /// Undoes a `Create`. Refused once the playlist holds tracks.
    Delete { playlist: String, uuid: String },
    /// Delete a playlist and its entries, as rekordbox does. The tracks stay
    /// in the library. `uuid`, when given, must still match.
    Discard {
        playlist: String,
        uuid: Option<String>,
    },
    /// A discarded playlist made again at its 1-based place among its
    /// siblings, holding `tracks` in order. Undoes a `Discard`.
    Recreate {
        name: String,
        parent: Option<String>,
        position: usize,
        tracks: Vec<String>,
    },
    /// Reorder a playlist or folder among siblings, or move it into another
    /// folder (`parent = None` is top level, `before = None` is the end).
    MovePlaylist {
        playlist: String,
        parent: Option<String>,
        before: Option<String>,
    },
    /// Rename a playlist or folder in place.
    RenamePlaylist { playlist: String, name: String },
}

impl Edit {
    /// The playlist this edits, or the folder a `Create` goes into.
    pub fn playlist(&self) -> Option<&str> {
        match self {
            Edit::Insert { playlist, .. }
            | Edit::Remove { playlist, .. }
            | Edit::Restore { playlist, .. }
            | Edit::Order { playlist, .. }
            | Edit::Delete { playlist, .. }
            | Edit::Discard { playlist, .. }
            | Edit::MovePlaylist { playlist, .. }
            | Edit::RenamePlaylist { playlist, .. } => Some(playlist),
            Edit::Create { parent, .. } | Edit::Recreate { parent, .. } => parent.as_deref(),
        }
    }
}

/// A playlist whose tracks are about to change gets its node touched.
fn touch(playlist: &str, writes: &[Write]) -> Option<playlist_xml::Change> {
    (!writes.is_empty()).then(|| playlist_xml::Change::Touch {
        id: playlist.to_string(),
    })
}

/// Where `plan_move` puts the tracks.
pub enum Dest<'a> {
    /// Before this track's first entry; `None` is the end.
    Before(Option<&'a str>),
    /// 0-based position among the tracks not being moved.
    Index(usize),
}

/// What an edit will write, worked out against the current rows.
#[derive(Debug)]
pub struct Plan {
    /// One line, for a notice.
    pub summary: String,
    /// One line per track touched or skipped, for the CLI.
    pub lines: Vec<String>,
    pub inverse: Edit,
    /// The new playlist's ID, for a `Create`.
    pub created: Option<String>,
    /// Set by [`apply`] when the database was written but the playlist file
    /// was not.
    pub xml_failed: Option<String>,
    writes: Vec<Write>,
    xml: Option<playlist_xml::Change>,
}

impl Plan {
    pub fn is_noop(&self) -> bool {
        self.writes.is_empty()
    }
}

#[derive(Debug)]
enum Write {
    NewEntry {
        id: String,
        uuid: String,
        playlist: String,
        content: String,
        track_no: i64,
    },
    TrackNo {
        id: String,
        track_no: i64,
    },
    DropEntry {
        id: String,
    },
    NewPlaylist {
        id: String,
        uuid: String,
        name: String,
        parent: String,
        seq: i64,
    },
    Seq {
        id: String,
        seq: i64,
    },
    ParentAndSeq {
        id: String,
        parent: String,
        seq: i64,
    },
    RenamePlaylist {
        id: String,
        name: String,
    },
    DropPlaylist {
        id: String,
    },
}

const ENTRY_COLUMNS: &[&str] = &[
    "ID",
    "PlaylistID",
    "ContentID",
    "TrackNo",
    "UUID",
    "rb_data_status",
    "rb_local_data_status",
    "rb_local_deleted",
    "rb_local_synced",
    "usn",
    "rb_local_usn",
    "created_at",
    "updated_at",
];

const PLAYLIST_COLUMNS: &[&str] = &[
    "ID",
    "Seq",
    "Name",
    "ImagePath",
    "Attribute",
    "ParentID",
    "SmartList",
    "UUID",
    "rb_data_status",
    "rb_local_data_status",
    "rb_local_deleted",
    "rb_local_synced",
    "usn",
    "rb_local_usn",
    "created_at",
    "updated_at",
];

/// Refuse a database whose playlist tables lack a column this module writes.
pub fn check_schema(db: &MasterDb) -> Result<()> {
    let mut problems = Vec::new();
    for (table, wanted) in [
        ("djmdSongPlaylist", ENTRY_COLUMNS),
        ("djmdPlaylist", PLAYLIST_COLUMNS),
    ] {
        let missing = crate::import::missing_columns(db, table, wanted)?;
        if !missing.is_empty() {
            problems.push(format!("{table} has no {}", missing.join(", ")));
        }
    }
    if !problems.is_empty() {
        bail!("unsupported playlist schema: {}", problems.join("; "));
    }
    Ok(())
}

/// Move the first entry of each of `tracks`, keeping their relative order.
pub fn plan_move(db: &MasterDb, playlist: &str, tracks: &[String], dest: Dest<'_>) -> Result<Edit> {
    let live = live_entries(db, playlist)?;
    let wanted: HashSet<&str> = tracks.iter().map(String::as_str).collect();
    let mut taken = HashSet::new();
    let (moved, rest): (Vec<&Entry>, Vec<&Entry>) = live
        .iter()
        .partition(|e| wanted.contains(e.content.as_str()) && taken.insert(e.content.as_str()));
    let at = match dest {
        Dest::Before(None) => rest.len(),
        Dest::Before(Some(before)) => match rest.iter().position(|e| e.content == before) {
            Some(i) => i,
            None => {
                bail!("track {before} is not in the playlist, or is one of the tracks being moved")
            }
        },
        Dest::Index(i) => i.min(rest.len()),
    };
    let tracks = rest[..at]
        .iter()
        .chain(&moved)
        .chain(&rest[at..])
        .map(|e| e.content.clone())
        .collect();
    Ok(Edit::Order {
        playlist: playlist.to_string(),
        tracks,
    })
}

/// Work out what `edit` writes, without writing it.
pub fn plan(db: &MasterDb, edit: &Edit) -> Result<Plan> {
    match edit {
        Edit::Insert {
            playlist,
            tracks,
            before,
        } => plan_insert(db, playlist, tracks, before.as_deref()),
        Edit::Remove { playlist, tracks } => plan_drop(db, playlist, tracks),
        Edit::Restore { playlist, slots } => plan_restore(db, playlist, slots),
        Edit::Order { playlist, tracks } => plan_order(db, playlist, tracks),
        Edit::Create { name, parent } => plan_new(db, name, parent.as_deref(), 0, None),
        Edit::Recreate {
            name,
            parent,
            position,
            tracks,
        } => plan_new(
            db,
            name,
            parent.as_deref(),
            position.saturating_sub(1),
            Some(tracks),
        ),
        Edit::Delete { playlist, uuid } => plan_drop_playlist(db, playlist, Some(uuid), false),
        Edit::Discard { playlist, uuid } => plan_drop_playlist(db, playlist, uuid.as_deref(), true),
        Edit::MovePlaylist {
            playlist,
            parent,
            before,
        } => plan_move_playlist(db, playlist, parent.as_deref(), before.as_deref()),
        Edit::RenamePlaylist { playlist, name } => plan_rename_playlist(db, playlist, name),
    }
}

/// Re-plan `edit` against the rows as they are now and write it, in one
/// transaction. The caller takes the backup and runs the rekordbox preflight.
pub fn apply(db: &MasterDb, edit: &Edit) -> Result<Plan> {
    check_schema(db)?;
    // Immediate, so nothing changes between reading the rows and the USN and
    // writing them.
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate)?;
    let mut plan = plan(db, edit)?;
    if plan.is_noop() {
        return Ok(plan);
    }
    let at = chrono::Utc::now();
    let now = db_string(at);
    let mut usn = db.read_local_usn()?;
    for w in &plan.writes {
        usn += 1;
        write(&tx, w, usn, &now)?;
    }
    db.write_local_usn(usn)?;
    tx.commit()?;
    // After the commit: the rows are valid without the node, and the next
    // edit to the playlist writes it again.
    if let Some(change) = &plan.xml
        && let Err(e) = playlist_xml::apply(&db.app_dir, change, at.timestamp_millis())
    {
        plan.xml_failed = Some(format!("{e:#}"));
    }
    Ok(plan)
}

fn write(tx: &Transaction<'_>, w: &Write, usn: i64, now: &str) -> Result<()> {
    let changed = match w {
        Write::NewEntry {
            id,
            uuid,
            playlist,
            content,
            track_no,
        } => tx.execute(
            "INSERT INTO djmdSongPlaylist
               (ID, PlaylistID, ContentID, TrackNo, UUID,
                rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                usn, rb_local_usn, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, 0, NULL, ?6, ?7, ?7)",
            params![id, playlist, content, track_no, uuid, usn, now],
        )?,
        Write::TrackNo { id, track_no } => tx.execute(
            "UPDATE djmdSongPlaylist
             SET TrackNo = ?2, rb_data_status = CASE rb_data_status WHEN 256 THEN 257 ELSE rb_data_status END,
                 rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, track_no, usn, now],
        )?,
        Write::DropEntry { id } => tx.execute(
            "UPDATE djmdSongPlaylist
             SET rb_local_deleted = 1, rb_data_status = 258, rb_local_synced = 0,
                 rb_local_usn = ?2, updated_at = ?3
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, usn, now],
        )?,
        Write::NewPlaylist {
            id,
            uuid,
            name,
            parent,
            seq,
        } => tx.execute(
            "INSERT INTO djmdPlaylist
               (ID, Seq, Name, ImagePath, Attribute, ParentID, SmartList, UUID,
                rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
                usn, rb_local_usn, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, 0, ?4, NULL, ?5, 0, 0, 0, 0, NULL, ?6, ?7, ?7)",
            params![id, seq, name, parent, uuid, usn, now],
        )?,
        Write::Seq { id, seq } => tx.execute(
            "UPDATE djmdPlaylist
             SET Seq = ?2, rb_data_status = CASE rb_data_status WHEN 256 THEN 257 ELSE rb_data_status END,
                 rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, seq, usn, now],
        )?,
        Write::ParentAndSeq { id, parent, seq } => tx.execute(
            "UPDATE djmdPlaylist
             SET ParentID = ?2, Seq = ?3,
                 rb_data_status = CASE rb_data_status WHEN 256 THEN 257 ELSE rb_data_status END,
                 rb_local_synced = 0, rb_local_usn = ?4, updated_at = ?5
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, parent, seq, usn, now],
        )?,
        Write::RenamePlaylist { id, name } => tx.execute(
            "UPDATE djmdPlaylist
             SET Name = ?2,
                 rb_data_status = CASE rb_data_status WHEN 256 THEN 257 ELSE rb_data_status END,
                 rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, name, usn, now],
        )?,
        Write::DropPlaylist { id } => tx.execute(
            "UPDATE djmdPlaylist
             SET rb_local_deleted = 1, rb_data_status = 258, rb_local_synced = 0,
                 rb_local_usn = ?2, updated_at = ?3
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            params![id, usn, now],
        )?,
    };
    if changed != 1 {
        bail!("expected to write one row for {w:?}, wrote {changed}; nothing was changed");
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct Entry {
    id: String,
    content: String,
    track_no: Option<i64>,
}

/// Live entries in playlist order. `rowid` breaks a `TrackNo` tie.
fn live_entries(db: &MasterDb, playlist: &str) -> Result<Vec<Entry>> {
    let mut stmt = db.conn.prepare(
        "SELECT ID, ContentID, TrackNo FROM djmdSongPlaylist
         WHERE PlaylistID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
         ORDER BY TrackNo, rowid",
    )?;
    let rows = stmt
        .query_map([playlist], |r| {
            Ok(Entry {
                id: r.get(0)?,
                content: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                track_no: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

struct Node {
    name: String,
    attribute: Option<i64>,
    smart: bool,
    parent: String,
    uuid: Option<String>,
}

fn live_node(db: &MasterDb, id: &str) -> Result<Option<Node>> {
    Ok(db
        .conn
        .query_row(
            "SELECT Name, Attribute, SmartList, ParentID, UUID FROM djmdPlaylist
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            [id],
            |r| {
                Ok(Node {
                    name: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    attribute: r.get(1)?,
                    smart: r
                        .get::<_, Option<String>>(2)?
                        .is_some_and(|s| !s.is_empty()),
                    parent: r
                        .get::<_, Option<String>>(3)?
                        .unwrap_or_else(|| ROOT.to_string()),
                    uuid: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// The path rekordbox shows for `id`, for messages.
fn path(db: &MasterDb, id: &str) -> Result<String> {
    Ok(crate::playlists::names_by_id(db)?
        .remove(id)
        .unwrap_or_else(|| id.to_string()))
}

/// A playlist that holds entries: live, not a folder, not smart.
fn editable(db: &MasterDb, id: &str) -> Result<String> {
    let Some(node) = live_node(db, id)? else {
        bail!("playlist {id} is not in the library");
    };
    let path = path(db, id)?;
    if node.attribute == Some(FOLDER) {
        bail!("{path} is a folder; pick a playlist inside it");
    }
    if node.smart {
        bail!("{path} is a smart playlist; rekordbox fills it from its rules");
    }
    Ok(path)
}

/// A slot in a playlist's new order.
enum Slot<'a> {
    Old(&'a Entry),
    New(String),
}

/// Number `order` 1..n: renumber old entries that moved, insert new ones.
fn number(playlist: &str, order: &[Slot<'_>], writes: &mut Vec<Write>) {
    for (i, slot) in order.iter().enumerate() {
        let track_no = i as i64 + 1;
        match slot {
            Slot::Old(e) if e.track_no == Some(track_no) => {}
            Slot::Old(e) => writes.push(Write::TrackNo {
                id: e.id.clone(),
                track_no,
            }),
            Slot::New(content) => {
                writes.push(Write::NewEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    uuid: uuid::Uuid::new_v4().to_string(),
                    playlist: playlist.to_string(),
                    content: content.clone(),
                    track_no,
                });
            }
        }
    }
}

/// "Artist — Title" for each track that exists, live or not.
fn labels(db: &MasterDb, ids: impl IntoIterator<Item = String>) -> Result<HashMap<String, String>> {
    let mut stmt = db.conn.prepare(
        "SELECT c.Title, a.Name FROM djmdContent c
         LEFT JOIN djmdArtist a ON a.ID = c.ArtistID WHERE c.ID = ?1",
    )?;
    let mut out = HashMap::new();
    for id in ids {
        let found: Option<(Option<String>, Option<String>)> = stmt
            .query_row([&id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((title, artist)) = found {
            let title = title.unwrap_or_default();
            let label = match artist.filter(|a| !a.is_empty()) {
                Some(artist) => format!("{artist} — {title}"),
                None => title,
            };
            out.insert(id, label);
        }
    }
    Ok(out)
}

fn live_track(db: &MasterDb, id: &str) -> Result<bool> {
    Ok(db
        .conn
        .query_row(
            "SELECT 1 FROM djmdContent
             WHERE ID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn tracks(n: usize) -> String {
    if n == 1 {
        "1 track".into()
    } else {
        format!("{n} tracks")
    }
}

fn plan_insert(
    db: &MasterDb,
    playlist: &str,
    wanted: &[String],
    before: Option<&str>,
) -> Result<Plan> {
    let path = editable(db, playlist)?;
    let live = live_entries(db, playlist)?;
    let present: HashSet<&str> = live.iter().map(|e| e.content.as_str()).collect();
    let names = labels(db, wanted.iter().cloned())?;
    let name = |id: &str| {
        names
            .get(id)
            .cloned()
            .unwrap_or_else(|| format!("track {id}"))
    };

    let mut seen = HashSet::new();
    let mut adding = Vec::new();
    let mut lines = Vec::new();
    let (mut already, mut gone) = (0, 0);
    for id in wanted {
        if !seen.insert(id.as_str()) {
            continue;
        }
        if present.contains(id.as_str()) {
            already += 1;
            lines.push(format!("  = {}  (already there)", name(id)));
        } else if !live_track(db, id)? {
            gone += 1;
            lines.push(format!("  ? {}  (not in the library)", name(id)));
        } else {
            lines.push(format!("  + {}", name(id)));
            adding.push(id.clone());
        }
    }

    let at = match before {
        None => live.len(),
        Some(b) => match live.iter().position(|e| e.content == b) {
            Some(i) => i,
            None => bail!("{} is no longer in {path}; nothing was changed", name(b)),
        },
    };
    let order: Vec<Slot<'_>> = live[..at]
        .iter()
        .map(Slot::Old)
        .chain(adding.iter().cloned().map(Slot::New))
        .chain(live[at..].iter().map(Slot::Old))
        .collect();
    let mut writes = Vec::new();
    if !adding.is_empty() {
        number(playlist, &order, &mut writes);
    }

    let mut summary = if adding.is_empty() {
        format!("Nothing to add to {path}")
    } else {
        format!("Added {} to {path}", tracks(adding.len()))
    };
    if already > 0 {
        summary.push_str(&format!("; {} already there", tracks(already)));
    }
    if gone > 0 {
        summary.push_str(&format!("; {} not in the library", tracks(gone)));
    }
    Ok(Plan {
        summary,
        lines,
        inverse: Edit::Remove {
            playlist: playlist.to_string(),
            tracks: adding,
        },
        created: None,
        xml_failed: None,
        xml: touch(playlist, &writes),
        writes,
    })
}

fn plan_drop(db: &MasterDb, playlist: &str, wanted: &[String]) -> Result<Plan> {
    let path = editable(db, playlist)?;
    let live = live_entries(db, playlist)?;
    let dropping: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let present: HashSet<&str> = live.iter().map(|e| e.content.as_str()).collect();
    if let Some(stale) = dropping.iter().find(|c| !present.contains(*c)) {
        let name = labels(db, [stale.to_string()])?
            .remove(*stale)
            .unwrap_or_else(|| format!("track {stale}"));
        bail!("{name} is no longer in {path}; nothing was changed");
    }

    let mut writes: Vec<Write> = live
        .iter()
        .filter(|e| dropping.contains(e.content.as_str()))
        .map(|e| Write::DropEntry { id: e.id.clone() })
        .collect();
    let slots: Vec<(usize, String)> = live
        .iter()
        .enumerate()
        .filter(|(_, e)| dropping.contains(e.content.as_str()))
        .map(|(i, e)| (i + 1, e.content.clone()))
        .collect();
    let order: Vec<Slot<'_>> = live
        .iter()
        .filter(|e| !dropping.contains(e.content.as_str()))
        .map(Slot::Old)
        .collect();
    if !writes.is_empty() {
        number(playlist, &order, &mut writes);
    }

    let names = labels(db, slots.iter().map(|(_, c)| c.clone()))?;
    let lines = slots
        .iter()
        .map(|(_, c)| {
            format!(
                "  - {}",
                names
                    .get(c)
                    .cloned()
                    .unwrap_or_else(|| format!("track {c}"))
            )
        })
        .collect();
    let distinct: HashSet<&str> = slots.iter().map(|(_, c)| c.as_str()).collect();
    let summary = if slots.is_empty() {
        format!("Nothing to remove from {path}")
    } else {
        format!("Removed {} from {path}", tracks(distinct.len()))
    };
    Ok(Plan {
        summary,
        lines,
        inverse: Edit::Restore {
            playlist: playlist.to_string(),
            slots,
        },
        created: None,
        xml_failed: None,
        xml: touch(playlist, &writes),
        writes,
    })
}

fn plan_restore(db: &MasterDb, playlist: &str, slots: &[(usize, String)]) -> Result<Plan> {
    let path = editable(db, playlist)?;
    let live = live_entries(db, playlist)?;
    let mut sorted = slots.to_vec();
    sorted.sort_by_key(|(pos, _)| *pos);
    let names = labels(db, sorted.iter().map(|(_, c)| c.clone()))?;

    let mut order: Vec<Slot<'_>> = live.iter().map(Slot::Old).collect();
    let mut lines = Vec::new();
    let mut restored: Vec<String> = Vec::new();
    for (pos, content) in &sorted {
        let name = names
            .get(content)
            .cloned()
            .unwrap_or_else(|| format!("track {content}"));
        if !live_track(db, content)? {
            lines.push(format!("  ? {name}  (not in the library)"));
            continue;
        }
        order.insert(
            pos.saturating_sub(1).min(order.len()),
            Slot::New(content.clone()),
        );
        lines.push(format!("  + {name}"));
        if !restored.contains(content) {
            restored.push(content.clone());
        }
    }
    let mut writes = Vec::new();
    if !restored.is_empty() {
        number(playlist, &order, &mut writes);
    }
    Ok(Plan {
        summary: format!("Restored {} to {path}", tracks(restored.len())),
        lines,
        inverse: Edit::Remove {
            playlist: playlist.to_string(),
            tracks: restored,
        },
        created: None,
        xml_failed: None,
        xml: touch(playlist, &writes),
        writes,
    })
}

fn plan_order(db: &MasterDb, playlist: &str, wanted: &[String]) -> Result<Plan> {
    let path = editable(db, playlist)?;
    let live = live_entries(db, playlist)?;
    // Each track's entries in their current order; a duplicated track's
    // copies keep their relative order.
    let mut queues: HashMap<&str, std::collections::VecDeque<(usize, &Entry)>> = HashMap::new();
    for (i, e) in live.iter().enumerate() {
        queues
            .entry(e.content.as_str())
            .or_default()
            .push_back((i, e));
    }
    let stale = || anyhow!("{path} changed; order aborted");
    let mut placed: Vec<(usize, &Entry)> = Vec::with_capacity(wanted.len());
    for c in wanted {
        placed.push(
            queues
                .get_mut(c.as_str())
                .and_then(|q| q.pop_front())
                .ok_or_else(stale)?,
        );
    }
    if placed.len() != live.len() {
        return Err(stale());
    }

    let order: Vec<Slot<'_>> = placed.iter().map(|(_, e)| Slot::Old(e)).collect();
    let mut writes = Vec::new();
    number(playlist, &order, &mut writes);

    let names = labels(db, live.iter().map(|e| e.content.clone()))?;
    let lines = placed
        .iter()
        .enumerate()
        .filter(|(i, (was, _))| was != i)
        .map(|(i, (was, e))| {
            let c = &e.content;
            format!(
                "  {:>4} → {:<4} {}",
                was + 1,
                i + 1,
                names
                    .get(c)
                    .cloned()
                    .unwrap_or_else(|| format!("track {c}"))
            )
        })
        .collect();
    let summary = if writes.is_empty() {
        format!("{path} is already in that order")
    } else {
        format!("Reordered {path}")
    };
    Ok(Plan {
        summary,
        lines,
        inverse: Edit::Order {
            playlist: playlist.to_string(),
            tracks: live.iter().map(|e| e.content.clone()).collect(),
        },
        created: None,
        xml_failed: None,
        xml: touch(playlist, &writes),
        writes,
    })
}

/// Live children of `parent`, as (ID, Name, Seq).
fn siblings(db: &MasterDb, parent: &str) -> Result<Vec<(String, String, Option<i64>)>> {
    let mut stmt = db.conn.prepare(
        "SELECT ID, Name, Seq FROM djmdPlaylist
         WHERE ParentID = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
         ORDER BY Seq, rowid",
    )?;
    let rows = stmt
        .query_map([parent], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get(2)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// A new playlist at 0-based place `at` among its siblings: first for a
/// `Create`, as rekordbox puts it. With `tracks`, a `Recreate`.
fn plan_new(
    db: &MasterDb,
    name: &str,
    parent: Option<&str>,
    at: usize,
    tracks: Option<&[String]>,
) -> Result<Plan> {
    let name = name.trim();
    if name.is_empty() {
        bail!("a playlist needs a name");
    }
    let (parent_id, where_) = match parent {
        None => (ROOT.to_string(), String::new()),
        Some(p) => {
            let Some(node) = live_node(db, p)? else {
                bail!("folder {p} is not in the library");
            };
            let path = path(db, p)?;
            if node.attribute != Some(FOLDER) {
                bail!("{path} is a playlist, not a folder");
            }
            (p.to_string(), format!("{path}/"))
        }
    };
    let siblings = siblings(db, &parent_id)?;
    if siblings
        .iter()
        .any(|(_, n, _)| n.eq_ignore_ascii_case(name))
    {
        bail!("{where_}{name} already exists");
    }
    let at = at.min(siblings.len());
    let mut writes: Vec<Write> = siblings
        .into_iter()
        .enumerate()
        .filter_map(|(i, (id, _, seq))| {
            let want = if i < at { i } else { i + 1 } as i64 + 1;
            (seq != Some(want)).then_some(Write::Seq { id, seq: want })
        })
        .collect();
    let id = db.unused_id("djmdPlaylist", random_numeric_id)?;
    let uuid = uuid::Uuid::new_v4().to_string();
    writes.push(Write::NewPlaylist {
        id: id.clone(),
        uuid: uuid.clone(),
        name: name.to_string(),
        parent: parent_id,
        seq: at as i64 + 1,
    });

    let mut lines = Vec::new();
    let (summary, inverse) = match tracks {
        None => (
            format!("Created playlist {where_}{name}"),
            Edit::Delete {
                playlist: id.clone(),
                uuid,
            },
        ),
        Some(tracks) => {
            let names = labels(db, tracks.iter().cloned())?;
            let mut order = Vec::new();
            for content in tracks {
                let label = names
                    .get(content)
                    .cloned()
                    .unwrap_or_else(|| format!("track {content}"));
                if live_track(db, content)? {
                    lines.push(format!("  + {label}"));
                    order.push(Slot::New(content.clone()));
                } else {
                    lines.push(format!("  ? {label}  (not in the library)"));
                }
            }
            let held = order.len();
            number(&id, &order, &mut writes);
            (
                format!("Restored playlist {where_}{name} ({})", self::tracks(held)),
                Edit::Discard {
                    playlist: id.clone(),
                    uuid: Some(uuid),
                },
            )
        }
    };
    Ok(Plan {
        summary,
        lines,
        inverse,
        created: Some(id.clone()),
        xml_failed: None,
        writes,
        xml: Some(playlist_xml::Change::Add {
            id,
            parent: parent.map(str::to_string),
        }),
    })
}

/// Tombstone a playlist, as rekordbox does: the row, then its entries, then
/// the later siblings move up. `with_tracks` false refuses one that holds any.
fn plan_drop_playlist(
    db: &MasterDb,
    playlist: &str,
    uuid: Option<&str>,
    with_tracks: bool,
) -> Result<Plan> {
    let Some(node) = live_node(db, playlist)? else {
        bail!("playlist {playlist} is not in the library");
    };
    let path = path(db, playlist)?;
    if uuid.is_some_and(|u| node.uuid.as_deref() != Some(u)) {
        bail!("{path} is no longer the playlist it was; nothing was changed");
    }
    if node.attribute == Some(FOLDER) {
        bail!("{path} is a folder; only playlists can be deleted here");
    }
    if node.smart {
        bail!("{path} is a smart playlist; delete it in rekordbox");
    }
    let held = live_entries(db, playlist)?;
    if !with_tracks && !held.is_empty() {
        bail!("{path} holds {} now; remove them first", tracks(held.len()));
    }

    let mut writes = vec![Write::DropPlaylist {
        id: playlist.to_string(),
    }];
    writes.extend(held.iter().map(|e| Write::DropEntry { id: e.id.clone() }));
    let siblings = siblings(db, &node.parent)?;
    let position = siblings
        .iter()
        .position(|(id, _, _)| id == playlist)
        .unwrap_or(0)
        + 1;
    for (i, (id, _, seq)) in siblings
        .into_iter()
        .filter(|(id, _, _)| id != playlist)
        .enumerate()
    {
        let want = i as i64 + 1;
        if seq != Some(want) {
            writes.push(Write::Seq { id, seq: want });
        }
    }

    let parent = (node.parent != ROOT).then_some(node.parent);
    let (summary, inverse) = if with_tracks {
        (
            if held.is_empty() {
                format!("Deleted playlist {path}")
            } else {
                format!("Deleted playlist {path}, which held {}", tracks(held.len()))
            },
            Edit::Recreate {
                name: node.name,
                parent,
                position,
                tracks: held.into_iter().map(|e| e.content).collect(),
            },
        )
    } else {
        (
            format!("Deleted playlist {path}"),
            Edit::Create {
                name: node.name,
                parent,
            },
        )
    };
    Ok(Plan {
        summary,
        lines: Vec::new(),
        inverse,
        created: None,
        xml_failed: None,
        // rekordbox leaves a deleted playlist's node in place.
        xml: None,
        writes,
    })
}

/// Rename a playlist or folder in place.
fn plan_rename_playlist(db: &MasterDb, playlist: &str, name: &str) -> Result<Plan> {
    let name = name.trim();
    if name.is_empty() {
        bail!("a playlist needs a name");
    }
    let Some(node) = live_node(db, playlist)? else {
        bail!("playlist {playlist} is not in the library");
    };
    let kind = if node.attribute == Some(FOLDER) {
        "folder"
    } else {
        "playlist"
    };
    let inverse = Edit::RenamePlaylist {
        playlist: playlist.to_string(),
        name: node.name.clone(),
    };
    if node.name == name {
        return Ok(Plan {
            summary: format!("{kind} is already named {name}"),
            lines: Vec::new(),
            inverse,
            created: None,
            xml_failed: None,
            xml: None,
            writes: Vec::new(),
        });
    }
    let sibs = siblings(db, &node.parent)?;
    if sibs
        .iter()
        .any(|(id, n, _)| id != playlist && n.eq_ignore_ascii_case(name))
    {
        bail!("a {kind} named {name} already exists here");
    }
    let writes = vec![Write::RenamePlaylist {
        id: playlist.to_string(),
        name: name.to_string(),
    }];
    let xml = touch(playlist, &writes);
    Ok(Plan {
        summary: format!("Renamed {kind} {} to {name}", node.name),
        lines: Vec::new(),
        inverse,
        created: None,
        xml_failed: None,
        xml,
        writes,
    })
}

/// Reorder a playlist or folder among siblings, or move it into/out of a folder.
fn plan_move_playlist(
    db: &MasterDb,
    playlist: &str,
    target_parent: Option<&str>,
    before: Option<&str>,
) -> Result<Plan> {
    let Some(node) = live_node(db, playlist)? else {
        bail!("playlist {playlist} is not in the library");
    };
    let old_parent = node.parent.clone();
    let new_parent = match target_parent {
        None => ROOT.to_string(),
        Some(p) => {
            if p == playlist {
                bail!("cannot move {} into itself", node.name);
            }
            let Some(dest_node) = live_node(db, p)? else {
                bail!("folder {p} is not in the library");
            };
            let dest_path = path(db, p)?;
            if dest_node.attribute != Some(FOLDER) {
                bail!("{dest_path} is a playlist, not a folder");
            }
            // Prevent moving a folder inside one of its own descendants.
            if node.attribute == Some(FOLDER) {
                let mut cur = dest_node.parent.clone();
                for _ in 0..32 {
                    if cur == ROOT || cur.is_empty() {
                        break;
                    }
                    if cur == playlist {
                        bail!("cannot move folder {} into its own subfolder", node.name);
                    }
                    match live_node(db, &cur)? {
                        Some(parent_node) => cur = parent_node.parent,
                        None => break,
                    }
                }
            }
            p.to_string()
        }
    };

    let same_parent = old_parent == new_parent;
    let old_sibs = siblings(db, &old_parent)?;
    let old_idx = old_sibs
        .iter()
        .position(|(id, _, _)| id == playlist)
        .ok_or_else(|| anyhow!("playlist {playlist} is not among its parent's children"))?;
    let old_before = old_sibs.get(old_idx + 1).map(|(id, _, _)| id.clone());
    let old_seq = old_sibs[old_idx].2;

    let mut writes: Vec<Write> = Vec::new();

    if same_parent {
        let rest: Vec<(String, Option<i64>)> = old_sibs
            .iter()
            .filter(|(id, _, _)| id != playlist)
            .map(|(id, _, seq)| (id.clone(), *seq))
            .collect();
        let at = match before {
            None => rest.len(),
            Some(b) if b == playlist => old_idx.min(rest.len()),
            Some(b) => match rest.iter().position(|(id, _)| id == b) {
                Some(i) => i,
                None => bail!("target playlist {b} is not in the same folder"),
            },
        };
        let mut new_order: Vec<(String, Option<i64>)> = Vec::with_capacity(old_sibs.len());
        new_order.extend_from_slice(&rest[..at]);
        new_order.push((playlist.to_string(), old_seq));
        new_order.extend_from_slice(&rest[at..]);

        for (i, (id, seq)) in new_order.into_iter().enumerate() {
            let want = i as i64 + 1;
            if seq != Some(want) {
                writes.push(Write::Seq { id, seq: want });
            }
        }
    } else {
        let dest_sibs = siblings(db, &new_parent)?;
        if dest_sibs
            .iter()
            .any(|(_, n, _)| n.eq_ignore_ascii_case(&node.name))
        {
            bail!(
                "a playlist named {} already exists in that folder",
                node.name
            );
        }

        // Compact remaining siblings in the old parent.
        for (i, (id, _, seq)) in old_sibs
            .iter()
            .filter(|(id, _, _)| id != playlist)
            .enumerate()
        {
            let want = i as i64 + 1;
            if *seq != Some(want) {
                writes.push(Write::Seq {
                    id: id.clone(),
                    seq: want,
                });
            }
        }

        // Insert into the destination parent.
        let at = match before {
            None => dest_sibs.len(),
            Some(b) => match dest_sibs.iter().position(|(id, _, _)| id == b) {
                Some(i) => i,
                None => bail!("target playlist {b} is not in the destination folder"),
            },
        };
        for (i, (id, _, seq)) in dest_sibs.iter().enumerate() {
            let want = if i < at { i } else { i + 1 } as i64 + 1;
            if *seq != Some(want) {
                writes.push(Write::Seq {
                    id: id.clone(),
                    seq: want,
                });
            }
        }
        writes.push(Write::ParentAndSeq {
            id: playlist.to_string(),
            parent: new_parent.clone(),
            seq: at as i64 + 1,
        });
    }

    let summary = if writes.is_empty() {
        format!("{} is already there", node.name)
    } else if same_parent {
        format!("Reordered {}", node.name)
    } else if new_parent == ROOT {
        format!("Moved {} to top level", node.name)
    } else {
        let dest_path = path(db, &new_parent)?;
        format!("Moved {} into {dest_path}", node.name)
    };

    let inverse = Edit::MovePlaylist {
        playlist: playlist.to_string(),
        parent: (old_parent != ROOT).then_some(old_parent),
        before: old_before,
    };

    Ok(Plan {
        summary,
        lines: Vec::new(),
        inverse,
        created: None,
        xml_failed: None,
        xml: (!same_parent && !writes.is_empty()).then(|| playlist_xml::Change::Reparent {
            id: playlist.to_string(),
            parent: (new_parent != ROOT).then_some(new_parent),
        }),
        writes,
    })
}

/// What a CLI edit changed, written beside its backup so `undo` can reverse it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub summary: String,
    pub inverse: Edit,
    pub edited_at: String,
    pub backup: String,
    #[serde(default)]
    pub undone_at: Option<String>,
}

fn note_path(backup: &Path) -> PathBuf {
    let mut name = backup.file_name().unwrap_or_default().to_os_string();
    name.push(".playlist.json");
    backup.with_file_name(name)
}

/// Record `plan`'s inverse beside `backup`.
pub fn write_note(backup: &Path, plan: &Plan) -> Result<PathBuf> {
    let note = Note {
        summary: plan.summary.clone(),
        inverse: plan.inverse.clone(),
        edited_at: now_db_string(),
        backup: backup.to_string_lossy().into_owned(),
        undone_at: None,
    };
    let path = note_path(backup);
    std::fs::write(&path, serde_json::to_vec_pretty(&note)?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The newest note in `dir` not yet undone.
pub fn latest_note(dir: &Path) -> Result<(PathBuf, Note)> {
    let mut newest: Option<(PathBuf, Note)> = None;
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if !path.to_string_lossy().ends_with(".playlist.json") {
            continue;
        }
        let note: Note = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("reading {}", path.display()))?;
        // Backup names are stamped in order, which breaks a same-millisecond tie.
        let key = |n: &Note| (n.edited_at.clone(), n.backup.clone());
        if note.undone_at.is_none() && newest.as_ref().is_none_or(|(_, n)| key(&note) > key(n)) {
            newest = Some((path, note));
        }
    }
    newest.ok_or_else(|| anyhow!("no playlist edit to undo"))
}

/// Stamp a note undone, so the next `undo` takes the one before it.
pub fn mark_undone(path: &Path, mut note: Note) -> Result<()> {
    note.undone_at = Some(now_db_string());
    std::fs::write(path, serde_json::to_vec_pretty(&note)?)
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The full column sets, with tombstones whose TrackNo collides with live
    /// entries, as rekordbox leaves them.
    fn db() -> MasterDb {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE djmdPlaylist (ID VARCHAR(255), Seq INTEGER, Name VARCHAR(255),
                ImagePath VARCHAR(255), Attribute INTEGER, ParentID VARCHAR(255), SmartList TEXT,
                UUID VARCHAR(255), rb_data_status INTEGER, rb_local_data_status INTEGER,
                rb_local_deleted TINYINT(1), rb_local_synced TINYINT(1), usn BIGINT,
                rb_local_usn BIGINT, created_at DATETIME, updated_at DATETIME);
             CREATE TABLE djmdSongPlaylist (ID VARCHAR(255), PlaylistID VARCHAR(255),
                ContentID VARCHAR(255), TrackNo INTEGER, UUID VARCHAR(255),
                rb_data_status INTEGER, rb_local_data_status INTEGER,
                rb_local_deleted TINYINT(1), rb_local_synced TINYINT(1), usn BIGINT,
                rb_local_usn BIGINT, created_at DATETIME, updated_at DATETIME);
             CREATE TABLE djmdContent (ID TEXT, Title TEXT, ArtistID TEXT, rb_local_deleted INTEGER);
             CREATE TABLE djmdArtist (ID TEXT, Name TEXT);
             CREATE TABLE agentRegistry (registry_id TEXT, int_1 INTEGER, updated_at TEXT);
             INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, '');
             INSERT INTO djmdArtist VALUES ('a', 'Artist');
             INSERT INTO djmdContent VALUES ('t1', 'One', 'a', 0), ('t2', 'Two', 'a', 0),
                ('t3', 'Three', 'a', 0), ('t4', 'Four', 'a', 0), ('t5', 'Five', 'a', 0),
                ('dead', 'Dead', 'a', 1);
             INSERT INTO djmdPlaylist (ID, Seq, Name, Attribute, ParentID, SmartList, UUID, rb_local_deleted)
             VALUES ('f', 1, 'Gigs', 1, 'root', NULL, 'uf', 0),
                    ('p', 1, 'Warmup', 0, 'f', NULL, 'up', 0),
                    ('q', 2, 'Peak', -128, 'f', NULL, 'uq', 0),
                    ('s', 2, 'Recent', 4, 'root', '<smart/>', 'us', 0),
                    ('x', 3, 'Gone', 0, 'root', NULL, 'ux', 1);
             INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted, rb_local_usn)
             VALUES ('e1', 'p', 't1', 1, 0, 1), ('e2', 'p', 't2', 2, 0, 1), ('e3', 'p', 't3', 3, 0, 1),
                    ('old', 'p', 't4', 2, 1, 1);",
        )
        .unwrap();
        MasterDb {
            conn,
            app_dir: PathBuf::from("."),
        }
    }

    /// Live (ContentID, TrackNo) in order.
    fn live(db: &MasterDb, playlist: &str) -> Vec<(String, i64)> {
        let mut stmt = db
            .conn
            .prepare(
                "SELECT ContentID, TrackNo FROM djmdSongPlaylist
                 WHERE PlaylistID = ?1 AND rb_local_deleted = 0 ORDER BY TrackNo, rowid",
            )
            .unwrap();
        stmt.query_map([playlist], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn contents(db: &MasterDb, playlist: &str) -> Vec<String> {
        live(db, playlist).into_iter().map(|(c, _)| c).collect()
    }

    fn usn_of(db: &MasterDb, table: &str, id: &str) -> i64 {
        db.conn
            .query_row(
                &format!("SELECT rb_local_usn FROM {table} WHERE ID = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn insert(playlist: &str, tracks: &[&str], before: Option<&str>) -> Edit {
        Edit::Insert {
            playlist: playlist.into(),
            tracks: tracks.iter().map(|t| t.to_string()).collect(),
            before: before.map(str::to_string),
        }
    }

    fn remove(playlist: &str, tracks: &[&str]) -> Edit {
        Edit::Remove {
            playlist: playlist.into(),
            tracks: ids(tracks),
        }
    }

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn insert_appends_with_one_usn_per_row_and_rekordbox_columns() {
        let db = db();
        let plan = apply(&db, &insert("p", &["t4", "t5"], None)).unwrap();
        assert_eq!(plan.summary, "Added 2 tracks to Gigs/Warmup");
        assert_eq!(
            live(&db, "p"),
            [
                ("t1".into(), 1),
                ("t2".into(), 2),
                ("t3".into(), 3),
                ("t4".into(), 4),
                ("t5".into(), 5)
            ]
        );
        assert_eq!(db.read_local_usn().unwrap(), 12);
        let (id, uuid, status, synced, usn, local_usn): (
            String,
            String,
            i64,
            i64,
            Option<i64>,
            i64,
        ) = db
            .conn
            .query_row(
                "SELECT ID, UUID, rb_data_status, rb_local_synced, usn, rb_local_usn
                 FROM djmdSongPlaylist WHERE ContentID = 't5'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert!(uuid::Uuid::parse_str(&id).is_ok() && uuid::Uuid::parse_str(&uuid).is_ok());
        assert_ne!(id, uuid, "rekordbox gives an entry two different uuids");
        assert_eq!(
            (status, synced, usn, local_usn),
            (0, 0, None, 12),
            "0: not yet sent by sync"
        );
        assert_eq!(
            usn_of(&db, "djmdSongPlaylist", "e1"),
            1,
            "earlier entries are untouched"
        );
    }

    #[test]
    fn insert_before_shifts_only_later_entries() {
        let db = db();
        apply(&db, &insert("p", &["t5"], Some("t2"))).unwrap();
        assert_eq!(contents(&db, "p"), ["t1", "t5", "t2", "t3"]);
        assert_eq!(
            live(&db, "p").iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(usn_of(&db, "djmdSongPlaylist", "e1"), 1);
        assert!(usn_of(&db, "djmdSongPlaylist", "e3") > 10);
        let old: i64 = db
            .conn
            .query_row(
                "SELECT TrackNo FROM djmdSongPlaylist WHERE ID = 'old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, 2, "tombstones keep their TrackNo");
    }

    #[test]
    fn insert_skips_present_repeated_and_dead_tracks() {
        let db = db();
        let plan = apply(&db, &insert("p", &["t1", "t5", "t5", "dead", "nope"], None)).unwrap();
        assert_eq!(contents(&db, "p"), ["t1", "t2", "t3", "t5"]);
        assert_eq!(
            plan.summary,
            "Added 1 track to Gigs/Warmup; 1 track already there; 2 tracks not in the library"
        );
    }

    #[test]
    fn nothing_to_add_writes_nothing() {
        let db = db();
        let plan = apply(&db, &insert("p", &["t1", "t2"], None)).unwrap();
        assert!(plan.is_noop());
        assert_eq!(db.read_local_usn().unwrap(), 10);
    }

    #[test]
    fn remove_tombstones_and_renumbers_the_rest() {
        let db = db();
        let edit = remove("p", &["t2"]);
        apply(&db, &edit).unwrap();
        assert_eq!(live(&db, "p"), [("t1".into(), 1), ("t3".into(), 2)]);
        let (deleted, track_no): (i64, i64) = db
            .conn
            .query_row(
                "SELECT rb_local_deleted, TrackNo FROM djmdSongPlaylist WHERE ID = 'e2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((deleted, track_no), (1, 2));
        assert_eq!(
            db.read_local_usn().unwrap(),
            12,
            "one tombstone, one renumber"
        );
    }

    #[test]
    fn removing_a_duplicated_track_takes_every_copy_and_undo_puts_both_back() {
        let db = db();
        apply(&db, &insert("p", &["t5"], None)).unwrap();
        // rekordbox lets a track in twice; three real playlists hold one.
        db.conn
            .execute(
                "INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted, rb_local_usn)
                 VALUES ('dup', 'p', 't1', 5, 0, 1)",
                [],
            )
            .unwrap();
        let before = live(&db, "p");
        let plan = apply(&db, &remove("p", &["t1"])).unwrap();
        assert_eq!(plan.summary, "Removed 1 track from Gigs/Warmup");
        assert_eq!(contents(&db, "p"), ["t2", "t3", "t5"]);
        apply(&db, &plan.inverse).unwrap();
        assert_eq!(live(&db, "p"), before);
    }

    #[test]
    fn every_edit_round_trips_through_its_inverse() {
        let edits = |db: &MasterDb| {
            vec![
                insert("p", &["t4", "t5"], Some("t2")),
                remove("p", &["t1", "t3"]),
                plan_move(db, "p", &ids(&["t3"]), Dest::Index(0)).unwrap(),
                Edit::Create {
                    name: "New".into(),
                    parent: Some("f".into()),
                },
            ]
        };
        for i in 0..4 {
            let db = db();
            let edit = edits(&db).remove(i);
            let entries = live(&db, "p");
            let tree: Vec<String> = crate::playlists::tree(&db)
                .unwrap()
                .into_iter()
                .map(|n| n.id)
                .collect();
            let plan = apply(&db, &edit).unwrap();
            assert!(!plan.is_noop(), "{edit:?}");
            apply(&db, &plan.inverse).unwrap();
            assert_eq!(live(&db, "p"), entries, "{edit:?}");
            let after: Vec<String> = crate::playlists::tree(&db)
                .unwrap()
                .into_iter()
                .map(|n| n.id)
                .collect();
            assert_eq!(after, tree, "{edit:?}");
        }
    }

    #[test]
    fn undoing_a_chain_of_edits_newest_first_restores_everything() {
        let db = db();
        let before = live(&db, "p");
        let tree: Vec<String> = crate::playlists::tree(&db)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        let mut inverses = Vec::new();
        let made = apply(
            &db,
            &Edit::Create {
                name: "Chain".into(),
                parent: None,
            },
        )
        .unwrap();
        let new = made.created.clone().unwrap();
        inverses.push(made.inverse);
        let steps = [
            insert("p", &["t4", "t5"], None),
            insert("p", &["t1", "t4"], Some("t2")),
            plan_move(&db, "p", &ids(&["t1"]), Dest::Index(3)).unwrap(),
            remove("p", &["t2", "t4"]),
            insert(&new, &["t3"], None),
            remove(&new, &["t3"]),
        ];
        for step in steps {
            // Planned against the state the previous steps left.
            let step = match step {
                Edit::Order { .. } => plan_move(&db, "p", &ids(&["t1"]), Dest::Index(3)).unwrap(),
                other => other,
            };
            inverses.push(apply(&db, &step).unwrap().inverse);
        }
        for inverse in inverses.iter().rev() {
            apply(&db, inverse).unwrap_or_else(|e| panic!("{inverse:?}: {e}"));
        }
        assert_eq!(live(&db, "p"), before);
        let after: Vec<String> = crate::playlists::tree(&db)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(after, tree);
    }

    #[test]
    fn move_keeps_relative_order_and_takes_the_first_copy() {
        let db = db();
        db.conn
            .execute(
                "INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted, rb_local_usn)
                 VALUES ('dup', 'p', 't1', 4, 0, 1)",
                [],
            )
            .unwrap();
        let edit = plan_move(&db, "p", &ids(&["t3", "t1"]), Dest::Before(None)).unwrap();
        apply(&db, &edit).unwrap();
        assert_eq!(contents(&db, "p"), ["t2", "t1", "t1", "t3"]);
        let edit = plan_move(&db, "p", &ids(&["t3"]), Dest::Before(Some("t2"))).unwrap();
        apply(&db, &edit).unwrap();
        assert_eq!(contents(&db, "p"), ["t3", "t2", "t1", "t1"]);
        assert!(plan_move(&db, "p", &ids(&["t3"]), Dest::Before(Some("t3"))).is_err());
    }

    #[test]
    fn an_order_planned_before_a_change_is_refused_whole() {
        let db = db();
        let edit = plan_move(&db, "p", &ids(&["t3"]), Dest::Index(0)).unwrap();
        apply(&db, &insert("p", &["t5"], None)).unwrap();
        let usn = db.read_local_usn().unwrap();
        assert!(apply(&db, &edit).is_err());
        assert_eq!(db.read_local_usn().unwrap(), usn);
        assert_eq!(contents(&db, "p"), ["t1", "t2", "t3", "t5"]);
    }

    #[test]
    fn a_stale_remove_is_refused_whole() {
        let db = db();
        let edit = remove("p", &["t1", "t2"]);
        apply(&db, &remove("p", &["t2"])).unwrap();
        assert!(apply(&db, &edit).is_err());
        assert_eq!(contents(&db, "p"), ["t1", "t3"]);
    }

    #[test]
    fn folders_and_smart_lists_are_refused_and_minus_128_is_a_playlist() {
        let db = db();
        assert!(
            apply(&db, &insert("f", &["t1"], None))
                .unwrap_err()
                .to_string()
                .contains("folder")
        );
        assert!(
            apply(&db, &insert("s", &["t1"], None))
                .unwrap_err()
                .to_string()
                .contains("smart")
        );
        assert!(apply(&db, &insert("x", &["t1"], None)).is_err(), "deleted");
        apply(&db, &insert("q", &["t1"], None)).unwrap();
        assert_eq!(contents(&db, "q"), ["t1"]);
    }

    #[test]
    fn create_puts_a_plain_playlist_first_among_its_siblings() {
        let db = db();
        let plan = apply(
            &db,
            &Edit::Create {
                name: " Closing ".into(),
                parent: Some("f".into()),
            },
        )
        .unwrap();
        assert_eq!(plan.summary, "Created playlist Gigs/Closing");
        let id = plan.created.unwrap();
        type Row = (
            i64,
            String,
            Option<String>,
            i64,
            String,
            Option<String>,
            i64,
            i64,
            Option<i64>,
            i64,
        );
        let row: Row = db
            .conn
            .query_row(
                "SELECT Seq, Name, ImagePath, Attribute, ParentID, SmartList,
                        rb_data_status, rb_local_deleted, usn, rb_local_usn
                 FROM djmdPlaylist WHERE ID = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .unwrap();
        // The two siblings move down first, so the new row's USN is 13.
        assert_eq!(
            row,
            (
                1,
                "Closing".into(),
                None,
                0,
                "f".into(),
                None,
                0,
                0,
                None,
                13
            )
        );
        assert!(id.parse::<u32>().is_ok());
        assert_eq!((seq_of(&db, "p"), seq_of(&db, "q")), (2, 3));

        let top = apply(
            &db,
            &Edit::Create {
                name: "Inbox".into(),
                parent: None,
            },
        )
        .unwrap();
        let top = top.created.unwrap();
        let parent: String = db
            .conn
            .query_row(
                "SELECT ParentID FROM djmdPlaylist WHERE ID = ?1",
                [&top],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent, "root");
        assert_eq!(
            (seq_of(&db, &top), seq_of(&db, "f"), seq_of(&db, "s")),
            (1, 2, 3)
        );
        assert_eq!(seq_of(&db, "x"), 3, "a deleted playlist keeps its Seq");
    }

    fn seq_of(db: &MasterDb, id: &str) -> i64 {
        db.conn
            .query_row("SELECT Seq FROM djmdPlaylist WHERE ID = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    fn status_of(db: &MasterDb, table: &str, id: &str) -> i64 {
        db.conn
            .query_row(
                &format!("SELECT rb_data_status FROM {table} WHERE ID = ?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn rows_are_marked_for_sync_as_rekordbox_marks_them() {
        let db = db();
        db.conn.execute_batch("UPDATE djmdSongPlaylist SET rb_data_status = 256; UPDATE djmdPlaylist SET rb_data_status = 256;").unwrap();
        apply(&db, &remove("p", &["t1"])).unwrap();
        assert_eq!(status_of(&db, "djmdSongPlaylist", "e1"), 258, "deleted");
        assert_eq!(status_of(&db, "djmdSongPlaylist", "e2"), 257, "renumbered");
        assert_eq!(
            status_of(&db, "djmdSongPlaylist", "old"),
            256,
            "an old tombstone is untouched"
        );
        apply(&db, &insert("p", &["t5"], Some("t2"))).unwrap();
        let new: i64 = db
            .conn
            .query_row(
                "SELECT rb_data_status FROM djmdSongPlaylist WHERE ContentID = 't5'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new, 0, "new");
        db.conn
            .execute(
                "UPDATE djmdSongPlaylist SET rb_data_status = 0 WHERE ID = 'e3'",
                [],
            )
            .unwrap();
        apply(
            &db,
            &plan_move(&db, "p", &ids(&["t3"]), Dest::Index(0)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            status_of(&db, "djmdSongPlaylist", "e3"),
            0,
            "a row sync has not sent yet stays new"
        );
        let made = apply(
            &db,
            &Edit::Create {
                name: "Temp".into(),
                parent: Some("f".into()),
            },
        )
        .unwrap();
        assert_eq!(status_of(&db, "djmdPlaylist", "p"), 257, "moved down");
        apply(&db, &made.inverse).unwrap();
        assert_eq!(
            status_of(&db, "djmdPlaylist", made.created.as_ref().unwrap()),
            258
        );
    }

    #[test]
    fn create_refuses_a_taken_name_a_blank_name_and_a_non_folder_parent() {
        let db = db();
        let create = |name: &str, parent: Option<&str>| {
            apply(
                &db,
                &Edit::Create {
                    name: name.into(),
                    parent: parent.map(str::to_string),
                },
            )
        };
        assert!(create("warmup", Some("f")).is_err());
        assert!(create("  ", None).is_err());
        assert!(create("New", Some("p")).is_err());
        assert!(
            create("Gone", None).is_ok(),
            "a deleted playlist's name is free"
        );
    }

    #[test]
    fn delete_is_refused_once_the_playlist_holds_tracks_or_is_another_row() {
        let db = db();
        let made = apply(
            &db,
            &Edit::Create {
                name: "Temp".into(),
                parent: None,
            },
        )
        .unwrap();
        let id = made.created.clone().unwrap();
        apply(&db, &insert(&id, &["t1"], None)).unwrap();
        assert!(
            apply(&db, &made.inverse)
                .unwrap_err()
                .to_string()
                .contains("holds 1 track")
        );
        let wrong = Edit::Delete {
            playlist: id.clone(),
            uuid: "other".into(),
        };
        assert!(apply(&db, &wrong).is_err());
    }

    #[test]
    fn delete_closes_the_gap_among_later_siblings() {
        let db = db();
        let made = apply(
            &db,
            &Edit::Create {
                name: "First".into(),
                parent: Some("f".into()),
            },
        )
        .unwrap();
        assert_eq!((seq_of(&db, "p"), seq_of(&db, "q")), (2, 3));
        apply(&db, &made.inverse).unwrap();
        let seqs: Vec<(String, i64)> = ["p", "q"]
            .iter()
            .map(|id| {
                let s = db
                    .conn
                    .query_row("SELECT Seq FROM djmdPlaylist WHERE ID = ?1", [id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                (id.to_string(), s)
            })
            .collect();
        assert_eq!(seqs, [("p".into(), 1), ("q".into(), 2)]);
    }

    /// (path, Seq) of every live playlist, and each one's live tracks.
    fn library_shape(db: &MasterDb) -> Vec<(String, Option<i64>, Vec<String>)> {
        let names = crate::playlists::names_by_id(db).unwrap();
        let mut out: Vec<_> = crate::playlists::tree(db)
            .unwrap()
            .into_iter()
            .map(|n| {
                let seq = db
                    .conn
                    .query_row("SELECT Seq FROM djmdPlaylist WHERE ID = ?1", [&n.id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                (names[&n.id].clone(), seq, contents(db, &n.id))
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn discarding_a_playlist_takes_its_entries_and_undo_puts_it_back_in_place() {
        let db = db();
        db.conn
            .execute(
                "INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted, rb_local_usn)
                 VALUES ('dup', 'p', 't1', 4, 0, 1)",
                [],
            )
            .unwrap();
        let before = library_shape(&db);
        let gone = apply(
            &db,
            &Edit::Discard {
                playlist: "p".into(),
                uuid: None,
            },
        )
        .unwrap();
        assert_eq!(
            gone.summary,
            "Deleted playlist Gigs/Warmup, which held 4 tracks"
        );
        let live: i64 = db
            .conn
            .query_row(
                "SELECT count(*) FROM djmdSongPlaylist WHERE PlaylistID = 'p' AND rb_local_deleted = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(live, 0);
        assert_eq!(seq_of(&db, "q"), 1, "the next sibling moves up");
        assert!(gone.xml.is_none(), "rekordbox leaves the node");

        let back = apply(&db, &gone.inverse).unwrap();
        assert_eq!(back.summary, "Restored playlist Gigs/Warmup (4 tracks)");
        assert_eq!(
            library_shape(&db),
            before,
            "same place, same tracks, the duplicate kept"
        );
        let again = apply(&db, &back.inverse).unwrap();
        assert!(again.summary.starts_with("Deleted playlist Gigs/Warmup"));
    }

    #[test]
    fn only_plain_playlists_are_discarded() {
        let db = db();
        let discard = |id: &str, uuid: Option<&str>| {
            apply(
                &db,
                &Edit::Discard {
                    playlist: id.into(),
                    uuid: uuid.map(str::to_string),
                },
            )
        };
        assert!(
            discard("f", None)
                .unwrap_err()
                .to_string()
                .contains("folder")
        );
        assert!(
            discard("s", None)
                .unwrap_err()
                .to_string()
                .contains("smart")
        );
        assert!(discard("p", Some("other")).is_err(), "a stale undo");
        assert!(discard("q", Some("uq")).is_ok());
    }

    #[test]
    fn a_taken_id_is_skipped() {
        let db = db();
        let mut candidates = vec!["p".to_string(), "fresh".to_string()].into_iter();
        let id = db
            .unused_id("djmdPlaylist", || candidates.next().unwrap())
            .unwrap();
        assert_eq!(id, "fresh");
        let mut tombstoned = vec!["x".to_string(), "new".to_string()].into_iter();
        assert_eq!(
            db.unused_id("djmdPlaylist", || tombstoned.next().unwrap())
                .unwrap(),
            "new",
            "a tombstoned row's ID is still taken"
        );
    }

    #[test]
    fn a_missing_column_is_named_before_anything_is_written() {
        let db = db();
        db.conn
            .execute("ALTER TABLE djmdSongPlaylist DROP COLUMN usn", [])
            .unwrap();
        let err = apply(&db, &insert("p", &["t5"], None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("djmdSongPlaylist has no usn"), "{err}");
        assert_eq!(db.read_local_usn().unwrap(), 10);
    }

    #[test]
    fn undo_takes_the_newest_note_not_yet_undone() {
        let db = db();
        let dir = std::env::temp_dir().join(format!("rr-playlist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = apply(&db, &insert("p", &["t4"], None)).unwrap();
        write_note(&dir.join("master.db.1.bak"), &first).unwrap();
        let second = apply(&db, &insert("p", &["t5"], None)).unwrap();
        write_note(&dir.join("master.db.2.bak"), &second).unwrap();

        let (path, note) = latest_note(&dir).unwrap();
        assert_eq!(note.inverse, second.inverse);
        apply(&db, &note.inverse).unwrap();
        mark_undone(&path, note).unwrap();
        let (path, note) = latest_note(&dir).unwrap();
        assert_eq!(note.inverse, first.inverse);
        apply(&db, &note.inverse).unwrap();
        mark_undone(&path, note).unwrap();
        assert!(latest_note(&dir).is_err());
        assert_eq!(contents(&db, "p"), ["t1", "t2", "t3"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edits_serialise_for_the_undo_note() {
        let edit = Edit::Restore {
            playlist: "p".into(),
            slots: vec![(2, "t2".into())],
        };
        let json = serde_json::to_string(&edit).unwrap();
        assert_eq!(serde_json::from_str::<Edit>(&json).unwrap(), edit);
    }

    #[test]
    fn move_playlist_reorders_reparents_and_undoes() {
        let db = db();
        // Add a folder f2 and two top-level playlists a, b under root.
        let p_a = apply(
            &db,
            &Edit::Create {
                name: "Alpha".into(),
                parent: None,
            },
        )
        .unwrap()
        .created
        .unwrap();
        let p_b = apply(
            &db,
            &Edit::Create {
                name: "Beta".into(),
                parent: None,
            },
        )
        .unwrap()
        .created
        .unwrap();
        // Order under root starts with [Beta (1), Alpha (2), ...existing].
        let before_names = |parent: &str| -> Vec<String> {
            siblings(&db, parent)
                .unwrap()
                .into_iter()
                .map(|(id, _, _)| id)
                .collect()
        };
        let root_before = before_names(ROOT);
        let idx_b = root_before.iter().position(|id| id == &p_b).unwrap();
        let idx_a = root_before.iter().position(|id| id == &p_a).unwrap();
        assert!(idx_b < idx_a);

        // Move Alpha before Beta.
        let moved = apply(
            &db,
            &Edit::MovePlaylist {
                playlist: p_a.clone(),
                parent: None,
                before: Some(p_b.clone()),
            },
        )
        .unwrap();
        let root_after = before_names(ROOT);
        assert!(
            root_after.iter().position(|id| id == &p_a).unwrap()
                < root_after.iter().position(|id| id == &p_b).unwrap()
        );

        // Undo puts Alpha back after Beta.
        apply(&db, &moved.inverse).unwrap();
        assert_eq!(before_names(ROOT), root_before);

        // Move Alpha into folder "f" (from fixture db()), then undo back to root.
        let into_f = apply(
            &db,
            &Edit::MovePlaylist {
                playlist: p_a.clone(),
                parent: Some("f".into()),
                before: None,
            },
        )
        .unwrap();
        assert!(before_names("f").contains(&p_a));
        assert!(!before_names(ROOT).contains(&p_a));

        // Cycle check: cannot move folder "f" into itself.
        let err = apply(
            &db,
            &Edit::MovePlaylist {
                playlist: "f".into(),
                parent: Some("f".into()),
                before: None,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("into itself"), "{err}");

        // Undo reparent restores exact root order.
        apply(&db, &into_f.inverse).unwrap();
        assert_eq!(before_names(ROOT), root_before);
        assert!(!before_names("f").contains(&p_a));
    }

    #[test]
    fn rename_playlist_renames_checks_collisions_allows_case_change_and_undoes() {
        let db = db();
        let p_a = apply(
            &db,
            &Edit::Create {
                name: "Alpha".into(),
                parent: None,
            },
        )
        .unwrap()
        .created
        .unwrap();
        let _p_b = apply(
            &db,
            &Edit::Create {
                name: "Beta".into(),
                parent: None,
            },
        )
        .unwrap()
        .created
        .unwrap();

        // Reject empty name and sibling collision (case-insensitive).
        assert!(
            apply(
                &db,
                &Edit::RenamePlaylist {
                    playlist: p_a.clone(),
                    name: "  ".into()
                }
            )
            .is_err()
        );
        assert!(
            apply(
                &db,
                &Edit::RenamePlaylist {
                    playlist: p_a.clone(),
                    name: "beta".into()
                }
            )
            .is_err()
        );

        // Case-only rename on the same playlist is allowed.
        let cased = apply(
            &db,
            &Edit::RenamePlaylist {
                playlist: p_a.clone(),
                name: "ALPHA".into(),
            },
        )
        .unwrap();
        assert!(!cased.is_noop());
        assert_eq!(live_node(&db, &p_a).unwrap().unwrap().name, "ALPHA");

        // Full rename + undo.
        let renamed = apply(
            &db,
            &Edit::RenamePlaylist {
                playlist: p_a.clone(),
                name: "Gamma".into(),
            },
        )
        .unwrap();
        assert_eq!(live_node(&db, &p_a).unwrap().unwrap().name, "Gamma");
        assert!(renamed.summary.contains("Renamed playlist ALPHA to Gamma"));

        apply(&db, &renamed.inverse).unwrap();
        assert_eq!(live_node(&db, &p_a).unwrap().unwrap().name, "ALPHA");

        // Same-name rename is a no-op.
        let noop = apply(
            &db,
            &Edit::RenamePlaylist {
                playlist: p_a.clone(),
                name: "ALPHA".into(),
            },
        )
        .unwrap();
        assert!(noop.is_noop());
    }
}
