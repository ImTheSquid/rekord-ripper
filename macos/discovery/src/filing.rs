//! The only module allowed to change a Rekordbox library. Use Rekord Ripper's
//! preflight, schema checks, row planning, backups, undo notes and XML updates.
use anyhow::{Context, Result, ensure};
use rekord_ripper::{
    audio,
    db::{self, MasterDb},
    import,
    playlist_edit::{self as edit, Edit},
    playlists::{self, PlaylistNode},
};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const CAP: usize = 1000;
pub fn number_in(name: &str, lower_prefix: &str) -> Option<u32> {
    let lower = name.trim().to_lowercase();
    let base = lower_prefix.trim_end();
    if !base.is_empty() && lower == base {
        return Some(1);
    }
    let digits = lower.strip_prefix(lower_prefix)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n > 0)
}

fn series_for(db: &MasterDb, prefix: &str) -> Result<BTreeMap<u32, PlaylistNode>> {
    let paths = playlists::names_by_id(db)?;
    let lower = prefix.to_lowercase();
    let base = lower.trim_end();
    let mut lists = BTreeMap::<u32, PlaylistNode>::new();
    let mut exact = None;
    let mut exact_folder = None;
    for n in playlists::tree(db)? {
        let path = paths
            .get(&n.id)
            .context("Missing Rekordbox playlist path")?;
        let normalized = path.trim().to_lowercase();
        if !base.is_empty() && normalized == base {
            if n.folder {
                exact_folder = Some(path.clone());
                continue;
            }
            ensure!(
                !n.smart && !n.name.contains('/'),
                "{path} isn't a regular playlist with an unambiguous path"
            );
            ensure!(
                exact.replace((path.clone(), n)).is_none(),
                "Ambiguous {path}"
            );
            continue;
        }
        if let Some(i) = number_in(path, &lower) {
            ensure!(
                !n.folder && !n.smart && !n.name.contains('/'),
                "{path} isn't a regular playlist with an unambiguous path"
            );
            if let Some(first) = lists.values().next() {
                ensure!(first.parent == n.parent, "Multiple folders match {prefix}N");
            }
            ensure!(lists.insert(i, n).is_none(), "Ambiguous {prefix}{i}");
        }
    }
    if let Some((path, n)) = exact {
        if let Some(first) = lists.values().next() {
            ensure!(first.parent == n.parent, "Multiple folders match {prefix}N");
        }
        ensure!(
            lists.insert(1, n).is_none(),
            "Ambiguous {path} and {prefix}1"
        );
    }
    if lists.is_empty() {
        if let Some(folder) = exact_folder {
            anyhow::bail!("{folder} is a folder; choose a regular playlist in Discovery Settings");
        }
        let display = prefix.trim_end();
        anyhow::bail!(
            "No {display} or {prefix}N playlist found. Check the name and folder in Discovery Settings"
        );
    }
    Ok(lists)
}

fn next_playlist(path_prefix: &str, list: &PlaylistNode, next: u32) -> Edit {
    let leaf = path_prefix.rsplit('/').next().unwrap_or(path_prefix);
    Edit::Create {
        name: format!("{leaf}{next}"),
        parent: list.parent.clone(),
    }
}

pub fn latest(db: &MasterDb, prefix: &str) -> Result<(u32, PlaylistNode)> {
    series_for(db, prefix)?
        .pop_last()
        .context("No numbered playlist")
}

pub(crate) fn guard() -> Result<()> {
    db::safety_preflight(Default::default())?;
    let result = Command::new("/usr/bin/pgrep")
        .args(["-ix", "rekordbox"])
        .output()?;
    ensure!(
        result.status.code() == Some(1) && result.stderr.is_empty(),
        "Close Rekordbox before importing. Could not confirm it is closed."
    );
    Ok(())
}

