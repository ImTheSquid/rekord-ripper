//! Creating `djmdContent` rows, so an acquired file lands in rekordbox without
//! the manual drag.
//!
//! # What this actually costs
//!
//! Nothing else in this crate creates track rows, so this is the one place that
//! adds a track to your library. Worth being precise about the risk rather than
//! vague: `apply_plan` already inserts rows into five tables with `rb_local_usn`
//! set and clears `rb_local_synced` on `djmdContent`, so every `cp` already
//! writes rows the cloud agent will push. This is not a new category of thing.
//!
//! What *is* new is that a track row points at a **file**. Under Cloud Library
//! Sync the agent may upload that audio and rewrite `FolderPath` to a
//! `/contents_<dbid>/…` form. That is benign but it consumes quota and
//! invalidates any path we stored, so a pending pairing matches on
//! `OrgFolderPath` too.
//!
//! # Why two transactions rather than one
//!
//! The insert commits separately from the analysis transfer that follows it. A
//! failure in between leaves a bare, unanalysed track row — which is *exactly*
//! what dragging the file into rekordbox by hand produces. It is a normal,
//! recoverable state rather than corruption, and [`tombstone`] removes it
//! properly if you want it gone.
//!
//! # Why deletion is a tombstone
//!
//! A plain `DELETE` on a synced row would leave your other devices with a row
//! pointing at a file they do not have. Rekordbox marks removals with
//! `rb_local_deleted = 1` plus a USN bump so the deletion itself propagates, and
//! so does this.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};

use crate::analysis::{derive_anlz_path, random_numeric_id};
use crate::audio::AudioInfo;
use crate::db::{MasterDb, now_db_string};

/// `djmdContent.FileType` that rekordbox renders as "Unknown Format". It writes
/// this on nothing itself, and a row carrying it will not play.
pub const UNPLAYABLE_FILE_TYPE: i64 = 0;

pub use crate::format::file_type_name;

/// Everything needed to write one track row.
#[derive(Debug, Clone)]
pub struct NewContent {
    pub id: String,
    pub uuid: String,
    pub folder_path: String,
    pub file_name: String,
    pub title: String,
    pub artist_id: Option<String>,
    pub album_id: Option<String>,
    pub genre_id: Option<String>,
    /// Lookup rows that do not exist yet and must be created alongside the track.
    pub new_artist: Option<NewLookup>,
    pub new_album: Option<NewLookup>,
    pub new_genre: Option<NewLookup>,
    pub length: i64,
    pub file_type: i64,
    pub file_size: i64,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub bit_rate: Option<i64>,
    /// Copied from this device's most recent local row. Opaque — see the note in
    /// [`content_link`].
    pub content_link: Option<i64>,
    pub master_db_id: Option<String>,
    pub device_id: Option<String>,

    /// Tag-derived fields with a direct column on the track row.
    pub comment: Option<String>,
    pub release_year: Option<i64>,
    pub track_no: Option<i64>,
    pub disc_no: Option<i64>,

    /// Cover to install into rekordbox's artwork cache, for the cases where the
    /// file cannot hold one itself — a WAV rip, whose art only ever existed as a
    /// URL. Left unset, [`insert`] takes the cover out of the file instead.
    pub artwork: Option<PathBuf>,
}

/// A row to mint in one of rekordbox's name-keyed lookup tables.
///
/// `djmdArtist`, `djmdAlbum` and `djmdGenre` share the same shape — id, name,
/// uuid and the standard sync columns — so one type covers all three.
#[derive(Debug, Clone)]
pub struct NewLookup {
    pub table: &'static str,
    pub id: String,
    pub uuid: String,
    pub name: String,
}

/// Backwards-compatible alias for the artist case.
pub type NewArtist = NewLookup;

