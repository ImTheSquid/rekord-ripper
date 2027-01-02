use crate::{
    filing,
    inbox::Inbox,
    library::{Library, LinkedFiles, TARGET, View},
};
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Local {
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default)]
    pub album_artist: String,
    pub seconds: i64,
    pub track: Option<String>,
    pub filed: bool,
    pub moved: bool,
    pub date: i64,
    pub number: i64,
}
impl Local {
    pub fn probe(path: &Path) -> Result<Self> {
        // Some releases carry huge comment/lyrics tags. Read only the fields
        // used for matching, draining the output while ffprobe runs.
        let out = rekord_ripper::media_command("ffprobe")
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-select_streams",
                "a:0",
                "-show_entries",
                "stream=codec_name:format=duration:format_tags=title,artist,album,album_artist,albumartist,disc,track",
                "-of",
                "json",
            ])
            .arg(path)
            .output()?;
        let data: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        anyhow::ensure!(
            out.status.success() && data["streams"][0]["codec_name"].is_string(),
            "Invalid audio"
        );
        let info = &data["format"];
        let tag = |key: &str| {
            info["tags"]
                .as_object()
                .and_then(|tags| tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
                .and_then(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        let n = |key| tag(key).split('/').next()?.parse::<i64>().ok();
        Ok(Self {
            path: path.to_owned(),
            seconds: info["duration"]
                .as_str()
                .unwrap_or("0")
                .parse::<f64>()?
                .ceil() as i64,
            title: tag("title").into(),
            artist: tag("artist").into(),
            album: tag("album").into(),
            album_artist: if tag("album_artist").is_empty() {
                tag("albumartist")
            } else {
                tag("album_artist")
            }
            .into(),
            number: n("disc").unwrap_or(1) * 10000 + n("track").unwrap_or(0),
            ..Default::default()
        })
    }
    pub fn stem(&self) -> String {
        self.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            self.stem()
        } else if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.artist, self.title)
        }
    }
}
#[derive(Debug, Clone)]
pub struct Entry {
    pub file: Local,
    pub stamp: String,
    pub decision: String,
    pub error: Option<String>,
}
impl Entry {
    pub fn automatic(&self) -> bool {
        !self.file.moved
            && !self.file.filed
            && self.error.is_none()
            && matches!(self.decision.as_str(), "auto" | "approved")
    }
}
pub fn inventory(db: &Inbox) -> Result<Vec<Entry>> {
    // Legacy holds return to review without granting import approval.
    let mut stmt = db.0.prepare(
        "SELECT info,stamp,CASE decision WHEN 'held' THEN 'review' ELSE decision END,error
         FROM inventory WHERE active=1",
    )?;
    let mut rows = stmt.query([])?;
    let mut files = vec![];
    while let Some(r) = rows.next()? {
        files.push(Entry {
            file: serde_json::from_str(&r.get::<_, String>(0)?)?,
            stamp: r.get(1)?,
            decision: r.get(2)?,
            error: r.get(3)?,
        });
    }
    files.sort_by_key(|f| (std::cmp::Reverse(f.file.date), f.file.path.clone()));
    Ok(files)
}