fn write_edit(db: &MasterDb, change: Edit) -> Result<()> {
    let _gate = crate::library_gate();
    guard()?;
    let backup = db.backup()?;
    guard()?;
    let plan = edit::apply(db, &change)?;
    crate::library_changed();
    ensure!(!plan.is_noop(), "Playlist did not change");
    edit::write_note(&backup, &plan)?;
    if let Some(e) = plan.xml_failed {
        anyhow::bail!("Playlist saved but XML update failed: {e}")
    }
    Ok(())
}

fn append(db: &MasterDb, prefix: &str, ids: Vec<String>, cap: usize) -> Result<()> {
    append_with(db, prefix, ids, cap, write_edit)
}

fn append_with(
    db: &MasterDb,
    prefix: &str,
    ids: Vec<String>,
    cap: usize,
    write: impl Fn(&MasterDb, Edit) -> Result<()>,
) -> Result<()> {
    let mut seen = HashSet::new();
    for node in series_for(db, prefix)?.values() {
        seen.extend(playlists::members(db, &node.id)?);
    }
    let pending: Vec<_> = ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let mut left = pending.as_slice();
    while !left.is_empty() {
        let (n, list) = latest(db, prefix)?;
        let count:usize=db.conn.query_row("SELECT count(*) FROM djmdSongPlaylist WHERE PlaylistID=?1 AND coalesce(rb_local_deleted,0)=0",[&list.id],|r|r.get::<_,u32>(0))? as usize;
        if count >= cap {
            let next = n.checked_add(1).context("playlist number overflow")?;
            write(db, next_playlist(prefix, &list, next))?;
            ensure!(
                latest(db, prefix)?.0 == next,
                "Could not verify new playlist"
            );
            continue;
        }
        let (batch, rest) = left.split_at((cap - count).min(left.len()));
        write(
            db,
            Edit::Insert {
                playlist: list.id.clone(),
                tracks: batch.to_vec(),
                before: None,
            },
        )?;
        let members = playlists::members(db, &list.id)?;
        ensure!(
            batch.iter().all(|id| members.contains(id)),
            "Playlist verification failed"
        );
        left = rest;
    }
    Ok(())
}

pub fn stamp(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path)?;
    ensure!(m.is_file(), "Not a regular file");
    Ok(format!(
        "{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Fallback {
    pub title: Option<String>,
    pub artist: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub path: PathBuf,
    pub stamp: String,
    pub existing: Option<String>,
    pub fallback: Fallback,
}

/// Resolve `(title, artist)` overrides for `import::plan_insert`.
///
/// Embedded file tags always win. Discovery request metadata fills any missing
/// field, and if a file has neither embedded tags nor a matched request we
/// parse `"Artist - Title"` (or `"Uploader - Artist - Title"`) from its stem.
pub(crate) fn resolve_tags(
    path: &Path,
    tags: &audio::Tags,
    fallback: &Fallback,
) -> (Option<String>, Option<String>) {
    let has_title = tags.title.is_some();
    let has_artist = tags.artist.is_some() || tags.album_artist.is_some();
    if has_title && has_artist {
        return (None, None);
    }

    let mut title = (!has_title).then(|| fallback.title.clone()).flatten();
    let mut artist = (!has_artist).then(|| fallback.artist.clone()).flatten();

    if !has_title && title.is_none() {
        let (parsed_title, parsed_artist) = audio::parse_filename_metadata(path);
        if !has_artist && artist.is_none() {
            title = parsed_title;
            artist = parsed_artist;
        } else if let (Some(pt), Some(pa)) = (parsed_title, parsed_artist)
            && artist
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&pa))
        {
            title = Some(pt);
        }
    }

    (title, artist)
}

/// Parse the final decoded duration in seconds from `ffmpeg -progress pipe:1`.
/// Note: FFmpeg's `out_time_us` and `out_time_ms` are both reported in microseconds.
fn parse_ffmpeg_out_time_secs(stdout: &[u8]) -> Option<f64> {
    let text = String::from_utf8_lossy(stdout);
    let mut last_us: Option<i64> = None;
    for line in text.lines() {
        let val = line
            .strip_prefix("out_time_us=")
            .or_else(|| line.strip_prefix("out_time_ms="));
        if let Some(raw) = val
            && let Ok(us) = raw.trim().parse::<i64>()
            && us >= 0
        {
            last_us = Some(us);
        }
    }
    last_us.map(|us| us as f64 / 1_000_000.0)
}