/// This device's identity, as rekordbox records it.
fn device_identity(db: &MasterDb) -> Result<(Option<String>, Option<String>)> {
    db.conn
        .query_row("SELECT DBID, DeviceID FROM djmdProperty LIMIT 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| anyhow!("reading djmdProperty: {e}"))
}

/// `ContentLink` from this device's most recent local row.
///
/// The column is opaque: its values are shared across hundreds of rows (1261 rows
/// share one value in this library), so it is not a per-track identifier —
/// plausibly a device or import-batch discriminator. Copying the prevailing local
/// value is the closest thing to "what rekordbox would have written"; guessing a
/// fresh number would be worse.
fn content_link(db: &MasterDb) -> Result<Option<i64>> {
    Ok(db
        .conn
        .query_row(
            "SELECT c.ContentLink FROM djmdContent c, djmdProperty p
             WHERE c.DeviceID = p.DeviceID AND c.ServiceID = 0
               AND c.rb_local_deleted = 0 AND c.ContentLink IS NOT NULL
             ORDER BY c.created_at DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

/// Find an existing row by exact name, or describe the one to mint.
///
/// Reusing an existing row matters: minting a second "Burial" would split the
/// artist in rekordbox's browser.
fn resolve_lookup(
    db: &MasterDb,
    table: &'static str,
    name: Option<&str>,
) -> Result<(Option<String>, Option<NewLookup>)> {
    let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok((None, None));
    };
    let existing: Option<String> = db
        .conn
        .query_row(
            &format!(
                "SELECT ID FROM {table}
                 WHERE Name = ?1 AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
                 LIMIT 1"
            ),
            params![name],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = existing {
        return Ok((Some(id), None));
    }
    let id = random_numeric_id();
    Ok((
        Some(id.clone()),
        Some(NewLookup {
            table,
            id,
            uuid: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
        }),
    ))
}

/// True when a row already references this path, so we never create a duplicate.
pub fn existing_row_for_path(db: &MasterDb, path: &Path) -> Result<Option<String>> {
    Ok(existing_row_for_path_with_title(db, path)?.map(|(id, _)| id))
}

fn existing_row_for_path_with_title(
    db: &MasterDb,
    path: &Path,
) -> Result<Option<(String, String)>> {
    let p = crate::paths::rekordbox_folder_path(path);
    Ok(db
        .conn
        .query_row(
            "SELECT ID, COALESCE(Title, '') FROM djmdContent
             WHERE (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
               AND (FolderPath = ?1 OR OrgFolderPath = ?1)
             LIMIT 1",
            params![p],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Fast byte-level comparison of two equal-sized files (head, middle, and tail
/// 64 KiB windows, or full file when <= 192 KiB). Used so uncompressed WAVs
/// with identical `(FileSize, Length)` from exact bar-length bounces are never
/// falsely rejected as duplicates.
fn files_have_same_bytes(a: &Path, b: &Path) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: usize = 64 * 1024;
    let mut fa = std::fs::File::open(a)?;
    let mut fb = std::fs::File::open(b)?;
    let len = fa.metadata()?.len();
    if len != fb.metadata()?.len() {
        return Ok(false);
    }
    if len == 0 {
        return Ok(true);
    }
    let mut ba = vec![0u8; WINDOW];
    let mut bb = vec![0u8; WINDOW];
    let offsets: Vec<u64> = if len <= (WINDOW as u64) * 3 {
        let mut v = Vec::new();
        let mut off = 0u64;
        while off < len {
            v.push(off);
            off += WINDOW as u64;
        }
        v
    } else {
        vec![
            0,
            (len / 2).saturating_sub((WINDOW / 2) as u64),
            len.saturating_sub(WINDOW as u64),
        ]
    };
    for off in offsets {
        let n = ((len - off) as usize).min(WINDOW);
        fa.seek(SeekFrom::Start(off))?;
        fb.seek(SeekFrom::Start(off))?;
        fa.read_exact(&mut ba[..n])?;
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
    Ok(true)
}

fn norm_ascii_alnum(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn format_existing_track(id: &str, title: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        format!("track {id}")
    } else {
        format!("\"{t}\" (track {id})")
    }
}

/// True when a row already holds these exact bytes under some other name.
///
/// `existing_row_for_path` alone is not enough: a re-download lands beside the
/// first as `name (2).mp3`, which is a different path and sails straight past
/// it. Size plus duration separates that from a genuine second format of the
/// same track, whose size differs by orders of magnitude.
pub fn existing_row_for_content(
    db: &MasterDb,
    file_size: u64,
    length_secs: i64,
) -> Result<Option<String>> {
    Ok(db
        .conn
        .query_row(
            "SELECT ID FROM djmdContent
             WHERE (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
               AND FileSize = ?1 AND Length = ?2
             LIMIT 1",
            params![file_size as i64, length_secs],
            |r| r.get(0),
        )
        .optional()?)
}

fn existing_row_for_verified_content(
    db: &MasterDb,
    abs: &Path,
    info: &AudioInfo,
) -> Result<Option<(String, String)>> {
    let mut stmt = db.conn.prepare(
        "SELECT ID, COALESCE(Title, ''), COALESCE(FolderPath, ''), COALESCE(OrgFolderPath, ''),
                COALESCE(FileNameL, ''), FileType, ServiceID
         FROM djmdContent
         WHERE (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
           AND FileSize = ?1 AND Length = ?2",
    )?;
    let rows = stmt.query_map(params![info.file_size as i64, info.length_secs()], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, Option<i64>>(6)?,
        ))
    })?;
    let is_pcm = info.codec.as_deref().is_some_and(|c| c.starts_with("pcm_"));
    let incoming_stem = abs
        .file_stem()
        .map(|s| norm_ascii_alnum(&s.to_string_lossy()))
        .unwrap_or_default();
    let incoming_title = info
        .tags
        .title
        .as_deref()
        .map(norm_ascii_alnum)
        .unwrap_or_default();
    let cloud_root = crate::paths::cloud_sync_root();

    for row in rows {
        let (id, title, folder_path, org_folder_path, file_name, file_type, service_id) = row?;
        let resolved_existing = crate::paths::resolve_audio_path(
            (!folder_path.is_empty()).then_some(folder_path.as_str()),
            (!org_folder_path.is_empty()).then_some(org_folder_path.as_str()),
            cloud_root.as_deref(),
        );
        if let Some(existing_path) = resolved_existing.as_deref().filter(|p| p.is_file()) {
            match files_have_same_bytes(abs, existing_path) {
                Ok(true) => return Ok(Some((id, title))),
                Ok(false) => continue,
                Err(_) => {}
            }
        }
        // If the existing row is a local, non-cloud-synced track whose file is
        // not present on this machine (e.g. a local track from another OS/device
        // synced only as metadata), allow importing this local copy.
        let is_cloud = crate::format::origin(file_type, Some(&folder_path), service_id)
            == crate::format::Origin::Cloud
            || folder_path.starts_with("/contents_");
        if !is_cloud {
            continue;
        }
        // Existing cloud-synced file isn't downloaded locally yet.
        // Uncompressed PCM (WAV/AIFF) files of identical bar count share exact
        // (FileSize, Length) even for unrelated tracks, so require a title/stem
        // match when bytes cannot be verified.
        if is_pcm {
            let ex_title = norm_ascii_alnum(&title);
            let ex_stem = Path::new(&file_name)
                .file_stem()
                .map(|s| norm_ascii_alnum(&s.to_string_lossy()))
                .unwrap_or_default();
            let same_name = (!incoming_stem.is_empty() && incoming_stem == ex_stem)
                || (!incoming_title.is_empty() && incoming_title == ex_title)
                || (!incoming_stem.is_empty()
                    && !ex_title.is_empty()
                    && incoming_stem.contains(&ex_title));
            if !same_name {
                continue;
            }
        }
        return Ok(Some((id, title)));
    }
    Ok(None)
}

/// Build the row for `path` without writing anything.
///
/// Fails rather than inventing values for anything rekordbox needs: a file whose
/// format rekordbox cannot open, or which ffprobe cannot read, has no business
/// becoming a track row.
pub fn plan_insert(
    db: &MasterDb,
    path: &Path,
    info: &AudioInfo,
    title: Option<&str>,
    artist: Option<&str>,
) -> Result<NewContent> {
    let abs = crate::platform::canonicalize_clean(path)
        .with_context(|| format!("resolving {}", path.display()))?;
    if let Some((existing, existing_title)) = existing_row_for_path_with_title(db, &abs)? {
        bail!(
            "{} is already in rekordbox as {}",
            abs.display(),
            format_existing_track(&existing, &existing_title)
        );
    }
    if let Some((existing, existing_title)) = existing_row_for_verified_content(db, &abs, info)? {
        bail!(
            "{} has the same bytes as {}, already in rekordbox",
            abs.display(),
            format_existing_track(&existing, &existing_title)
        );
    }

    let file_type = info.rekordbox_file_type(&abs).ok_or_else(|| {
        anyhow!(
            "rekordbox cannot read {} (codec {:?})",
            abs.display(),
            info.codec
        )
    })?;
    // Refusing beats writing a row rekordbox imports, displays, and then will
    // not play: 0 is the "Unknown Format" code, and nothing may map to it.
    if file_type == UNPLAYABLE_FILE_TYPE {
        bail!(
            "cannot import {} with FileType 0 (unknown format, codec {:?})",
            abs.display(),
            info.codec
        );
    }

    let file_name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("{} has no filename", abs.display()))?;

    // Explicit override, then the file's own tags, then the filename stem — which
    // is the order rekordbox itself effectively uses.
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| info.tags.title.clone())
        .unwrap_or_else(|| {
            abs.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| file_name.clone())
        });

    let artist_name = artist
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .or_else(|| info.tags.artist.clone())
        .or_else(|| info.tags.album_artist.clone());
    let (artist_id, new_artist) = resolve_lookup(db, "djmdArtist", artist_name.as_deref())?;
    let (album_id, new_album) = resolve_lookup(db, "djmdAlbum", info.tags.album.as_deref())?;
    let (genre_id, new_genre) = resolve_lookup(db, "djmdGenre", info.tags.genre.as_deref())?;

    let (master_db_id, device_id) = device_identity(db)?;

    Ok(NewContent {
        id: fresh_content_id(db)?,
        uuid: uuid::Uuid::new_v4().to_string(),
        folder_path: crate::paths::rekordbox_folder_path(&abs),
        file_name,
        title,
        artist_id,
        new_artist,
        length: info.length_secs(),
        file_type,
        file_size: info.file_size as i64,
        sample_rate: info.sample_rate,
        bit_depth: info.bit_depth,
        // Rekordbox stores 0 here for lossless; keep whatever ffprobe said for
        // lossy and 0 otherwise.
        bit_rate: info.bit_rate.map(|b| b / 1000),
        content_link: content_link(db)?,
        master_db_id,
        device_id,
        album_id,
        genre_id,
        new_album,
        new_genre,
        comment: info.tags.comment.clone(),
        release_year: info.tags.year,
        track_no: info.tags.track_no,
        disc_no: info.tags.disc_no,
        artwork: None,
    })
}

/// A `djmdContent.ID` not already in use.
fn fresh_content_id(db: &MasterDb) -> Result<String> {
    db.unused_id("djmdContent", random_numeric_id)
}

/// A human-readable summary, for the confirmation prompt.
///
/// Every value that will be written, so nothing is inserted that the user has not
/// seen.
pub fn render(new: &NewContent) -> String {
    let mut s = String::new();
    s.push_str("would insert into djmdContent:\n");
    let mut row = |k: &str, v: String| s.push_str(&format!("  {k:<18} {v}\n"));
    row("ID", new.id.clone());
    row("UUID", new.uuid.clone());
    row("FolderPath", new.folder_path.clone());
    row("FileNameL", new.file_name.clone());
    row("Title", new.title.clone());
    let lookup = |id: &Option<String>, minted: &Option<NewLookup>| match (id, minted) {
        (Some(id), Some(m)) => format!("{id}  (new {} row: {:?})", m.table, m.name),
        (Some(id), None) => format!("{id}  (existing)"),
        _ => "NULL".into(),
    };
    row("ArtistID", lookup(&new.artist_id, &new.new_artist));
    row("AlbumID", lookup(&new.album_id, &new.new_album));
    row("GenreID", lookup(&new.genre_id, &new.new_genre));
    row("Length", format!("{}s", new.length));
    row(
        "TrackNo / DiscNo",
        format!("{} / {}", opt(new.track_no), opt(new.disc_no)),
    );
    row("ReleaseYear", opt(new.release_year));
    if let Some(c) = &new.comment {
        row("Commnt", format!("{c:?}"));
    }
    row(
        "FileType",
        format!(
            "{} ({})",
            new.file_type,
            crate::format::file_type_name(Some(new.file_type))
        ),
    );
    row("FileSize", new.file_size.to_string());
    row("SampleRate", opt(new.sample_rate));
    row("BitDepth", opt(new.bit_depth));
    row("BitRate", opt(new.bit_rate));
    row(
        "MasterDBID",
        new.master_db_id.clone().unwrap_or("NULL".into()),
    );
    row("MasterSongID", new.id.clone());
    row("DeviceID", new.device_id.clone().unwrap_or("NULL".into()));
    row("ContentLink", opt(new.content_link));
    row("Analysed", "0  (the transfer sets this)".into());
    row("ServiceID", "0  (local file, not cloud-managed)".into());
    row(
        "rb_local_synced",
        "0  (so rekordbox syncs it like any edit)".into(),
    );
    s
}

fn opt(v: Option<i64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "NULL".into())
}

/// The record written beside the backup so an insert can be undone without
/// archaeology.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UndoNote {
    pub content_id: String,
    pub content_uuid: String,
    pub folder_path: String,
    pub artist_id: Option<String>,
    /// Only set when we created the artist row, so undo does not remove an artist
    /// that was already there.
    pub created_artist: bool,
    pub inserted_at: String,
    pub backup: Option<String>,
}

impl UndoNote {
    /// Write next to `backup` as `<backup>.<content_id>.inserted.json`.
    ///
    /// Named per row, not per backup: one backup covers a whole batch of
    /// inserts, so a name derived from the backup alone meant each note
    /// overwrote the last and only the final row stayed undoable.
    pub fn write_beside(&self, backup: &Path) -> Result<PathBuf> {
        let mut name = backup.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".{}.inserted.json", self.content_id));
        let path = backup.with_file_name(name);
        std::fs::write(&path, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }
}

/// Collapse artist/album/genre rows that several plans would each mint.
///
/// `resolve_lookup` only asks the *database* whether a name exists, so planning
/// a batch before inserting any of it means two files by the same new artist
/// each mint their own `djmdArtist` row — the split-browser outcome
/// `resolve_lookup` exists to prevent. Planning is always done for the whole
/// batch up front (the confirmation has to show every row), so the batch has to
/// be reconciled against itself before the first insert.
///
/// Matching is by exact trimmed name, mirroring `resolve_lookup`'s `Name = ?1`.
pub fn dedupe_lookups(planned: &mut [NewContent]) {
    let mut seen: HashMap<(&'static str, String), String> = HashMap::new();
    for p in planned.iter_mut() {
        // Three disjoint field pairs, so each is reconciled on its own.
        fold(&mut seen, &mut p.artist_id, &mut p.new_artist);
        fold(&mut seen, &mut p.album_id, &mut p.new_album);
        fold(&mut seen, &mut p.genre_id, &mut p.new_genre);
    }
}

/// Point `id` at the first plan to mint this name, and drop the duplicate.
fn fold(
    seen: &mut HashMap<(&'static str, String), String>,
    id: &mut Option<String>,
    minted: &mut Option<NewLookup>,
) {
    let Some(lookup) = minted.as_ref() else {
        return;
    };
    let key = (lookup.table, lookup.name.clone());
    match seen.get(&key) {
        Some(first) => {
            *id = Some(first.clone());
            *minted = None;
        }
        None => {
            seen.insert(key, lookup.id.clone());
        }
    }
}

/// The track row itself.
///
/// Column set and constants taken from a row rekordbox created on this device:
/// rb_data_status 256, SearchStr NULL, ExtInfo "null", ColorID/VideoAssociate
/// "0", HotCueAutoLoad/DeliveryControl "on", OrgFolderPath NULL for local files.
/// `usn` is left NULL because that counter is server-assigned.
/// Named parameters, not positional: this writes 51 columns into the user's
/// library and a misaligned `?n` would put an album name in DiscNo without
/// anything failing.
const CONTENT_INSERT: &str = "INSERT INTO djmdContent
       (ID, FolderPath, FileNameL, FileNameS, Title,
        ArtistID, AlbumID, GenreID,
        BPM, Length, TrackNo, DiscNo, BitRate, BitDepth, FileType, Rating,
        ReleaseYear, Commnt, ImagePath,
        StockDate, DateCreated, ColorID, DJPlayCount,
        MasterDBID, MasterSongID,
        AnalysisDataPath, SearchStr, FileSize, SampleRate,
        Analysed, ContentLink, HotCueAutoLoad, DeliveryControl,
        SamplerTrackInfo, SamplerPlayOffset, SamplerGain, VideoAssociate,
        LyricStatus, ServiceID, OrgFolderPath, ExtInfo, DeviceID, UUID,
        rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
        usn, rb_local_usn, created_at, updated_at)
     VALUES
       (:id, :folder_path, :file_name, NULL, :title,
        :artist_id, :album_id, :genre_id,
        NULL, :length, :track_no, :disc_no, :bit_rate, :bit_depth, :file_type, 0,
        :release_year, :comment, :image_path,
        :today, :today, '0', 0,
        :master_db_id, :id,
        NULL, NULL, :file_size, :sample_rate,
        0, :content_link, 'on', 'on',
        0, 0, 0.0, '0',
        0, 0, NULL, 'null', :device_id, :uuid,
        256, 0, 0, 0,
        NULL, :usn, :now, :now)";

/// The insert for a name-keyed lookup table. `{}` is the table name.
///
/// The three tables do not share a column set: `djmdGenre` has no `SearchStr`,
/// so naming it here failed the whole import with "no column named SearchStr".
/// Only the columns all three have are named, which is every column this writes
/// a value to — `SearchStr` was being set to the NULL it defaults to anyway.
const LOOKUP_INSERT: &str = "INSERT INTO {} (ID, Name, UUID,
        rb_data_status, rb_local_data_status, rb_local_deleted, rb_local_synced,
        rb_local_usn, created_at, updated_at)
     VALUES (?1, ?2, ?3, 256, 0, 0, 0, ?4, ?5, ?5)";

/// Mint one row in a name-keyed lookup table.
fn insert_lookup(
    tx: &rusqlite::Transaction<'_>,
    lookup: &NewLookup,
    usn: i64,
    now: &str,
) -> Result<()> {
    tx.execute(
        &LOOKUP_INSERT.replace("{}", lookup.table),
        params![lookup.id, lookup.name, lookup.uuid, usn, now],
    )?;
    // `Compilation` is djmdAlbum's alone, and rekordbox writes 0 where this
    // left NULL. Set after the insert so the shared statement stays shared.
    if lookup.table == "djmdAlbum" {
        tx.execute(
            "UPDATE djmdAlbum SET Compilation = 0 WHERE ID = ?1",
            params![lookup.id],
        )?;
    }
    Ok(())
}

/// The column names an INSERT statement lists, in order.
fn named_columns(insert: &str) -> Vec<&str> {
    let open = insert.find('(').expect("an INSERT names its columns");
    let close = open + insert[open..].find(')').expect("unclosed column list");
    split_list(&insert[open + 1..close])
}

fn split_list(s: &str) -> Vec<&str> {
    s.split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect()
}

/// Columns of `wanted` that `table` does not have.
///
/// The table name is interpolated because `PRAGMA` takes no bound parameters.
/// Every name reaching here is one of this module's own constants.
pub(crate) fn missing_columns(db: &MasterDb, table: &str, wanted: &[&str]) -> Result<Vec<String>> {
    let mut stmt = db.conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let have: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if have.is_empty() {
        bail!("this database has no {table} table");
    }
    Ok(wanted
        .iter()
        .filter(|c| !have.iter().any(|h| h.eq_ignore_ascii_case(c)))
        .map(|c| c.to_string())
        .collect())
}

/// Refuse the import when this rekordbox's schema is not the one the statements
/// below were written against.
///
/// Up front, and naming the table: the missing `SearchStr` on `djmdGenre`
/// surfaced as a bare "no column named SearchStr" from inside the transaction,
/// which said nothing about which of the four tables it meant.
pub fn check_schema(db: &MasterDb, new: &NewContent) -> Result<()> {
    let content = named_columns(CONTENT_INSERT);
    let lookup = named_columns(LOOKUP_INSERT);

    let lookups = [&new.new_artist, &new.new_album, &new.new_genre]
        .into_iter()
        .flatten()
        .map(|l| (l.table, &lookup));
    let mut problems: Vec<String> = Vec::new();
    for (table, wanted) in [("djmdContent", &content)].into_iter().chain(lookups) {
        let missing = missing_columns(db, table, wanted)?;
        if !missing.is_empty() {
            problems.push(format!("{table} has no {}", missing.join(", ")));
        }
    }

    if !problems.is_empty() {
        bail!("unsupported import schema: {}", problems.join("; "));
    }
    Ok(())
}

/// Insert the row (and its artist, if new).
///
/// Takes `&mut MasterDb` and does its own transaction and USN allocation, in the
/// same shape as `apply_plan`. The caller is responsible for the backup and the
/// running-rekordbox preflight.
pub fn insert(db: &mut MasterDb, new: &NewContent) -> Result<UndoNote> {
    // Re-check inside the write path: something may have imported the file
    // between the plan and the confirmation.
    if let Some(existing) = existing_row_for_path(db, Path::new(&new.folder_path))? {
        bail!("{} was imported already as {existing}", new.folder_path);
    }
    // Before the transaction, so a schema mismatch cannot half-write anything.
    check_schema(db, new)?;

    // Before the transaction too, since the files are not part of it. A cover is
    // cosmetic and a track row is not, so a failure here warns and moves on.
    let image_path = install_artwork(db, new);

    let base_usn = db.read_local_usn()?;
    let mut next_usn = base_usn;
    let mut allocate = || {
        next_usn += 1;
        next_usn
    };
    let now = now_db_string();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();

    let tx = db.conn.unchecked_transaction()?;

    for lookup in [&new.new_artist, &new.new_album, &new.new_genre]
        .into_iter()
        .flatten()
    {
        insert_lookup(&tx, lookup, allocate(), &now)?;
    }

    tx.execute(
        CONTENT_INSERT,
        rusqlite::named_params! {
            ":id": new.id,
            ":folder_path": new.folder_path,
            ":file_name": new.file_name,
            ":title": new.title,
            ":artist_id": new.artist_id,
            ":album_id": new.album_id,
            ":genre_id": new.genre_id,
            ":length": new.length,
            ":track_no": new.track_no.unwrap_or(0),
            ":disc_no": new.disc_no.unwrap_or(0),
            ":bit_rate": new.bit_rate.unwrap_or(0),
            ":bit_depth": new.bit_depth,
            ":file_type": new.file_type,
            ":release_year": new.release_year,
            ":comment": new.comment,
            ":image_path": image_path,
            ":today": today,
            ":master_db_id": new.master_db_id,
            ":file_size": new.file_size,
            ":sample_rate": new.sample_rate,
            ":content_link": new.content_link,
            ":device_id": new.device_id,
            ":uuid": new.uuid,
            ":usn": allocate(),
            ":now": now,
        },
    )?;

    db.write_local_usn(next_usn)?;
    tx.commit()?;

    Ok(UndoNote {
        content_id: new.id.clone(),
        content_uuid: new.uuid.clone(),
        folder_path: new.folder_path.clone(),
        artist_id: new.artist_id.clone(),
        created_artist: new.new_artist.is_some(),
        inserted_at: now,
        backup: None,
    })
}

/// Put this row's cover into rekordbox's artwork cache, returning the
/// `ImagePath` to store.
///
/// Three sources, in order: one the caller staged, the audio file's own embedded
/// cover — where the download path leaves it, so a plain `import` of any tagged
/// file is covered too — and finally a [`crate::artwork::sidecar_for`] file, for
/// the containers that cannot carry a cover at all.
///
/// `None` for every failure, warned about but never fatal: a track row without a
/// browser tile is worth having, and rekordbox fills the tile in itself the next
/// time it reads the file.
fn install_artwork(db: &MasterDb, new: &NewContent) -> Option<String> {
    let share = db.app_dir.join("share");
    let audio = Path::new(&new.folder_path);
    let (staged, sidecar);
    let cover = match &new.artwork {
        Some(p) => p.as_path(),
        None => {
            let scratch = crate::paths::scratch_root()
                .ok()?
                .join(format!("art-{}.jpg", new.uuid));
            match crate::artwork::extract(audio, &scratch) {
                Ok(true) => {
                    staged = ScratchFile(scratch);
                    staged.0.as_path()
                }
                Ok(false) => {
                    // No embedded cover is ordinary, not worth a warning; fall
                    // back to a sidecar if the download left one.
                    sidecar = crate::artwork::sidecar_for(audio).filter(|p| p.exists())?;
                    sidecar.as_path()
                }
                Err(e) => {
                    crate::acquire::note_line(&format!(
                        "warning: could not read cover art from {}: {e}",
                        new.folder_path
                    ));
                    return None;
                }
            }
        }
    };
    match crate::artwork::install(&share, &new.uuid, cover) {
        Ok(rel) => Some(rel),
        Err(e) => {
            crate::acquire::note_line(&format!(
                "warning: could not install cover art for {}: {e}",
                new.folder_path
            ));
            None
        }
    }
}

use crate::artwork::ScratchFile;

/// Mark a row deleted, the way rekordbox does.
///
/// Not a `DELETE`: on a synced library a hard delete would leave the other
/// devices holding a row for a file they do not have. Setting
/// `rb_local_deleted = 1` with a fresh USN makes the removal itself something
/// rekordbox propagates.
pub fn tombstone(db: &mut MasterDb, content_id: &str, expect_uuid: Option<&str>) -> Result<()> {
    tombstone_tracks(db, &[(content_id, expect_uuid)]).map(|_| ())
}

/// Mark a batch deleted in a single transaction, with a fresh USN per track.
/// The expected UUID protects against an ID being reused since selection.
pub fn tombstone_tracks(db: &MasterDb, tracks: &[(&str, Option<&str>)]) -> Result<usize> {
    if tracks.is_empty() {
        return Ok(0);
    }
    let tx = db.conn.unchecked_transaction()?;
    let has_playlist_entries: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='djmdSongPlaylist')",
        [],
        |r| r.get(0),
    )?;
    let mut usn = db.read_local_usn()?;
    let now = now_db_string();
    let mut count = 0;
    let mut affected_playlists: Vec<String> = Vec::new();
    for &(id, expected) in tracks {
        let found: Option<(Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT UUID, rb_local_deleted FROM djmdContent WHERE ID = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((uuid, deleted)) = found else {
            bail!("track {id} is not in the database");
        };
        if expected.is_some_and(|value| value != uuid.as_deref().unwrap_or_default()) {
            bail!("track {id} has changed identity. Reload the library before deleting it.");
        }
        if deleted == Some(1) {
            continue;
        }
        usn += 1;
        let n = tx.execute(
            "UPDATE djmdContent
             SET rb_local_deleted = 1, rb_local_synced = 0, rb_local_usn = ?2, updated_at = ?3
             WHERE ID = ?1",
            params![id, usn, now],
        )?;
        if n != 1 {
            bail!("expected to update 1 row for track {id}, updated {n}");
        }
        // Also tombstone any playlist memberships referencing this track so
        // Rekordbox USB export never hits a blank ghost entry.
        if has_playlist_entries {
            let entry_rows: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT ID, PlaylistID FROM djmdSongPlaylist
                     WHERE ContentID = ?1 AND COALESCE(rb_local_deleted, 0) = 0",
                )?;
                stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for (sp_id, playlist_id) in entry_rows {
                usn += 1;
                tx.execute(
                    "UPDATE djmdSongPlaylist
                     SET rb_local_deleted = 1, rb_data_status = 258, rb_local_synced = 0,
                         rb_local_usn = ?2, updated_at = ?3
                     WHERE ID = ?1 AND COALESCE(rb_local_deleted, 0) = 0",
                    params![sp_id, usn, now],
                )?;
                if !affected_playlists.contains(&playlist_id) {
                    affected_playlists.push(playlist_id);
                }
            }
        }
        count += 1;
    }
    for playlist_id in affected_playlists {
        let remaining: Vec<(String, Option<i64>)> = {
            let mut stmt = tx.prepare(
                "SELECT ID, TrackNo FROM djmdSongPlaylist
                 WHERE PlaylistID = ?1 AND COALESCE(rb_local_deleted, 0) = 0
                 ORDER BY TrackNo ASC, ID ASC",
            )?;
            stmt.query_map([&playlist_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (idx, (sp_id, old_no)) in remaining.into_iter().enumerate() {
            let new_no = (idx + 1) as i64;
            if old_no != Some(new_no) {
                usn += 1;
                tx.execute(
                    "UPDATE djmdSongPlaylist
                     SET TrackNo = ?2,
                         rb_data_status = CASE rb_data_status WHEN 256 THEN 257 ELSE rb_data_status END,
                         rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
                     WHERE ID = ?1 AND COALESCE(rb_local_deleted, 0) = 0",
                    params![sp_id, new_no, usn, now],
                )?;
            }
        }
    }
    if count > 0 {
        db.write_local_usn(usn)?;
    }
    tx.commit()?;
    Ok(count)
}

/// The ANLZ path a freshly inserted row would use, for reporting.
pub fn anlz_path_for(new: &NewContent) -> String {
    derive_anlz_path(&new.uuid)
}

/// One row whose `FileType` disagrees with the file it points at.
#[derive(Debug, Clone, PartialEq)]
pub struct FileTypeFix {
    pub content_id: String,
    pub path: String,
    pub current: Option<i64>,
    pub correct: i64,
    /// True where the current value is the one rekordbox will not play.
    pub unplayable: bool,
}

/// Find rows whose `FileType` does not match what the file actually is.
///
/// Covers local rows and Cloud Library Sync rows whose files are synced to this
/// machine; a cloud row exported to USB carries its `FileType` just the same.
/// Reads every candidate off disk rather than trusting the extension, and skips
/// anything unreadable — a file that has moved is a different problem, and
/// guessing at its format to "fix" the row would be worse than leaving it.
pub fn scan_file_types(db: &MasterDb) -> Result<Vec<FileTypeFix>> {
    let mut stmt = db.conn.prepare(
        "SELECT ID, FolderPath, FileType, ServiceID FROM djmdContent
         WHERE (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
           AND (FolderPath LIKE '/%' OR FolderPath LIKE '_:/%' OR FolderPath LIKE '_:\\%')",
    )?;
    let rows: Vec<(String, String, Option<i64>, Option<i64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let cloud_root = crate::paths::cloud_sync_root();
    let mut fixes = Vec::new();
    for (content_id, path, current, service_id) in rows {
        let on_disk = match crate::format::origin(current, Some(&path), service_id) {
            crate::format::Origin::Local => PathBuf::from(&path),
            crate::format::Origin::Cloud => match &cloud_root {
                Some(root) => root.join(path.trim_start_matches('/')),
                None => continue,
            },
            crate::format::Origin::Stream => continue,
        };
        if !on_disk.exists() || crate::presence::online_only(&on_disk) {
            continue;
        }
        let Ok(info) = crate::audio::probe(&on_disk) else {
            continue;
        };
        let Some(correct) = info.rekordbox_file_type(&on_disk) else {
            continue;
        };
        if current != Some(correct) {
            fixes.push(FileTypeFix {
                content_id,
                path,
                current,
                correct,
                unplayable: current == Some(UNPLAYABLE_FILE_TYPE),
            });
        }
    }
    Ok(fixes)
}

/// Write the corrected `FileType`s, one USN per row so Cloud Library Sync sees
/// each as its own edit. The caller owns the backup and the running-rekordbox
/// refuse, the same as every other write here.
pub fn apply_file_type_fixes(db: &mut MasterDb, fixes: &[FileTypeFix]) -> Result<usize> {
    if fixes.is_empty() {
        return Ok(0);
    }
    let base_usn = db.read_local_usn()?;
    let now = now_db_string();
    let tx = db.conn.unchecked_transaction()?;
    for (i, fix) in fixes.iter().enumerate() {
        let usn = base_usn + 1 + i as i64;
        let n = tx.execute(
            "UPDATE djmdContent
             SET FileType = ?2, rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
             WHERE ID = ?1",
            params![fix.content_id, fix.correct, usn, now],
        )?;
        if n != 1 {
            bail!(
                "expected to update track {}, updated {n} rows",
                fix.content_id
            );
        }
    }
    let next_usn = base_usn + fixes.len() as i64;
    db.write_local_usn(next_usn)?;
    tx.commit()?;
    Ok(fixes.len())
}

/// Where a backfilled cover is going to come from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ArtworkSource {
    /// Embedded in the audio file — what a download leaves behind.
    Embedded,
    /// A [`crate::artwork::sidecar_for`] file, for containers that cannot embed.
    Sidecar,
}

impl std::fmt::Display for ArtworkSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Embedded => write!(f, "embedded"),
            Self::Sidecar => write!(f, "sidecar"),
        }
    }
}

/// One local row with no cover whose file has one to give it.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtworkFix {
    pub content_id: String,
    /// The artwork path is derived from this, so it has to come from the row.
    pub uuid: String,
    pub path: String,
    pub source: ArtworkSource,
}

/// A local row with no cover and nothing on disk to give it one.
///
/// Carries what a backend search needs, so finding art for it never has to go
/// back to the database.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtworkGap {
    pub content_id: String,
    pub uuid: String,
    pub path: String,
    pub title: String,
    pub artist: Option<String>,
    pub duration_secs: Option<i64>,
    /// What the row currently claims. Embedding a cover changes the real size,
    /// so the row has to be corrected in the same breath — see
    /// [`apply_source_covers`].
    pub file_size: i64,
}