pub fn setting(db: &Inbox, key: &str) -> Result<Option<String>> {
    Ok(db
        .0
        .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn decide(db: &Inbox, file: &Entry, decision: &str) -> Result<()> {
    let n = db.0.execute(
        "UPDATE inventory SET decision=?1,error=NULL WHERE active=1 AND path=?2 AND stamp=?3",
        params![decision, file.file.path.to_str(), file.stamp],
    )?;
    anyhow::ensure!(n == 1, "File changed. Rescan before choosing");
    Ok(())
}

/// Register an audio file in `inventory` with the entry's decision (`"auto"`
/// for newly imported files awaiting automatic Filing, or `"filed"` for tracks
/// already in Rekordbox).
pub fn upsert_entry(db: &Inbox, entry: &Entry) -> Result<()> {
    let path = entry.file.path.to_str().context("Invalid audio path")?;
    let info = serde_json::to_string(&entry.file)?;
    db.0.execute(
        "INSERT INTO inventory(path,stamp,info,decision,active) VALUES(?1,?2,?3,?4,1)
         ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,info=excluded.info,decision=excluded.decision,active=1,error=NULL",
        params![path, entry.stamp, info, entry.decision],
    )?;
    Ok(())
}

/// Register an existing Rekordbox library track in `inventory` as `filed` so a
/// manual "Match Local Track" binding can reference it even when its file lives
/// outside the watched Discovery folders.
pub fn upsert_library_entry(db: &Inbox, entry: &Entry) -> Result<()> {
    let mut filed = entry.clone();
    filed.decision = "filed".into();
    upsert_entry(db, &filed)
}

fn normalize_folder(p: PathBuf) -> PathBuf {
    crate::platform::strip_verbatim(p)
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let a = crate::platform::strip_verbatim(a.to_path_buf());
    let b = crate::platform::strip_verbatim(b.to_path_buf());
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(
                b.to_string_lossy()
                    .replace('/', "\\")
                    .trim_end_matches('\\'),
            )
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

// Older databases used the default paths. Only a newly selected root
// needs an initial review pass. Leave the other folder's automation alone.
fn previous_folders(db: &Inbox, home: &Path) -> Result<[PathBuf; 3]> {
    if let Some(data) = setting(db, "watch_folders")? {
        let [a, b, c]: [PathBuf; 3] = serde_json::from_str(&data)?;
        return Ok([
            normalize_folder(a),
            normalize_folder(b),
            normalize_folder(c),
        ]);
    }
    Ok(crate::config::Settings::default().folders(home))
}

fn newly_watched(path: &Path, previous: &[PathBuf; 3], current: &[PathBuf; 3]) -> bool {
    (0..2).any(|i| {
        !same_folder(&current[i], &previous[i]) && crate::platform::path_within(path, &current[i])
    })
}

fn record_folders(db: &Inbox, previous: &[PathBuf; 3], current: &[PathBuf; 3]) -> Result<()> {
    let downloads_changed = !same_folder(&previous[2], &current[2]);
    let any_changed = (0..3).any(|i| !same_folder(&previous[i], &current[i]));
    db.0.execute(
        "INSERT INTO settings VALUES('baseline',unixepoch())
         ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE ?1",
        [downloads_changed],
    )?;
    if any_changed || setting(db, "watch_folders")?.is_none() {
        db.0.execute(
            "INSERT OR REPLACE INTO settings VALUES('watch_folders',?1)",
            [serde_json::to_string(current)?],
        )?;
    }
    Ok(())
}

// Keep the initial import backlog separate even when files are retagged.
// All album siblings enter the same inventory, even without a discovery.
pub fn scan(db: &mut Inbox, home: &Path) -> Result<LinkedFiles> {
    let lib = Library::scan(home, TARGET)?;
    let prefix = crate::config::get()
        .playlist_prefix
        .as_deref()
        .map(str::to_lowercase);
    let first = setting(db, "baseline")?.is_none();
    let previous_folders = previous_folders(db, home)?;
    let folders = crate::config::get().folders(home);
    let mut known: HashMap<_, _> = inventory(db)?
        .into_iter()
        .map(|v| (v.file.path.clone(), v))
        .collect();
    let mut changes = vec![];
    for f in lib.files {
        let sig =
            filing::stamp(&f.path).with_context(|| format!("checking {}", f.path.display()))?;
        let previous = known.remove(&f.path);
        let same = previous
            .as_ref()
            .filter(|v| crate::platform::file_stamp_matches(&v.stamp, &sig));
        let moved = f.status == View::Moved;
        // A collection match is sufficient without a playlist. Otherwise an
        // earlier playlist in the same series still counts as filed.
        let filed = f.status == View::Filed
            || (!moved
                && prefix.as_ref().is_some_and(|prefix| {
                    f.playlists
                        .iter()
                        .any(|n| filing::number_in(n, prefix).is_some())
                }));
        let mut item = if let Some(t) = f.track {
            Local {
                path: f.path,
                title: t.title,
                artist: t.artist,
                album: t.album,
                album_artist: same
                    .map(|v| v.file.album_artist.clone())
                    .unwrap_or_default(),
                seconds: t.duration,
                track: Some(t.id),
                ..Default::default()
            }
        } else if let Some(old) = same.filter(|v| v.file.track.is_none()) {
            old.file.clone()
        } else {
            Local::probe(&f.path).unwrap_or_else(|_| Local {
                path: f.path,
                ..Default::default()
            })
        };
        item.filed = filed;
        item.moved = moved;
        item.date = f.date.timestamp();
        if same.is_some_and(|v| v.stamp == sig && v.file == item) {
            continue;
        }
        let decision = if filed {
            // Keep new local-only imports in Filed alongside their source
            // track, without flooding the tab with the original collection.
            if previous.as_ref().is_some_and(|v| v.decision != "filed") {
                "complete"
            } else {
                "filed"
            }
        } else if moved {
            "moved"
        } else if first || newly_watched(&item.path, &previous_folders, &folders) {
            "review"
        } else if let Some(old) = &previous {
            if old.file.filed
                || old.file.moved
                || old.decision == "review"
                || (same.is_none() && old.decision == "approved")
            {
                "review"
            } else {
                &old.decision
            }
        } else {
            "auto"
        };
        changes.push((
            item.path.to_str().context("non-UTF8 path")?.to_owned(),
            sig,
            serde_json::to_string(&item)?,
            decision.to_owned(),
        ));
    }
    let tx = db.writer()?;
    // Seed once from the old inventory before a first refresh can replace it.
    if setting(db, "match_memory_v1")?.is_none() {
        crate::queue::remember(db)?;
        tx.execute("INSERT INTO settings VALUES('match_memory_v1','1')", [])?;
    }
    let pinned_manual: HashSet<String> =
        db.0.prepare(
            "SELECT manual_path FROM details WHERE manual_path IS NOT NULL AND manual_path <> ''",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    for (path, entry) in &known {
        if entry.file.filed
            && entry.decision == "filed"
            && path.to_str().is_some_and(|p| pinned_manual.contains(p))
            && let Ok(sig) = filing::stamp(path)
        {
            if sig != entry.stamp
                && let Some(p) = path.to_str()
            {
                changes.push((
                    p.to_owned(),
                    sig,
                    serde_json::to_string(&entry.file)?,
                    "filed".to_owned(),
                ));
            }
            continue;
        }
        tx.execute(
            "UPDATE inventory SET active=0 WHERE path=?1",
            [path.to_str()],
        )?;
    }
    for (path, sig, info, decision) in &changes {
        tx.execute("INSERT INTO inventory(path,stamp,info,decision) VALUES(?1,?2,?3,?4)
            ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,info=excluded.info,active=1,
            decision=CASE WHEN excluded.decision IN ('filed','complete','moved','review') THEN excluded.decision
                     WHEN inventory.decision IN ('review','held') THEN 'review'
                     WHEN inventory.active=0 THEN 'review' ELSE excluded.decision END,
            error=CASE WHEN stamp=excluded.stamp AND excluded.decision NOT IN ('filed','complete') THEN error END",
            params![path,sig,info,decision])?;
    }
    record_folders(db, &previous_folders, &folders)?;
    crate::queue::remember(db)?;
    tx.commit()?;
    Ok(lib.linked)
}

#[derive(Default)]
pub struct Watch {
    pub linked: LinkedFiles,
    stable: HashSet<(PathBuf, String)>,
}

impl Watch {
    // Require the same bytes on consecutive scans. Wait for album peers to
    // settle and submit new tracks in disc/track order, independently of likes.
    pub fn run(&mut self, db: &mut Inbox, home: &Path, live: bool) -> Result<String> {
        self.linked = scan(db, home)?;
        let files = inventory(db)?;
        let mut excluded = HashSet::new();
        let mut fallbacks = HashMap::new();
        if files.iter().any(Entry::automatic) {
            for row in crate::queue::snapshot(db)? {
                let Some(local) = row.local else { continue };
                if row.group == crate::queue::Group::Excluded {
                    excluded.insert(local.file.path);
                } else if let Some(req) = row.request {
                    fallbacks.insert(local.file.path, req.fallback_metadata());
                }
            }
        }
        let pending: Vec<_> = files
            .iter()
            .filter(|v| v.automatic() && !excluded.contains(&v.file.path))
            .collect();
        let keys: HashSet<_> = pending
            .iter()
            .map(|v| (v.file.path.clone(), v.stamp.clone()))
            .collect();
        let settling: HashSet<_> = keys
            .difference(&self.stable)
            .filter_map(|(p, _)| p.parent().map(Path::to_owned))
            .collect();
        self.stable = keys;
        if !live || pending.is_empty() {
            return Ok(format!("{} files · {} queued", files.len(), pending.len()));
        }
        let mut ready: Vec<_> = pending
            .iter()
            .filter(|v| v.file.path.parent().is_some_and(|p| !settling.contains(p)))
            .collect();
        if ready.is_empty() {
            return Ok(format!("Waiting for {} files to settle", pending.len()));
        }
        ready.sort_by_key(|v| (v.file.path.parent(), v.file.number, &v.file.path));
        let tasks = ready
            .iter()
            .map(|v| filing::Task {
                path: v.file.path.clone(),
                stamp: v.stamp.clone(),
                existing: v.file.track.clone(),
                fallback: fallbacks.remove(&v.file.path).unwrap_or_default(),
            })
            .collect::<Vec<_>>();
        let failures = filing::apply(home, &tasks)?;
        for (path, why) in &failures {
            db.0.execute(
                "UPDATE inventory SET error=?1 WHERE path=?2",
                params![why, path.to_str()],
            )?;
        }
        self.linked = scan(db, home)?;
        let verified = inventory(db)?
            .into_iter()
            .filter(|v| v.file.filed)
            .map(|v| v.file.path)
            .collect::<HashSet<_>>();
        let done = tasks
            .iter()
            .filter(|task| verified.contains(&task.path))
            .count();
        anyhow::ensure!(
            done + failures.len() == tasks.len(),
            "Some files were not verified. Check Library."
        );
        if done > 0
            && let Err(e) = crate::backups::maintain()
        {
            return Ok(format!(
                "{done} filed · {} need review · backup cleanup paused: {e:#}",
                failures.len()
            ));
        }
        Ok(format!("{done} filed · {} need review", failures.len()))
    }
}

#[test]
#[ignore]
fn copied_library_album() -> Result<()> {
    use crate::{
        discovery::Meta,
        downloads::Downloads,
        inbox::Link,
        queue::{Group, snapshot},
    };
    let home = crate::platform::user_home()?;
    anyhow::ensure!(
        home.starts_with("/private/tmp")
            && home.join(".magpie-test").is_file()
            && rekord_ripper::db::rekordbox_app_dir()?
                .canonicalize()?
                .starts_with(&home),
        "test home required"
    );
    assert!(crate::config::get().playlist_prefix.is_none());
    let read_playlists = || -> Result<_> {
        use rekord_ripper::{db::MasterDb, playlists};
        let rb = MasterDb::open()?;
        rb.conn.execute_batch("PRAGMA query_only=ON; BEGIN;")?;
        let tree = playlists::tree(&rb)?;
        let members = rb.conn.prepare("SELECT PlaylistID,ContentID,TrackNo FROM djmdSongPlaylist WHERE coalesce(rb_local_deleted,0)=0 ORDER BY PlaylistID,TrackNo,ContentID")?
            .query_map([],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((tree, members))
    };
    let before = read_playlists()?;
    let mut db = Inbox::init(rusqlite::Connection::open(home.join("album-test.sqlite"))?)?;
    let mut watcher = Watch::default();
    let mut dl = Downloads::default();
    let mut link = Link::parse("https://music.apple.com/us/album/example/1?i=2")?;
    link.meta = Some(Meta {
        title: "Magpie Test One".into(),
        artist: "Fixture".into(),
        seconds: 4,
        ..Default::default()
    });
    db.save(&[link])?;
    watcher.run(&mut db, &home, false)?;
    assert_eq!(snapshot(&db)?[0].group, Group::Need);
    let folder = home.join("Downloads/Magpie test album");
    std::fs::create_dir(&folder)?;
    for (title, frequency) in [("Magpie Test One", "500"), ("Magpie Test Two", "600")] {
        let result = rekord_ripper::media_command("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={frequency}:duration=4"),
                "-metadata",
                "artist=Fixture",
                "-metadata",
                "album=Fixture album",
                "-metadata",
                &format!("title={title}"),
            ])
            .arg(folder.join(format!("{title}.flac")))
            .status()?;
        assert!(result.success());
    }
    assert_eq!(dl.check(&home, &db, &watcher.linked)?, 0);
    assert_eq!(dl.check(&home, &db, &watcher.linked)?, 2);
    assert_eq!(dl.check(&home, &db, &watcher.linked)?, 0);
    watcher.run(&mut db, &home, true)?;
    assert_eq!(snapshot(&db)?[0].group, Group::Downloaded);
    assert_eq!(inventory(&db)?.iter().filter(|e| e.automatic()).count(), 2);
    for row in snapshot(&db)? {
        row.toggle_excluded(&db)?;
    }
    assert!(watcher.run(&mut db, &home, true)?.contains("0 queued"));
    for row in snapshot(&db)? {
        assert_eq!(row.group, Group::Excluded);
        row.toggle_excluded(&db)?;
    }
    watcher.run(&mut db, &home, true)?;
    let msg = watcher.run(&mut db, &home, true)?;
    let filed = snapshot(&db)?;
    assert_eq!(filed.len(), 2, "{msg}");
    assert!(filed.iter().all(|r| r.group == Group::Filed), "{msg}");
    assert!(filed[1].request.is_none());
    assert_eq!(inventory(&db)?.iter().filter(|e| e.file.filed).count(), 2);
    assert!(!folder.exists());
    assert!(
        home.join("Documents/albums/Magpie test album/Magpie Test One.flac")
            .is_file()
    );
    watcher.run(&mut db, &home, true)?;
    assert_eq!(inventory(&db)?.iter().filter(|e| e.automatic()).count(), 0);
    let scan = Library::scan(&home, TARGET)?;
    assert_eq!(scan.target, "Collection");
    assert_eq!(scan.count(View::Filed), 2);
    assert!(
        scan.files
            .iter()
            .all(|f| f.playlists.is_empty() && f.track.is_some())
    );
    assert!(
        before == read_playlists()?,
        "Playlist tree or membership changed"
    );
    Ok(())
}

#[test]
fn changing_watched_folders_only_resets_the_affected_baseline() -> Result<()> {
    let db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
    let home = Path::new("/sample");
    db.0.execute("INSERT INTO settings VALUES('baseline','42')", [])?;
    let old = previous_folders(&db, home)?;
    let mut new = old.clone();
    new[1] = home.join("Records");
    assert!(newly_watched(&new[1].join("01.wav"), &old, &new));
    assert!(!newly_watched(&new[0].join("02.wav"), &old, &new));
    record_folders(&db, &old, &new)?;
    assert_eq!(setting(&db, "baseline")?.as_deref(), Some("42"));
    let prior = previous_folders(&db, home)?;
    assert!(!newly_watched(&new[1].join("03.wav"), &prior, &new));
    new[2] = home.join("Incoming");
    record_folders(&db, &prior, &new)?;
    assert_ne!(setting(&db, "baseline")?.as_deref(), Some("42"));
    assert_eq!(previous_folders(&db, home)?, new);
    Ok(())
}