fn first_ffmpeg_error_line(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line.to_owned();
    if s.len() > 140 {
        s.truncate(140);
        s.push('…');
    }
    Some(s)
}

/// Verify an audio file decodes cleanly and is not truncated.
///
/// Strict `-xerror` catches corrupted streams immediately. Some valid MP3/WAV
/// files carry a single harmless padding/metadata frame warning (e.g.
/// `[mp3float] Header missing`) that trips `-xerror` even though the entire
/// audio stream decodes cleanly; for those, fall back to a tolerant full decode
/// and accept it only when the decoded duration matches the probed duration
/// within 2 seconds.
fn verify_decodable(path: &Path, expected_duration_secs: f64) -> Result<()> {
    let strict = rekord_ripper::media_command("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:a:0", "-f", "null", "-"])
        .output()?;
    if strict.status.success() {
        return Ok(());
    }

    let tolerant = rekord_ripper::media_command("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:a:0", "-progress", "pipe:1", "-f", "null", "-"])
        .output()?;
    if tolerant.status.success()
        && let Some(decoded_secs) = parse_ffmpeg_out_time_secs(&tolerant.stdout)
    {
        if decoded_secs >= 1.0 && (expected_duration_secs - decoded_secs).abs() <= 2.0 {
            return Ok(());
        }
        if decoded_secs > 0.0 && decoded_secs + 2.0 < expected_duration_secs {
            anyhow::bail!(
                "Audio appears truncated (decoded {:.0}s of {:.0}s). Check the download and retry.",
                decoded_secs,
                expected_duration_secs
            );
        }
    }

    let detail = first_ffmpeg_error_line(&tolerant.stderr)
        .or_else(|| first_ffmpeg_error_line(&strict.stderr));
    if let Some(detail) = detail {
        anyhow::bail!("Audio did not decode ({detail}). Check the download and retry.");
    }
    anyhow::bail!("Audio did not decode. Check the download and retry.");
}