/// What one pass over the local library found, split by what can fix it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtworkScan {
    /// Rows whose own file can supply the cover, free and certain.
    pub local: Vec<ArtworkFix>,
    /// Rows that would need a cover found somewhere else.
    pub gaps: Vec<ArtworkGap>,
    /// Rows with no cover whose file is not on this machine. Nothing here can
    /// help them, and counting them stops the totals looking like the whole
    /// story when most of a synced library lives on another machine.
    pub absent: usize,
}

/// Find local rows with no `ImagePath` whose file can supply one.
///
/// Read-only: one ffprobe per candidate to see whether a cover is there at all,
/// and no extraction until [`apply_artwork_fixes`] runs. Rows whose file has
/// moved are skipped rather than reported — a missing file is a different
/// problem, and this must not be the thing that tells you about it.
pub fn scan_artwork(db: &MasterDb) -> Result<ArtworkScan> {
    // Artist by join rather than a second query per row: this walks the whole
    // local library and a lookup each would dominate the ffprobe cost.
    let mut stmt = db.conn.prepare(
        "SELECT c.ID, c.UUID, c.FolderPath, c.Title, a.Name, c.Length, c.FileSize
         FROM djmdContent c LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
         WHERE (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)
           AND c.ServiceID = 0
           AND (c.FolderPath LIKE '/%' OR c.FolderPath LIKE '_:/%' OR c.FolderPath LIKE '_:\\%')
           AND (c.ImagePath IS NULL OR c.ImagePath = '')",
    )?;
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    );
    let rows: Vec<Row> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<std::result::Result<_, _>>()?;

    let mut scan = ArtworkScan::default();
    for (content_id, uuid, path, title, artist, length, file_size) in rows {
        let p = Path::new(&path);
        if !p.is_file() {
            scan.absent += 1;
            continue;
        }
        let source = match crate::artwork::has_embedded(p) {
            Ok(true) => Some(ArtworkSource::Embedded),
            Ok(false) => crate::artwork::sidecar_for(p)
                .filter(|s| s.exists())
                .map(|_| ArtworkSource::Sidecar),
            // Unreadable is not the same as coverless, and guessing either way
            // would be wrong — a file ffprobe cannot open is nobody's cover.
            Err(_) => continue,
        };
        match source {
            Some(source) => scan.local.push(ArtworkFix {
                content_id,
                uuid,
                path,
                source,
            }),
            // Nothing on disk to take. Only worth a source search if there is
            // something to search *with*.
            None => {
                let Some(title) = title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                else {
                    continue;
                };
                scan.gaps.push(ArtworkGap {
                    content_id,
                    uuid,
                    path,
                    title,
                    artist: artist
                        .map(|a| a.trim().to_string())
                        .filter(|a| !a.is_empty()),
                    duration_secs: length.filter(|l| *l > 0),
                    file_size: file_size.unwrap_or(0),
                });
            }
        }
    }
    Ok(scan)
}