pub fn apply(home: &Path, files: &[Task]) -> Result<Vec<(PathBuf, String)>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    guard()?;
    let mut db = MasterDb::open()?;
    let settings = crate::config::get();
    let playlist = settings.playlist_prefix.as_deref();
    if let Some(prefix) = playlist {
        latest(&db, prefix)?;
        edit::check_schema(&db)?;
    }
    let mut failures = vec![];
    let mut ids = vec![];
    let mut backup = None;
    // Re-plan each entry against previous inserts, including partially completed
    // batches. Never trust IDs parsed from a CLI transcript.
    for Task {
        path,
        stamp: expected,
        existing,
        fallback,
    } in files
    {
        let result = (|| -> Result<String> {
            let canonical = fs::canonicalize(path)?;
            ensure!(
                crate::config::get()
                    .roots(home)
                    .iter()
                    .any(|root| canonical.starts_with(root)),
                "Outside music folders"
            );
            ensure!(stamp(path)? == *expected, "File changed before import");
            let id = match existing {
                Some(id) => Some(id.clone()),
                None => import::existing_row_for_path(&db, &canonical)?,
            };
            if let Some(id) = id {
                ensure!(
                    crate::library::references(&db.conn, &id, &canonical)?,
                    "Rekordbox path changed · check relocation"
                );
                return Ok(id);
            }
            let info = audio::probe(path)?;
            ensure!(
                info.duration_secs > 0.0 && info.codec.is_some(),
                "Incomplete audio"
            );
            // A paused download can have a readable header and a stable
            // length. Check for decoding errors and truncation before inserting.
            verify_decodable(path, info.duration_secs)?;
            let _gate = crate::library_gate();
            if let Some(id) = import::existing_row_for_path(&db, &canonical)? {
                return Ok(id);
            }
            let (title, artist) = resolve_tags(path, &info.tags, fallback);
            let row =
                import::plan_insert(&db, path, &info, title.as_deref(), artist.as_deref())?;
            import::check_schema(&db, &row)?;
            if backup.is_none() {
                guard()?;
                backup = Some(db.backup()?);
            }
            let b = backup.as_ref().unwrap();
            ensure!(stamp(path)? == *expected, "File changed during import");
            guard()?;
            let mut note = import::insert(&mut db, &row)?;
            crate::library_changed();
            note.backup = Some(b.to_string_lossy().to_string());
            note.write_beside(b)?;
            Ok(row.id)
        })();
        match result {
            Ok(id) => ids.push(id),
            Err(e) => failures.push((path.clone(), format!("{e:#}"))),
        }
    }
    if let Some(prefix) = playlist {
        append(&db, prefix, ids, CAP)?;
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_ffmpeg_out_time_reads_microseconds() {
        let out = b"out_time_us=1000000\nout_time_us=185417143\nprogress=end\n";
        let secs = parse_ffmpeg_out_time_secs(out).unwrap();
        assert!((secs - 185.417143).abs() < 1e-5);
    }

    #[test]
    fn resolve_tags_prefers_file_tags_then_request_then_filename() {
        let path = Path::new("/music/dudda - playboi carti - overly (dudda bootleg).wav");
        let fallback = Fallback {
            title: Some("overly (dudda bootleg)".into()),
            artist: Some("playboi carti".into()),
        };

        // Embedded tags always win.
        let tagged = audio::Tags {
            title: Some("Embedded Title".into()),
            artist: Some("Embedded Artist".into()),
            ..Default::default()
        };
        assert_eq!(resolve_tags(path, &tagged, &fallback), (None, None));

        // Missing tags fall back to the matched Discovery request.
        assert_eq!(
            resolve_tags(path, &audio::Tags::default(), &fallback),
            (
                Some("overly (dudda bootleg)".into()),
                Some("playboi carti".into())
            )
        );

        // Partial tags only fill what is missing.
        let title_only = audio::Tags {
            title: Some("Original Title".into()),
            ..Default::default()
        };
        assert_eq!(
            resolve_tags(path, &title_only, &fallback),
            (None, Some("playboi carti".into()))
        );

        // Unmatched untagged file parses cleanly from its filename stem.
        assert_eq!(
            resolve_tags(path, &audio::Tags::default(), &Fallback::default()),
            (
                Some("overly (dudda bootleg)".into()),
                Some("playboi carti".into())
            )
        );

        // Album fallback supplies artist without clobbering track title; strips
        // redundant leading artist from the filename stem when it matches.
        let album_fallback = Fallback {
            title: None,
            artist: Some("Burial".into()),
        };
        assert_eq!(
            resolve_tags(
                Path::new("/music/01 - Burial - Archangel.wav"),
                &audio::Tags::default(),
                &album_fallback
            ),
            (Some("Archangel".into()), Some("Burial".into()))
        );
        assert_eq!(
            resolve_tags(
                Path::new("/music/01 - Archangel.wav"),
                &audio::Tags::default(),
                &album_fallback
            ),
            (None, Some("Burial".into()))
        );
    }

    #[test]
    fn request_fallback_handles_soundcloud_structured_and_album_sources() {
        use crate::{discovery::Meta, inbox::Item, queue::Request};

        let make_req = |url: &str, meta: Option<Meta>, custom: Option<&str>| Request {
            item: Item {
                id: 1,
                url: url.into(),
                title: "raw".into(),
                liked: false,
                shared: false,
                playlist: false,
            },
            meta,
            offer: None,
            checked: 0,
            custom: custom.map(str::to_owned),
            manual: None,
        };

        // SoundCloud edit with "Artist - Title" in title and uploader in artist.
        let sc = make_req(
            "https://soundcloud.com/dudda/overly",
            Some(Meta {
                title: "playboi carti - overly (dudda bootleg) [FREE DL]".into(),
                artist: "dudda".into(),
                uploader: "dudda".into(),
                ..Default::default()
            }),
            None,
        );
        assert_eq!(
            sc.fallback_metadata(),
            Fallback {
                title: Some("overly (dudda bootleg)".into()),
                artist: Some("playboi carti".into()),
            }
        );

        // Structured source (Apple Music) keeps hyphenated title intact.
        let apple = make_req(
            "https://music.apple.com/us/album/example/1?i=2",
            Some(Meta {
                title: "One - Two".into(),
                artist: "Real Artist".into(),
                ..Default::default()
            }),
            None,
        );
        assert_eq!(
            apple.fallback_metadata(),
            Fallback {
                title: Some("One - Two".into()),
                artist: Some("Real Artist".into()),
            }
        );

        // Album request only provides artist, never the album name as track title.
        let album = make_req(
            "https://burial.bandcamp.com/album/untrue",
            Some(Meta {
                title: "Untrue".into(),
                artist: "Burial".into(),
                count: 13,
                ..Default::default()
            }),
            None,
        );
        assert_eq!(
            album.fallback_metadata(),
            Fallback {
                title: None,
                artist: Some("Burial".into()),
            }
        );
    }

    #[test]
    fn precise_names() {
        let prefix = "all ";
        assert_eq!(number_in("all", prefix), Some(1));
        assert_eq!(number_in("ALL", prefix), Some(1));
        assert_eq!(number_in(&format!("{prefix}12"), prefix), Some(12));
        assert_eq!(
            number_in(&format!("{}12", prefix.to_uppercase()), prefix),
            Some(12)
        );
        for s in [
            format!("{prefix}2 extras"),
            format!("folder/{prefix}1"),
            "folder/all".to_owned(),
            "allx".to_owned(),
            format!("{prefix}0"),
        ] {
            assert!(number_in(&s, prefix).is_none());
        }
    }

    #[test]
    fn unnumbered_playlist_starts_series_and_rolls_over_to_two() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory()?,
            app_dir: folder.path().into(),
        };
        db.conn.execute_batch(
            "CREATE TABLE djmdPlaylist (
                ID TEXT, Seq INTEGER, Name TEXT, ImagePath TEXT, Attribute INTEGER,
                ParentID TEXT, SmartList TEXT, UUID TEXT, rb_data_status INTEGER,
                rb_local_data_status INTEGER, rb_local_deleted INTEGER, rb_local_synced INTEGER,
                usn INTEGER, rb_local_usn INTEGER, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE djmdSongPlaylist (
                ID TEXT, PlaylistID TEXT, ContentID TEXT, TrackNo INTEGER, UUID TEXT,
                rb_data_status INTEGER, rb_local_data_status INTEGER, rb_local_deleted INTEGER,
                rb_local_synced INTEGER, usn INTEGER, rb_local_usn INTEGER, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE djmdContent (ID TEXT, Title TEXT, ArtistID TEXT, rb_local_deleted INTEGER);
             CREATE TABLE djmdArtist (ID TEXT, Name TEXT);
             CREATE TABLE agentRegistry (registry_id TEXT, int_1 INTEGER, updated_at TEXT);
             INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, '');
             INSERT INTO djmdArtist VALUES ('artist', 'Artist');
             INSERT INTO djmdContent VALUES ('old','Old','artist',0),
                 ('a','Track one','artist',0), ('b','Track two','artist',0);
             INSERT INTO djmdPlaylist (ID, Seq, Name, Attribute, ParentID, UUID, rb_local_deleted)
                 VALUES ('jack',1,'JACK',1,'root','folder-uuid',0),
                        ('master',1,'MASTER',0,'jack','master-uuid',0);
             INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted)
                 VALUES ('first','master','old',1,0);",
        )?;
        let write = |db: &MasterDb, edit: Edit| edit::apply(db, &edit).map(|_| ());
        let tracks = ["old", "a", "b"].map(String::from).to_vec();
        append_with(&db, "JACK/MASTER ", tracks.clone(), 2, write)?;
        append_with(&db, "JACK/MASTER ", tracks, 2, write)?;
        assert_eq!(playlists::members(&db, "master")?, ["old", "a"]);
        let (number, latest) = latest(&db, "JACK/MASTER ")?;
        assert_eq!(number, 2);
        assert_eq!(latest.name, "MASTER 2");
        assert_eq!(latest.parent.as_deref(), Some("jack"));
        assert_eq!(playlists::members(&db, &latest.id)?, ["b"]);
        Ok(())
    }

    #[test]
    fn exact_folder_name_errors_when_no_numbered_series_and_is_ignored_when_series_exists() -> Result<()> {
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory()?,
            app_dir: PathBuf::new(),
        };
        db.conn.execute_batch(
            "CREATE TABLE djmdPlaylist(ID TEXT,Name TEXT,ParentID TEXT,Attribute INTEGER,SmartList TEXT,Seq INTEGER,rb_local_deleted INTEGER);
             INSERT INTO djmdPlaylist VALUES
                ('f-only','JACK','root',1,'',1,0),
                ('f-mix','Mix','root',1,'',2,0),
                ('p-mix1','Mix 1','root',0,'',3,0);")?;
        let err = series_for(&db, "JACK ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a folder"), "{err}");
        let series = series_for(&db, "Mix ")?;
        assert_eq!(series.keys().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(series[&1].id, "p-mix1");
        Ok(())
    }

    #[test]
    fn filing_rolls_over_and_retry_leaves_existing_entries_in_place() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory()?,
            app_dir: folder.path().into(),
        };
        db.conn.execute_batch(
            "CREATE TABLE djmdPlaylist (
                ID TEXT, Seq INTEGER, Name TEXT, ImagePath TEXT, Attribute INTEGER,
                ParentID TEXT, SmartList TEXT, UUID TEXT, rb_data_status INTEGER,
                rb_local_data_status INTEGER, rb_local_deleted INTEGER, rb_local_synced INTEGER,
                usn INTEGER, rb_local_usn INTEGER, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE djmdSongPlaylist (
                ID TEXT, PlaylistID TEXT, ContentID TEXT, TrackNo INTEGER, UUID TEXT,
                rb_data_status INTEGER, rb_local_data_status INTEGER, rb_local_deleted INTEGER,
                rb_local_synced INTEGER, usn INTEGER, rb_local_usn INTEGER, created_at TEXT, updated_at TEXT
             );
             CREATE TABLE djmdContent (ID TEXT, Title TEXT, ArtistID TEXT, rb_local_deleted INTEGER);
             CREATE TABLE djmdArtist (ID TEXT, Name TEXT);
             CREATE TABLE agentRegistry (registry_id TEXT, int_1 INTEGER, updated_at TEXT);
             INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, '');
             INSERT INTO djmdArtist VALUES ('artist', 'Artist');
             INSERT INTO djmdContent VALUES ('old','Old','artist',0),
                 ('a','Track one','artist',0), ('b','Track two','artist',0);
             INSERT INTO djmdPlaylist (ID, Seq, Name, Attribute, ParentID, UUID, rb_local_deleted)
                 VALUES ('root-list',1,'Mix 1',0,'root','original',0);
             INSERT INTO djmdSongPlaylist (ID, PlaylistID, ContentID, TrackNo, rb_local_deleted)
                 VALUES ('first','root-list','old',1,0);",
        )?;
        let write = |db: &MasterDb, edit: Edit| edit::apply(db, &edit).map(|_| ());
        let album = ["old", "a", "b"].map(String::from).to_vec();
        append_with(&db, "Mix ", album.clone(), 2, write)?;
        append_with(&db, "Mix ", album, 2, write)?;
        assert_eq!(playlists::members(&db, "root-list")?, ["old", "a"]);
        let (number, latest) = latest(&db, "Mix ")?;
        assert_eq!(number, 2);
        assert_eq!(playlists::members(&db, &latest.id)?, ["b"]);
        Ok(())
    }
    #[test]
    fn nested_series_uses_only_its_own_folder_and_rolls_over_in_place() -> Result<()> {
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory()?,
            app_dir: PathBuf::new(),
        };
        db.conn.execute_batch(
            "CREATE TABLE djmdPlaylist(ID TEXT,Name TEXT,ParentID TEXT,Attribute INTEGER,SmartList TEXT,Seq INTEGER,rb_local_deleted INTEGER);
             INSERT INTO djmdPlaylist VALUES
                ('root-list','Mix 9','root',0,'',1,0),
                ('folder','Live','root',1,'',2,0),
                ('a','Mix 1','folder',0,'',1,0),
                ('b','Mix 2','folder',0,'',2,0),
                ('c','Mix 3','folder',0,'',3,1);")?;
        let series = series_for(&db, "Live/Mix ")?;
        assert_eq!(series.keys().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(series_for(&db, "Mix ")?.len(), 1);
        let Edit::Create { name, parent } = next_playlist("Live/Mix ", &series[&2], 3) else {
            panic!()
        };
        assert_eq!(name, "Mix 3");
        assert_eq!(parent.as_deref(), Some("folder"));
        Ok(())
    }

    // This ignored test only operates in a disposable copy below a temporary HOME.
    #[test]
    #[ignore]
    fn copied_library_rollover() -> Result<()> {
        let home = PathBuf::from(std::env::var("HOME")?).canonicalize()?;
        ensure!(
            home.starts_with("/private/tmp") && home.join(".magpie-test").is_file(),
            "test home required"
        );
        let folder = db::rekordbox_app_dir()?.canonicalize()?;
        ensure!(folder.starts_with(&home), "expected a disposable database");
        let db = MasterDb::open()?;
        let prefix =
            std::env::var("MAGPIE_TEST_PLAYLIST_PREFIX").unwrap_or_else(|_| "all ".to_owned());
        let (n, p) = latest(&db, &prefix)?;
        let current = playlists::members(&db, &p.id)?;
        let count:usize=db.conn.query_row("SELECT count(*) FROM djmdSongPlaylist WHERE PlaylistID=?1 AND coalesce(rb_local_deleted,0)=0",[&p.id],|r|r.get::<_,u32>(0))? as usize;
        let mut taken = HashSet::new();
        for p in series_for(&db, &prefix)?.values() {
            taken.extend(playlists::members(&db, &p.id)?);
        }
        ensure!(count < CAP, "expected space in the test playlist");
        let candidates: Vec<String> = db
            .conn
            .prepare("SELECT ID FROM djmdContent WHERE coalesce(rb_local_deleted,0)=0")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
            .into_iter()
            .filter(|id| !taken.contains(id))
            .take(CAP - count + 2)
            .collect();
        ensure!(
            candidates.len() == CAP - count + 2,
            "not enough fixture tracks"
        );
        let before = series_for(&db, &prefix)?;
        let target = before.values().find(|x| x.id != p.id).unwrap();
        let old = playlists::members(&db, &target.id)?[0].clone();
        let mut ids = vec![old, current[0].clone()];
        ids.extend(candidates.clone());
        append(&db, &prefix, ids.clone(), CAP)?;
        append(&db, &prefix, ids, CAP)?;
        assert_eq!(latest(&db, &prefix)?.0, n + 1);
        assert_eq!(
            playlists::members(&db, &p.id)?.len(),
            current.len() + CAP - count
        );
        assert_eq!(
            playlists::members(&db, &latest(&db, &prefix)?.1.id)?,
            candidates[CAP - count..]
        );
        Ok(())
    }
}