/// Install each cover and point its row at it, one USN per row.
///
/// The files are written before the transaction, since they cannot be part of
/// one. A row whose cover will not install is warned about and left alone rather
/// than failing the batch — the same call every other artwork path here makes.
///
/// The caller owns the backup and the running-rekordbox refuse.
pub fn apply_artwork_fixes(db: &mut MasterDb, fixes: &[ArtworkFix]) -> Result<usize> {
    let share = db.app_dir.join("share");
    let mut installed: Vec<(&str, String)> = Vec::new();
    for fix in fixes {
        let audio = Path::new(&fix.path);
        let staged;
        let cover = match fix.source {
            ArtworkSource::Embedded => {
                let scratch = crate::paths::scratch_root()?.join(format!("art-{}.jpg", fix.uuid));
                match crate::artwork::extract(audio, &scratch) {
                    Ok(true) => {
                        staged = ScratchFile(scratch);
                        staged.0.clone()
                    }
                    // The file changed under us between the scan and now.
                    Ok(false) => continue,
                    Err(e) => {
                        crate::acquire::note_line(&format!("warning: {}: {e}", fix.path));
                        continue;
                    }
                }
            }
            ArtworkSource::Sidecar => match crate::artwork::sidecar_for(audio) {
                Some(s) => s,
                None => continue,
            },
        };
        match crate::artwork::install(&share, &fix.uuid, &cover) {
            Ok(rel) => installed.push((&fix.content_id, rel)),
            Err(e) => {
                crate::acquire::note_line(&format!("warning: {}: {e}", fix.path));
            }
        }
    }
    if installed.is_empty() {
        return Ok(0);
    }

    let base_usn = db.read_local_usn()?;
    let now = now_db_string();
    let tx = db.conn.unchecked_transaction()?;
    for (i, (content_id, rel)) in installed.iter().enumerate() {
        let usn = base_usn + 1 + i as i64;
        let n = tx.execute(
            "UPDATE djmdContent
             SET ImagePath = ?2, rb_local_synced = 0, rb_local_usn = ?3, updated_at = ?4
             WHERE ID = ?1",
            params![content_id, rel, usn, now],
        )?;
        if n != 1 {
            bail!("expected to update track {content_id}, updated {n} rows");
        }
    }
    db.write_local_usn(base_usn + installed.len() as i64)?;
    tx.commit()?;
    Ok(installed.len())
}

/// A cover found somewhere other than the audio file, ready to be applied.
#[derive(Debug, Clone)]
pub struct SourceCover {
    pub content_id: String,
    pub uuid: String,
    /// The track's audio file, which the cover is embedded into.
    pub audio: PathBuf,
    /// The image on disk, already checked to be one.
    pub image: PathBuf,
}

/// Install covers found from a source, embed them, and correct the rows.
///
/// Unlike [`apply_artwork_fixes`] this also rewrites `FileSize`. Embedding into
/// a file that already has a row makes the stored size wrong, and that size is
/// what [`existing_row_for_content`] dedups on — so leaving it stale would make
/// every later import of the same audio look like a new track. The audio stream
/// itself is copied, not re-encoded, so cues and fingerprints are unaffected.
///
/// A cover that will not install or embed is warned about and skipped; the rest
/// of the batch still lands.
///
/// Returns the rows updated, and the content ids whose audio file was rewritten.
pub fn apply_source_covers(
    db: &mut MasterDb,
    covers: &[SourceCover],
) -> Result<(usize, Vec<String>)> {
    let share = db.app_dir.join("share");
    // (content_id, ImagePath, new FileSize when the file was rewritten)
    let mut done: Vec<(&str, String, Option<i64>)> = Vec::new();

    for c in covers {
        let rel = match crate::artwork::install(&share, &c.uuid, &c.image) {
            Ok(rel) => rel,
            Err(e) => {
                crate::acquire::note_line(&format!("warning: {}: {e}", c.audio.display()));
                continue;
            }
        };
        // The cache art is already valid, so a failed embed still leaves the
        // row worth pointing at it — only the size stays as it was.
        let size = if c.audio.is_file() && crate::artwork::container_holds_art(&c.audio) {
            match crate::artwork::embed(&c.audio, &c.image) {
                Ok(()) => std::fs::metadata(&c.audio).ok().map(|m| m.len() as i64),
                Err(e) => {
                    crate::acquire::note_line(&format!(
                        "warning: could not embed into {}: {e}",
                        c.audio.display()
                    ));
                    None
                }
            }
        } else {
            None
        };
        done.push((&c.content_id, rel, size));
    }
    if done.is_empty() {
        return Ok((0, Vec::new()));
    }

    let base_usn = db.read_local_usn()?;
    let now = now_db_string();
    let tx = db.conn.unchecked_transaction()?;
    for (i, (content_id, rel, size)) in done.iter().enumerate() {
        let usn = base_usn + 1 + i as i64;
        // COALESCE so one statement covers both cases: a rewritten file gets its
        // new size, an untouched one keeps the value already there.
        let n = tx.execute(
            "UPDATE djmdContent
             SET ImagePath = ?2, FileSize = COALESCE(?3, FileSize),
                 rb_local_synced = 0, rb_local_usn = ?4, updated_at = ?5
             WHERE ID = ?1",
            params![content_id, rel, size, usn, now],
        )?;
        if n != 1 {
            bail!("expected to update track {content_id}, updated {n} rows");
        }
    }
    db.write_local_usn(base_usn + done.len() as i64)?;
    tx.commit()?;
    let rewritten = done
        .iter()
        .filter(|(_, _, size)| size.is_some())
        .map(|(id, _, _)| id.to_string())
        .collect();
    Ok((done.len(), rewritten))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_tracks_rolls_back_the_batch_if_an_id_was_reused() {
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory().unwrap(),
            app_dir: ".".into(),
        };
        db.conn
            .execute_batch(
                "CREATE TABLE agentRegistry (registry_id TEXT, int_1 INTEGER, updated_at TEXT);
                 INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, NULL);
                 CREATE TABLE djmdContent (
                     ID TEXT, UUID TEXT, rb_local_deleted INTEGER, rb_local_synced INTEGER,
                     rb_local_usn INTEGER, updated_at TEXT
                 );
                 INSERT INTO djmdContent VALUES
                     ('1', 'first', 0, 1, 3, NULL), ('2', 'second', NULL, 1, 5, NULL);",
            )
            .unwrap();
        let live_count = || {
            db.conn
                .query_row(
                    "SELECT count(*) FROM djmdContent WHERE COALESCE(rb_local_deleted, 0) = 0",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert!(tombstone_tracks(&db, &[("1", Some("first")), ("2", Some("stale"))]).is_err());
        assert_eq!(live_count(), 2);
        assert_eq!(db.read_local_usn().unwrap(), 10);

        let tracks = [("1", Some("first")), ("2", Some("second"))];
        assert_eq!(tombstone_tracks(&db, &tracks).unwrap(), 2);
        assert_eq!(live_count(), 0);
        assert_eq!(tombstone_tracks(&db, &tracks).unwrap(), 0);
        assert_eq!(db.read_local_usn().unwrap(), 12);
    }

    #[test]
    fn tombstone_tracks_drops_playlist_entries_and_renumbers() {
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory().unwrap(),
            app_dir: ".".into(),
        };
        db.conn
            .execute_batch(
                "CREATE TABLE agentRegistry (registry_id TEXT, int_1 INTEGER, updated_at TEXT);
                 INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, NULL);
                 CREATE TABLE djmdContent (
                     ID TEXT, UUID TEXT, rb_local_deleted INTEGER, rb_local_synced INTEGER,
                     rb_local_usn INTEGER, updated_at TEXT
                 );
                 CREATE TABLE djmdSongPlaylist (
                     ID TEXT PRIMARY KEY, PlaylistID TEXT, ContentID TEXT, TrackNo INTEGER,
                     rb_data_status INTEGER, rb_local_deleted INTEGER, rb_local_synced INTEGER,
                     rb_local_usn INTEGER, updated_at TEXT
                 );
                 INSERT INTO djmdContent VALUES
                     ('1', 'u1', 0, 1, 1, NULL),
                     ('2', 'u2', 0, 1, 2, NULL),
                     ('3', 'u3', 0, 1, 3, NULL);
                 INSERT INTO djmdSongPlaylist VALUES
                     ('sp1', 'pl1', '1', 1, 256, 0, 1, 1, NULL),
                     ('sp2', 'pl1', '2', 2, 256, 0, 1, 2, NULL),
                     ('sp3', 'pl1', '3', 3, 256, 0, 1, 3, NULL);",
            )
            .unwrap();

        assert_eq!(tombstone_tracks(&db, &[("2", Some("u2"))]).unwrap(), 1);

        let sp2_del: i64 = db
            .conn
            .query_row(
                "SELECT rb_local_deleted FROM djmdSongPlaylist WHERE ID='sp2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sp2_del, 1);

        let live: Vec<(String, i64)> = db
            .conn
            .prepare(
                "SELECT ID, TrackNo FROM djmdSongPlaylist
                 WHERE PlaylistID='pl1' AND COALESCE(rb_local_deleted, 0) = 0
                 ORDER BY TrackNo",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(live, vec![("sp1".into(), 1), ("sp3".into(), 2)]);
    }
    use crate::audio::AudioInfo;

    /// The columns an INSERT supplies values for, so a test can compare the two
    /// halves of a statement it must not desync.
    fn supplied_values(insert: &str) -> Vec<&str> {
        let at = insert.find("VALUES").expect("an INSERT supplies values");
        let open = at + insert[at..].find('(').expect("no value list");
        let close = open + insert[open..].find(')').expect("unclosed value list");
        split_list(&insert[open + 1..close])
    }

    #[test]
    fn every_insert_supplies_exactly_one_value_per_column_it_names() {
        // These statements are long enough that a column added to one half and
        // not the other is easy to miss, and SQLite would only say "N values for
        // M columns" at import time.
        for (what, sql) in [("djmdContent", CONTENT_INSERT), ("lookup", LOOKUP_INSERT)] {
            let cols = named_columns(sql);
            let vals = supplied_values(sql);
            assert_eq!(
                cols.len(),
                vals.len(),
                "{what}: {} columns, {} values",
                cols.len(),
                vals.len()
            );
            assert!(cols.len() > 1, "{what}: the column list did not parse");
        }
    }

    /// A database whose tables carry exactly the columns the inserts name, minus
    /// anything in `drop_from`.
    fn schema_db(drop_from: &[(&str, &str)]) -> MasterDb {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let tables = [
            ("djmdContent", named_columns(CONTENT_INSERT)),
            ("djmdArtist", named_columns(LOOKUP_INSERT)),
            ("djmdAlbum", named_columns(LOOKUP_INSERT)),
            ("djmdGenre", named_columns(LOOKUP_INSERT)),
        ];
        for (table, columns) in tables {
            let mut cols: Vec<String> = columns
                .iter()
                .filter(|c| !drop_from.contains(&(table, c)))
                .map(|c| format!("{c} TEXT"))
                .collect();
            // Only djmdAlbum has it, which is the whole reason it is set apart
            // from the shared lookup insert.
            if table == "djmdAlbum" {
                cols.push("Compilation INTEGER".into());
            }
            conn.execute_batch(&format!("CREATE TABLE {table} ({})", cols.join(", ")))
                .unwrap();
        }
        MasterDb {
            conn,
            app_dir: std::path::PathBuf::from("."),
        }
    }

    fn with_genre() -> NewContent {
        NewContent {
            new_genre: Some(NewLookup {
                table: "djmdGenre",
                id: "1".into(),
                uuid: "u".into(),
                name: "ducter".into(),
            }),
            ..content()
        }
    }

    #[test]
    fn a_schema_carrying_every_named_column_passes_the_preflight() {
        check_schema(&schema_db(&[]), &with_genre()).unwrap();
    }

    #[test]
    fn the_preflight_names_the_table_and_the_column_that_is_missing() {
        // The failure that prompted this: the error said "no column named
        // SearchStr" and nothing about which of the four tables meant it.
        let db = schema_db(&[("djmdGenre", "Name")]);
        let e = check_schema(&db, &with_genre()).unwrap_err().to_string();
        assert!(e.contains("djmdGenre"), "{e}");
        assert!(e.contains("Name"), "{e}");
    }

    #[test]
    fn the_preflight_says_so_when_a_table_is_absent_entirely() {
        let db = schema_db(&[]);
        db.conn.execute_batch("DROP TABLE djmdGenre").unwrap();
        let e = check_schema(&db, &with_genre()).unwrap_err().to_string();
        assert!(e.contains("no djmdGenre table"), "{e}");
    }

    #[test]
    fn a_lookup_table_is_only_checked_when_something_is_going_into_it() {
        // No genre in the tags means no genre row, so a genre table this build
        // does not recognise must not block the import.
        let db = schema_db(&[("djmdGenre", "Name")]);
        check_schema(&db, &content()).unwrap();
    }

    #[test]
    fn a_lookup_row_lands_in_every_table_including_one_without_searchstr() {
        // The three tables do not share a column set. Naming `SearchStr` failed
        // the whole import on `djmdGenre`, which does not have it, so the insert
        // must name only what all three do.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for (table, search_str) in [
            ("djmdArtist", ", SearchStr TEXT"),
            ("djmdAlbum", ", SearchStr TEXT, Compilation INTEGER"),
            ("djmdGenre", ""),
        ] {
            conn.execute_batch(&format!(
                "CREATE TABLE {table} (
                     ID TEXT PRIMARY KEY, Name TEXT, UUID TEXT{search_str},
                     rb_data_status INTEGER, rb_local_data_status INTEGER,
                     rb_local_deleted INTEGER, rb_local_synced INTEGER,
                     rb_local_usn INTEGER, created_at TEXT, updated_at TEXT)"
            ))
            .unwrap();
        }

        let tx = conn.unchecked_transaction().unwrap();
        for table in ["djmdArtist", "djmdAlbum", "djmdGenre"] {
            let lookup = NewLookup {
                table,
                id: "1".into(),
                uuid: "u".into(),
                name: "ducter".into(),
            };
            insert_lookup(&tx, &lookup, 7, "2026-01-01 00:00:00.000 +00:00")
                .unwrap_or_else(|e| panic!("{table}: {e}"));
        }
        tx.commit().unwrap();

        for table in ["djmdArtist", "djmdAlbum", "djmdGenre"] {
            let name: String = conn
                .query_row(&format!("SELECT Name FROM {table}"), [], |r| r.get(0))
                .unwrap_or_else(|e| panic!("{table}: {e}"));
            assert_eq!(name, "ducter", "{table}");
        }
        // rekordbox writes 0 here; the shared insert left it NULL.
        let compilation: Option<i64> = conn
            .query_row("SELECT Compilation FROM djmdAlbum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(compilation, Some(0));
    }

    fn info() -> AudioInfo {
        AudioInfo {
            duration_secs: 310.588,
            sample_rate: Some(44100),
            bit_depth: Some(16),
            channels: Some(2),
            bit_rate: Some(1_064_321),
            codec: Some("flac".into()),
            file_size: 41_330_706,
            tags: crate::audio::Tags {
                title: Some("TELL ME".into()),
                artist: Some("OJC".into()),
                album: Some("cursed003".into()),
                year: Some(2026),
                track_no: Some(8),
                ..Default::default()
            },
        }
    }

    fn content() -> NewContent {
        NewContent {
            id: "227191147".into(),
            uuid: "14cc296b-0338-49de-88fe-41662820bdc4".into(),
            folder_path: "/Users/x/Music/OJC - TELL ME.flac".into(),
            file_name: "OJC - TELL ME.flac".into(),
            title: "TELL ME".into(),
            artist_id: Some("666000868".into()),
            album_id: Some("1189904700".into()),
            genre_id: None,
            new_artist: None,
            new_album: None,
            new_genre: None,
            comment: Some("Visit https://prodojc.bandcamp.com".into()),
            release_year: Some(2026),
            track_no: Some(8),
            disc_no: None,
            length: 311,
            file_type: 5,
            file_size: 41_330_706,
            sample_rate: Some(44100),
            bit_depth: Some(16),
            bit_rate: Some(1064),
            content_link: Some(2885134),
            master_db_id: Some("2768718261".into()),
            device_id: Some("f742efc6-df09-4a29-876e-fdc38806710b".into()),
            artwork: None,
        }
    }

    /// A plan that mints a brand-new artist row, as `resolve_lookup` does when
    /// the name is not already in `djmdArtist`.
    fn minting(id: &str, artist_row_id: &str, artist: &str) -> NewContent {
        NewContent {
            id: id.into(),
            artist_id: Some(artist_row_id.into()),
            new_artist: Some(NewLookup {
                table: "djmdArtist",
                id: artist_row_id.into(),
                uuid: format!("uuid-{artist_row_id}"),
                name: artist.into(),
            }),
            ..content()
        }
    }

    #[test]
    fn one_new_artist_across_a_batch_becomes_one_row() {
        // The split-browser bug: planning happens before inserting, so both
        // files asked the database, neither saw the other, and each minted.
        let mut batch = [
            minting("1", "aaa", "Burial"),
            minting("2", "bbb", "Burial"),
            minting("3", "ccc", "Zomby"),
        ];
        dedupe_lookups(&mut batch);

        assert!(batch[0].new_artist.is_some(), "the first one still mints");
        assert!(batch[1].new_artist.is_none(), "the second must not mint");
        assert_eq!(batch[1].artist_id.as_deref(), Some("aaa"));
        // A different name is untouched.
        assert!(batch[2].new_artist.is_some());
        assert_eq!(batch[2].artist_id.as_deref(), Some("ccc"));
    }

    #[test]
    fn dedupe_keeps_the_three_lookup_kinds_apart() {
        // Same name, different table: an album called "Burial" is not the
        // artist Burial, and collapsing them would repoint the wrong column.
        let mut a = minting("1", "aaa", "Burial");
        a.new_album = Some(NewLookup {
            table: "djmdAlbum",
            id: "alb".into(),
            uuid: "u".into(),
            name: "Burial".into(),
        });
        a.album_id = Some("alb".into());
        let mut batch = [a];
        dedupe_lookups(&mut batch);
        assert!(batch[0].new_artist.is_some());
        assert!(batch[0].new_album.is_some());
        assert_eq!(batch[0].album_id.as_deref(), Some("alb"));
    }

    #[test]
    fn an_undo_note_is_named_per_row_not_per_backup() {
        // One backup covers a whole batch, so notes named after it overwrote
        // each other and only the last row stayed undoable.
        let dir = std::env::temp_dir().join(format!("rr-note-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("master.db.20260101T000000000Z.bak");

        let note = |content_id: &str| UndoNote {
            content_id: content_id.into(),
            content_uuid: "u".into(),
            folder_path: "/x.flac".into(),
            artist_id: None,
            created_artist: false,
            inserted_at: "now".into(),
            backup: None,
        };
        let first = note("111").write_beside(&backup).unwrap();
        let second = note("222").write_beside(&backup).unwrap();

        assert_ne!(first, second, "two inserts must not share a note file");
        assert!(first.exists() && second.exists());
        assert!(first.to_string_lossy().contains("111"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_confirmation_shows_every_value_that_will_be_written() {
        let s = render(&content());
        for expected in [
            "227191147",
            "14cc296b",
            "TELL ME",
            "FileType",
            "FLAC",
            "2768718261",
            "ContentLink",
            "2885134",
        ] {
            assert!(s.contains(expected), "{expected:?} missing from:\n{s}");
        }
    }

    #[test]
    fn the_confirmation_explains_the_fields_a_user_cannot_interpret() {
        let s = render(&content());
        assert!(
            s.contains("the transfer sets this"),
            "Analysed needs context"
        );
        assert!(
            s.contains("local file, not cloud-managed"),
            "ServiceID needs context"
        );
        assert!(
            s.contains("rb_local_synced"),
            "the sync flag must be disclosed"
        );
    }

    #[test]
    fn a_new_artist_is_called_out_distinctly_from_an_existing_one() {
        let mut c = content();
        assert!(render(&c).contains("(existing)"));
        c.new_artist = Some(NewLookup {
            table: "djmdArtist",
            id: "666000868".into(),
            uuid: "u".into(),
            name: "OJC".into(),
        });
        let s = render(&c);
        assert!(s.contains("new djmdArtist row"), "got:\n{s}");
        assert!(s.contains("\"OJC\""), "got:\n{s}");
    }

    #[test]
    fn album_and_genre_get_their_own_lookup_rows() {
        // Putting an album name in a text column like Subtitle would show up
        // wrong in rekordbox; it belongs in djmdAlbum behind AlbumID.
        let mut c = content();
        c.new_album = Some(NewLookup {
            table: "djmdAlbum",
            id: "1189904700".into(),
            uuid: "u".into(),
            name: "cursed003".into(),
        });
        let s = render(&c);
        assert!(s.contains("new djmdAlbum row"), "got:\n{s}");
        assert!(s.contains("cursed003"), "got:\n{s}");
        // Whitespace-insensitive so column padding is not part of the contract.
        assert!(
            s.lines()
                .any(|l| l.split_whitespace().eq(["GenreID", "NULL"])),
            "absent genre stays NULL:\n{s}"
        );
    }

    #[test]
    fn tag_derived_fields_are_shown() {
        let s = render(&content());
        assert!(s.contains("ReleaseYear"), "got:\n{s}");
        assert!(s.contains("8 / NULL"), "track/disc:\n{s}");
        assert!(s.contains("prodojc.bandcamp.com"), "comment:\n{s}");
    }

    #[test]
    fn a_missing_artist_renders_as_null_not_as_an_empty_row() {
        let mut c = content();
        c.artist_id = None;
        c.new_artist = None;
        assert!(
            render(&c)
                .lines()
                .any(|l| l.split_whitespace().eq(["ArtistID", "NULL"]))
        );
    }

    #[test]
    fn the_anlz_path_is_derived_from_the_new_uuid() {
        // Matches the real row observed: UUID 14cc296b-0338-... ->
        // /PIONEER/USBANLZ/14c/c296b-0338-.../ANLZ0000.DAT
        let p = anlz_path_for(&content());
        assert!(p.starts_with("/PIONEER/USBANLZ/14c/c296b-0338-"), "got {p}");
        assert!(p.ends_with("ANLZ0000.DAT"), "got {p}");
    }

    #[test]
    fn bit_rate_is_stored_in_kbps() {
        // ffprobe reports bits per second; rekordbox stores kbps.
        let c = content();
        assert_eq!(c.bit_rate, Some(1064));
    }

    #[test]
    fn an_undo_note_round_trips_and_records_whether_it_made_an_artist() {
        let note = UndoNote {
            content_id: "1".into(),
            content_uuid: "u".into(),
            folder_path: "/x.flac".into(),
            artist_id: Some("2".into()),
            created_artist: true,
            inserted_at: "2026-08-23 00:00:00.000 +00:00".into(),
            backup: Some("/b.bak".into()),
        };
        let back: UndoNote = serde_json::from_slice(&serde_json::to_vec(&note).unwrap()).unwrap();
        assert_eq!(back.content_id, "1");
        assert!(
            back.created_artist,
            "undo must not delete a pre-existing artist"
        );
    }

    #[test]
    fn the_undo_note_lands_beside_the_backup() {
        let dir = std::env::temp_dir().join(format!("rr-undo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let backup = dir.join("master.db.20260823T000000Z.bak");
        std::fs::write(&backup, b"x").unwrap();

        let note = UndoNote {
            content_id: "42".into(),
            content_uuid: "u".into(),
            folder_path: "/x.flac".into(),
            artist_id: None,
            created_artist: false,
            inserted_at: "now".into(),
            backup: Some(backup.to_string_lossy().into_owned()),
        };
        let written = note.write_beside(&backup).unwrap();
        assert!(written.exists());
        assert!(
            written.to_string_lossy().ends_with(".inserted.json"),
            "got {}",
            written.display()
        );
        let back: UndoNote = serde_json::from_slice(&std::fs::read(&written).unwrap()).unwrap();
        assert_eq!(back.content_id, "42");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn probed_info_maps_onto_the_row_fields() {
        let i = info();
        assert_eq!(i.length_secs(), 311);
        assert_eq!(
            i.rekordbox_file_type(Path::new("/x/a.flac")),
            Some(5),
            "flac is FileType 5"
        );
    }

    #[test]
    fn scan_artwork_includes_windows_drive_paths() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE djmdArtist (ID TEXT PRIMARY KEY, Name TEXT);
             CREATE TABLE djmdContent (
                 ID TEXT PRIMARY KEY,
                 UUID TEXT,
                 FolderPath TEXT,
                 Title TEXT,
                 ArtistID TEXT,
                 Length INTEGER,
                 FileSize INTEGER,
                 ServiceID INTEGER,
                 ImagePath TEXT,
                 rb_local_deleted INTEGER
             );
             INSERT INTO djmdContent VALUES (
                 '1', 'u-1', 'C:/Users/Jack/Music/Nonexistent.flac',
                 'Track', NULL, 200, 1000, 0, NULL, 0
             );
             INSERT INTO djmdContent VALUES (
                 '2', 'u-2', 'soundcloud:tracks:99',
                 'Stream', NULL, 200, 0, 0, NULL, 0
             );",
        )
        .unwrap();
        let db = MasterDb {
            conn,
            app_dir: PathBuf::from("."),
        };
        let scan = scan_artwork(&db).unwrap();
        // The Windows row matches the SQL filter and is counted as absent
        // (since C:/Users/Jack/Music/Nonexistent.flac does not exist), while
        // the SoundCloud stream row is excluded by the SQL filter.
        assert_eq!(scan.absent, 1);
    }

    #[test]
    fn different_wav_files_with_same_size_and_length_do_not_collide() {
        let dir = std::env::temp_dir().join(format!("rr-wav-dedup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("Track A.wav");
        let b = dir.join("Track B.wav");
        let c = dir.join("Track A Copy.wav");
        // Same exact file size (4096 bytes) and duration, different PCM bytes.
        std::fs::write(&a, vec![0x11u8; 4096]).unwrap();
        std::fs::write(&b, vec![0x22u8; 4096]).unwrap();
        std::fs::write(&c, vec![0x11u8; 4096]).unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE djmdContent (
                 ID TEXT PRIMARY KEY,
                 Title TEXT,
                 FolderPath TEXT,
                 OrgFolderPath TEXT,
                 FileNameL TEXT,
                 Length INTEGER,
                 FileSize INTEGER,
                 FileType INTEGER,
                 ServiceID INTEGER,
                 rb_local_deleted INTEGER
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO djmdContent VALUES ('42', 'Track A', ?1, ?1, 'Track A.wav', 126, 4096, 11, 0, 0)",
            params![crate::paths::rekordbox_folder_path(&a)],
        )
        .unwrap();
        let db = MasterDb {
            conn,
            app_dir: dir.clone(),
        };
        let wav_info = crate::audio::AudioInfo {
            duration_secs: 126.0,
            sample_rate: Some(44100),
            bit_depth: Some(24),
            channels: Some(2),
            bit_rate: Some(2_116_800),
            codec: Some("pcm_s24le".into()),
            file_size: 4096,
            tags: Default::default(),
        };

        // Different bytes -> NOT a duplicate!
        assert_eq!(
            existing_row_for_verified_content(&db, &b, &wav_info).unwrap(),
            None
        );
        // Same bytes under another name -> confirmed duplicate with track title!
        assert_eq!(
            existing_row_for_verified_content(&db, &c, &wav_info).unwrap(),
            Some(("42".into(), "Track A".into()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_non_cloud_local_row_does_not_block_import_while_cloud_row_still_dedups() {
        let dir = std::env::temp_dir().join(format!("rr-missing-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let incoming = dir.join("02 - STAY IN UR LANE.flac");
        std::fs::write(&incoming, vec![0x33u8; 4096]).unwrap();

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE djmdContent (
                 ID TEXT PRIMARY KEY,
                 Title TEXT,
                 FolderPath TEXT,
                 OrgFolderPath TEXT,
                 FileNameL TEXT,
                 Length INTEGER,
                 FileSize INTEGER,
                 FileType INTEGER,
                 ServiceID INTEGER,
                 rb_local_deleted INTEGER
             );",
        )
        .unwrap();
        // A local, non-cloud-synced track from another machine whose file does
        // not exist on this host.
        conn.execute(
            "INSERT INTO djmdContent VALUES (
                 '146588920', 'STAY IN UR LANE',
                 '/nonexistent/other-machine/02 - STAY IN UR LANE.flac',
                 '/nonexistent/other-machine/02 - STAY IN UR LANE.flac',
                 '02 - STAY IN UR LANE.flac', 180, 4096, 5, 0, 0
             )",
            [],
        )
        .unwrap();
        let db = MasterDb {
            conn,
            app_dir: dir.clone(),
        };
        let flac_info = crate::audio::AudioInfo {
            duration_secs: 180.0,
            sample_rate: Some(44100),
            bit_depth: Some(16),
            channels: Some(2),
            bit_rate: Some(900_000),
            codec: Some("flac".into()),
            file_size: 4096,
            tags: Default::default(),
        };

        // Missing non-cloud local row must NOT block importing this local copy.
        assert_eq!(
            existing_row_for_verified_content(&db, &incoming, &flac_info).unwrap(),
            None
        );

        // Once the existing row is cloud-synced, it MUST still deduplicate even
        // when not downloaded locally.
        db.conn
            .execute(
                "UPDATE djmdContent SET FolderPath = '/contents_abc/02 - STAY IN UR LANE.flac', ServiceID = 2 WHERE ID = '146588920'",
                [],
            )
            .unwrap();
        assert_eq!(
            existing_row_for_verified_content(&db, &incoming, &flac_info).unwrap(),
            Some(("146588920".into(), "STAY IN UR LANE".into()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
