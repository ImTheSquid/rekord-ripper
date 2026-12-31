//! Compare actual files to the current Rekordbox snapshot, independently of likes.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use clap::ValueEnum;
use rekord_ripper::{db::MasterDb, playlists};
use serde::Serialize;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

pub const TARGET: &str = "latest";

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    /// Files without a matching collection path
    Unimported,
    /// Imported but in no regular playlist
    Unlisted,
    /// In other playlists only
    Elsewhere,
    /// Possible relocations for broken paths
    Moved,
    /// In Collection or the selected playlist, depending on setup
    Filed,
}

#[derive(Serialize)]
pub struct File {
    #[serde(skip)]
    pub track: Option<Track>,
    pub path: PathBuf,
    pub date: DateTime<Local>,
    pub status: View,
    pub playlists: BTreeSet<String>,
    pub old_path: Option<PathBuf>,
}

// Includes tracks referenced outside the two watched music folders.
pub type LinkedFiles = HashSet<(u64, u64)>;

#[derive(Serialize)]
pub struct Library {
    #[serde(skip)]
    pub linked: LinkedFiles,
    pub target: String,
    pub files: Vec<File>,
}

impl Library {
    pub fn scan(home: &Path, target: &str) -> Result<Self> {
        let mut files = vec![];
        for root in crate::config::get().roots(home) {
            ensure!(
                fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()),
                "Check {} in Discovery Settings",
                root.display()
            );
            walk(&root, &mut files).with_context(|| format!("reading {}", root.display()))?;
        }
        let db = MasterDb::open().context("opening the Rekordbox library")?;
        db.conn.execute_batch("PRAGMA query_only=ON; BEGIN;")?;
        let is_latest = target == TARGET;
        let playlist = if is_latest {
            crate::config::get()
                .playlist_prefix
                .as_deref()
                .map(|prefix| crate::filing::latest(&db, prefix).map(|(_, node)| node))
                .transpose()?
        } else {
            Some(playlists::resolve(&db, target)?)
        };
        let names = playlists::names_by_id(&db)?;
        let target = if let Some(node) = &playlist {
            ensure!(
                !node.smart && !node.folder,
                "choose a regular Rekordbox playlist"
            );
            names
                .get(&node.id)
                .context("Playlist name missing")?
                .clone()
        } else {
            "Collection".to_owned()
        };
        let prefix = is_latest
            .then(|| crate::config::get().playlist_prefix)
            .flatten()
            .map(|p| p.to_lowercase());
        let rows = collection(&db.conn, &names, playlist.as_ref().map(|p| p.id.as_str()))?;
        drop(db);
        let (files, linked) = classify_with_prefix(files, rows, prefix.as_deref())?;
        Ok(Self {
            target,
            files,
            linked,
        })
    }

    #[cfg(test)]
    pub fn count(&self, view: View) -> usize {
        self.files.iter().filter(|f| f.status == view).count()
    }
}

struct Audio {
    path: PathBuf,
    meta: fs::Metadata,
}

pub(crate) fn is_audio(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "flac"
                | "wav"
                | "wave"
                | "mp3"
                | "m4a"
                | "aif"
                | "aiff"
                | "aifc"
                | "aac"
                | "alac"
                | "ogg"
                | "opus"
        )
    })
}

fn walk(dir: &Path, files: &mut Vec<Audio>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&path, files)?;
        } else if kind.is_file() && is_audio(&path) {
            files.push(Audio {
                path,
                meta: entry.metadata()?,
            });
        }
    }
    Ok(())
}

#[derive(Default)]
struct Membership {
    track_priority: (bool, bool),
    track: Option<Track>,
    path: Option<PathBuf>,
    playlists: BTreeSet<String>,
    in_target: bool,
}

#[derive(Clone, Default)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: i64,
}

struct Record {
    path: PathBuf,
    original: PathBuf,
    size: Option<u64>,
    membership: Membership,
}

// Only explicit membership in live regular playlists counts. Compare IDs,
// since different folders may contain playlists with the same name.
fn collection(
    conn: &rusqlite::Connection,
    names: &HashMap<String, String>,
    target: Option<&str>,
) -> Result<Vec<Record>> {
    let mut by_id = HashMap::<String, Record>::new();
    let has_subtitle = conn
        .prepare("PRAGMA table_info(djmdContent)")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| {
                    rows.filter_map(Result::ok)
                        .any(|c| c.eq_ignore_ascii_case("Subtitle"))
                })
        })
        .unwrap_or(false);
    let subtitle_col = if has_subtitle { "c.Subtitle" } else { "NULL" };
    let sql = format!(
        "SELECT c.ID,coalesce(c.FolderPath,''),c.FileSize,p.ID,c.Title,a.Name,b.Name,c.Length,coalesce(c.OrgFolderPath,''),{subtitle_col}
         FROM djmdContent c
         LEFT JOIN djmdArtist a ON c.ArtistID=a.ID
         LEFT JOIN djmdAlbum b ON c.AlbumID=b.ID
         LEFT JOIN djmdSongPlaylist s ON s.ContentID=c.ID AND coalesce(s.rb_local_deleted,0)=0
         LEFT JOIN djmdPlaylist p ON p.ID=s.PlaylistID AND coalesce(p.rb_local_deleted,0)=0
            AND coalesce(p.Attribute,0)<>1 AND coalesce(p.SmartList,'')=''
         WHERE coalesce(c.rb_local_deleted,0)=0
            AND (
                c.FolderPath LIKE '/%' OR c.FolderPath LIKE '_:/%' OR c.FolderPath LIKE '_:\\%'
                OR (coalesce(c.FolderPath,'')='' AND (c.OrgFolderPath LIKE '/%' OR c.OrgFolderPath LIKE '_:/%' OR c.OrgFolderPath LIKE '_:\\%'))
            )
            AND coalesce(c.FileType,0) NOT IN (19,21,25,26)"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, String>(0)?;
        let rec = match by_id.entry(id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let raw_title = row.get::<_, Option<String>>(4)?.unwrap_or_default();
                let subtitle = row.get::<_, Option<String>>(9)?;
                let title = rekord_ripper::library::combine_title_and_mix(
                    &raw_title,
                    subtitle.as_deref(),
                );
                e.insert(Record {
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    original: PathBuf::from(row.get::<_, String>(8)?),
                    size: row
                        .get::<_, Option<i64>>(2)?
                        .filter(|v| *v > 0)
                        .map(|v| v as u64),
                    membership: Membership {
                        in_target: target.is_none(),
                        track: Some(Track {
                            id: row.get(0)?,
                            title,
                            artist: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                            album: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
                            duration: row.get::<_, Option<i64>>(7)?.unwrap_or_default(),
                        }),
                        ..Default::default()
                    },
                })
            }
        };
        if let Some(pid) = row.get::<_, Option<String>>(3)?
            && let Some(name) = names.get(&pid)
        {
            rec.membership.in_target |= Some(pid.as_str()) == target;
            rec.membership.playlists.insert(name.clone());
        }
    }
    Ok(by_id.into_values().collect())
}

/// All live local tracks in Rekordbox `master.db`, regardless of whether
/// their files live in the watched Discovery folders or the configured
/// playlist series. Used by manual "Match Local Track" so any imported local
/// track (including newly imported Collection tracks and Cloud Sync files)
/// can be found and bound.
pub fn all_local_tracks() -> Result<Vec<crate::catalog::Local>> {
    let db = MasterDb::open().context("opening the Rekordbox library")?;
    db.conn.execute_batch("PRAGMA query_only=ON; BEGIN;")?;
    let cloud_root = rekord_ripper::paths::cloud_sync_root();
    all_local_tracks_from_conn(&db.conn, cloud_root.as_deref())
}

fn is_native_local_path(p: &str) -> bool {
    if p.is_empty() || p.starts_with("/contents_") {
        return false;
    }
    if cfg!(windows) {
        p.len() >= 3 && p.as_bytes()[1] == b':' && matches!(p.as_bytes()[2], b'/' | b'\\')
    } else {
        p.starts_with('/')
    }
}

fn normalize_native_path(p: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(p.replace('/', "\\"))
    } else {
        PathBuf::from(p)
    }
}

fn resolve_db_local_path(
    folder_path: &str,
    org_folder_path: &str,
    cloud_root: Option<&Path>,
) -> Option<PathBuf> {
    if is_native_local_path(folder_path) {
        return Some(normalize_native_path(folder_path));
    }
    if is_native_local_path(org_folder_path) {
        return Some(normalize_native_path(org_folder_path));
    }
    if let Some(root) = cloud_root {
        for raw in [folder_path, org_folder_path] {
            let rel = raw.trim_start_matches(['/', '\\']);
            if !rel.is_empty() && raw.starts_with("/contents_") {
                return Some(root.join(rel));
            }
        }
    }
    None
}

/// Resolve the actual on-disk path for a Rekordbox track ID when binding a
/// manual match (falls back to Cloud Sync root if the original path moved).
pub fn resolve_track_file_on_disk(track_id: &str) -> Result<Option<PathBuf>> {
    let db = MasterDb::open().context("opening the Rekordbox library")?;
    db.conn.execute_batch("PRAGMA query_only=ON; BEGIN;")?;
    let row: Option<(String, Option<String>)> = db
        .conn
        .query_row(
            "SELECT coalesce(FolderPath,''), OrgFolderPath FROM djmdContent
             WHERE ID=?1 AND coalesce(rb_local_deleted,0)=0
               AND coalesce(FileType,0) NOT IN (19,21,25,26)
             LIMIT 1",
            [track_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((fp, org)) = row else {
        return Ok(None);
    };
    let cloud_root = rekord_ripper::paths::cloud_sync_root();
    let folder_opt = (!fp.is_empty()).then_some(fp.as_str());
    let org_opt = org.as_deref().filter(|s| !s.is_empty());
    Ok(rekord_ripper::paths::resolve_audio_path(
        folder_opt,
        org_opt,
        cloud_root.as_deref(),
    ))
}

pub(crate) fn all_local_tracks_from_conn(
    conn: &rusqlite::Connection,
    cloud_root: Option<&Path>,
) -> Result<Vec<crate::catalog::Local>> {
    let has_subtitle = conn
        .prepare("PRAGMA table_info(djmdContent)")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| {
                    rows.filter_map(Result::ok)
                        .any(|c| c.eq_ignore_ascii_case("Subtitle"))
                })
        })
        .unwrap_or(false);
    let subtitle_col = if has_subtitle { "c.Subtitle" } else { "NULL" };
    let sql = format!(
        "SELECT c.ID, coalesce(c.FolderPath,''), coalesce(c.OrgFolderPath,''),
                c.Title, a.Name, b.Name, c.Length, {subtitle_col}
         FROM djmdContent c
         LEFT JOIN djmdArtist a ON c.ArtistID=a.ID
         LEFT JOIN djmdAlbum b ON c.AlbumID=b.ID
         WHERE coalesce(c.rb_local_deleted,0)=0
           AND coalesce(c.FileType,0) NOT IN (19,21,25,26)
           AND (coalesce(c.FolderPath,'')<>'' OR coalesce(c.OrgFolderPath,'')<>'')"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let fp: String = row.get(1)?;
        let org: String = row.get(2)?;
        let Some(path) = resolve_db_local_path(&fp, &org, cloud_root) else {
            continue;
        };
        let raw_title = row.get::<_, Option<String>>(3)?.unwrap_or_default();
        let subtitle = row.get::<_, Option<String>>(7)?;
        let title =
            rekord_ripper::library::combine_title_and_mix(&raw_title, subtitle.as_deref());
        out.push(crate::catalog::Local {
            path,
            title,
            artist: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            album: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            seconds: row.get::<_, Option<i64>>(6)?.unwrap_or_default(),
            track: Some(id),
            filed: true,
            moved: false,
            ..Default::default()
        });
    }
    Ok(out)
}

pub fn identity(path: &Path) -> io::Result<(u64, u64)> {
    crate::platform::file_identity(path)
}

fn move_key(path: &Path, size: u64) -> Option<(String, u64)> {
    Some((path.file_name()?.to_str()?.to_lowercase(), size))
}

fn is_unresolvable_path_error(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // Paths from another OS (e.g. macOS Cloud Sync filenames with newlines,
        // colons, or >260 chars) or unmounted/offline drives cannot exist here:
        // 3 ERROR_PATH_NOT_FOUND, 15 ERROR_INVALID_DRIVE, 21 ERROR_NOT_READY,
        // 53 ERROR_BAD_NETPATH, 67 ERROR_BAD_NET_NAME, 123 ERROR_INVALID_NAME,
        // 161 ERROR_BAD_PATHNAME, 206 ERROR_FILENAME_EXCED_RANGE.
        matches!(
            e.raw_os_error(),
            Some(3 | 15 | 21 | 53 | 67 | 123 | 161 | 206)
        )
    }
    #[cfg(not(windows))]
    {
        // EINVAL (22), ENAMETOOLONG (63 on macOS, 36 on Linux).
        matches!(e.raw_os_error(), Some(22 | 36 | 63))
    }
}

// A row can refer to both a managed copy and the original local song.
// Compare existing regular files by identity, never by filename alone.
fn file_id(path: &Path) -> Result<Option<(u64, u64)>> {
    if !path.is_absolute() || path.to_string_lossy().starts_with("/contents_") {
        return Ok(None);
    }
    match fs::metadata(path) {
        Ok(m) if m.is_file() => match identity(path) {
            Ok(id) => Ok(Some(id)),
            Err(e) if is_unresolvable_path_error(&e) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
        },
        Ok(_) => Ok(None),
        Err(e) if is_unresolvable_path_error(&e) => Ok(None),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}

// Recheck the same row immediately before reusing its ID for playlist filing.
pub fn references(conn: &rusqlite::Connection, id: &str, path: &Path) -> Result<bool> {
    let (current, original): (String, Option<String>) = conn.query_row(
        "SELECT coalesce(FolderPath,''),OrgFolderPath FROM djmdContent
         WHERE ID=?1 AND coalesce(rb_local_deleted,0)=0
           AND coalesce(FileType,0) NOT IN (19,21,25,26)",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !current.is_empty()
        && !current.starts_with("/contents_")
        && !Path::new(&current).is_absolute()
    {
        return Ok(false);
    }
    let Some(expected) = file_id(path)? else {
        return Ok(false);
    };
    for candidate in std::iter::once(current).chain(original) {
        if file_id(Path::new(&candidate))? == Some(expected) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
fn classify(audio: Vec<Audio>, records: Vec<Record>) -> Result<(Vec<File>, LinkedFiles)> {
    classify_with_prefix(audio, records, None)
}

fn classify_with_prefix(
    audio: Vec<Audio>,
    records: Vec<Record>,
    lower_prefix: Option<&str>,
) -> Result<(Vec<File>, LinkedFiles)> {
    // Filesystem identity handles macOS case and Unicode spelling differences.
    let mut active = HashMap::<_, Membership>::new();
    let mut missing = HashMap::new();
    let cloud_root = rekord_ripper::paths::cloud_sync_root();
    for r in records {
        let cloud_path = cloud_root.as_deref().and_then(|root| {
            let s = r.path.to_string_lossy();
            s.starts_with("/contents_").then(|| {
                let rel = s.trim_start_matches(['/', '\\']);
                if cfg!(windows) {
                    root.join(rel.replace('/', "\\"))
                } else {
                    root.join(rel)
                }
            })
        });
        let current = file_id(&r.path)?;
        let original = file_id(&r.original)?;
        let cloud = match cloud_path.as_deref() {
            Some(p) => file_id(p)?,
            None => None,
        };
        let mut candidates: Vec<(Option<(u64, u64)>, bool, &Path)> = vec![
            (current, true, r.path.as_path()),
            (original, false, r.original.as_path()),
        ];
        if let Some(p) = cloud_path.as_deref() {
            candidates.push((cloud, false, p));
        }
        for (id, direct, src) in candidates {
            let Some(id) = id else { continue };
            if !direct && current == Some(id) {
                continue;
            }
            let entry = active.entry(id).or_default();
            // Keep metadata from a current path in preference to an alias,
            // but combine playlist memberships across all matching rows.
            let priority = (direct, r.membership.in_target);
            if entry.track.is_none() || priority > entry.track_priority {
                entry.track = r.membership.track.clone();
                entry.path = Some(src.to_path_buf());
                entry.track_priority = priority;
            }
            entry.in_target |= r.membership.in_target;
            entry
                .playlists
                .extend(r.membership.playlists.iter().cloned());
        }
        if current.is_none()
            && original.is_none()
            && cloud.is_none()
            && !r.path.to_string_lossy().starts_with("/contents_")
            && let Some(key) = r.size.and_then(|size| move_key(&r.path, size))
        {
            missing.entry(key).or_insert_with(Vec::new).push(r);
        }
    }
    let mut counts = HashMap::new();
    for a in &audio {
        if let Some(k) = move_key(&a.path, a.meta.len()) {
            *counts.entry(k).or_insert(0usize) += 1;
        }
    }
    let mut seen_ids = HashSet::with_capacity(audio.len());
    let mut files = Vec::with_capacity(audio.len());
    for Audio { path, meta } in audio {
        let id = identity(&path).with_context(|| format!("reading {}", path.display()))?;
        seen_ids.insert(id);
        let mut old_path = None;
        let mut playlists = BTreeSet::new();
        let status = if let Some(m) = active.get(&id) {
            playlists.clone_from(&m.playlists);
            if m.in_target {
                View::Filed
            } else if playlists.is_empty() {
                View::Unlisted
            } else {
                View::Elsewhere
            }
        } else if let Some(k) = move_key(&path, meta.len())
            && counts.get(&k) == Some(&1)
            && let Some([r]) = missing.get(&k).map(Vec::as_slice)
        {
            old_path = Some(r.path.clone());
            playlists.clone_from(&r.membership.playlists);
            View::Moved
        } else {
            View::Unimported
        };
        let date = meta.created().or_else(|_| meta.modified())?.into();
        files.push(File {
            track: active.get(&id).and_then(|m| m.track.clone()),
            path,
            date,
            status,
            playlists,
            old_path,
        });
    }
    // Include already-filed tracks from the configured Rekordbox playlist
    // series (even when their files live outside Singles/Albums) so Discovery
    // can match and associate against them without re-importing them.
    for (&id, m) in &active {
        if seen_ids.contains(&id) {
            continue;
        }
        let in_series = m.in_target
            || lower_prefix.is_some_and(|prefix| {
                m.playlists
                    .iter()
                    .any(|name| crate::filing::number_in(name, prefix).is_some())
            });
        if !in_series {
            continue;
        }
        let Some(raw_path) = m.path.as_deref() else {
            continue;
        };
        let path = match fs::symlink_metadata(raw_path) {
            Ok(meta) if meta.is_file() => {
                #[cfg(windows)]
                {
                    PathBuf::from(raw_path.to_string_lossy().replace('/', "\\"))
                }
                #[cfg(not(windows))]
                {
                    raw_path.to_path_buf()
                }
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                match crate::platform::canonicalize_clean(raw_path) {
                    Ok(real) if fs::symlink_metadata(&real).is_ok_and(|rm| rm.is_file()) => real,
                    _ => continue,
                }
            }
            _ => continue,
        };
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let date = meta.created().or_else(|_| meta.modified())?.into();
        files.push(File {
            track: m.track.clone(),
            path,
            date,
            status: View::Filed,
            playlists: m.playlists.clone(),
            old_path: None,
        });
    }
    files.sort_by(|a, b| b.date.cmp(&a.date).then(a.path.cmp(&b.path)));
    Ok((files, active.into_keys().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_audio_only_and_unambiguous_moves() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join("album"))?;
        for path in [
            "new.FLAC",
            "album/song.wav",
            "album/track.mp3",
            "track.mp3",
            "art.png",
            ".hidden.m4a",
            "wrongsize.mp3",
        ] {
            fs::write(dir.join(path), b"abcd")?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir, dir.join("loop"))?;
        let mut files = vec![];
        walk(dir, &mut files)?;
        assert_eq!(files.len(), 5);
        let old = |name: &str, size| Record {
            path: dir.join("old").join(name),
            original: PathBuf::new(),
            size: Some(size),
            membership: Membership::default(),
        };
        let (output, _) = classify(
            files,
            vec![
                old("song.wav", 4),
                old("track.mp3", 4),
                old("wrongsize.mp3", 5),
            ],
        )?;
        let moved = output
            .iter()
            .filter(|f| f.status == View::Moved)
            .collect::<Vec<_>>();
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].path, dir.join("album/song.wav"));
        assert_eq!(
            moved[0].old_path.as_ref().unwrap(),
            &dir.join("old/song.wav")
        );
        assert_eq!(
            output
                .iter()
                .filter(|f| f.status == View::Unimported)
                .count(),
            4
        );
        Ok(())
    }

    fn test_db() -> Result<rusqlite::Connection> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch("
          CREATE TABLE djmdContent(ID TEXT,FolderPath TEXT,OrgFolderPath TEXT,FileSize INTEGER,FileType INTEGER,rb_local_deleted INTEGER,Title TEXT, ArtistID TEXT, AlbumID TEXT, Length INTEGER);
          CREATE TABLE djmdArtist(ID TEXT,Name TEXT);
          CREATE TABLE djmdAlbum(ID TEXT,Name TEXT);
          CREATE TABLE djmdPlaylist(ID TEXT,Attribute INTEGER,SmartList TEXT,rb_local_deleted INTEGER);
          CREATE TABLE djmdSongPlaylist(ContentID TEXT,PlaylistID TEXT,rb_local_deleted INTEGER);
          INSERT INTO djmdPlaylist VALUES ('target',0,NULL,0),('other',0,'',0),('gone',0,NULL,1),('smart',0,'query',0);
          INSERT INTO djmdSongPlaylist VALUES ('a','other',0),('b','target',0),('c','other',0),
             ('d','target',1),('d','gone',0),('d','smart',0),('e','target',0),('f','target',0);")?;
        Ok(db)
    }

    #[test]
    fn original_paths_resolve_virtual_and_managed_tracks_without_guessing() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let db = test_db()?;
        let names = [
            ("target".into(), "all 3".into()),
            ("other".into(), "all 1".into()),
        ]
        .into();
        fs::create_dir(dir.join("other"))?;
        for name in [
            "original",
            "managed",
            "linked",
            "other/original",
            "ignored",
            "no-current",
            "alias",
        ] {
            fs::write(dir.join(format!("{name}.flac")), b"audio")?;
        }
        let path = |s: &str| dir.join(format!("{s}.flac")).to_str().unwrap().to_owned();
        for (id, current, org, kind, deleted) in [
            (
                "a",
                "/contents_1/virtual.flac".into(),
                path("original"),
                5,
                0,
            ),
            ("b", path("managed"), path("linked"), 5, 0),
            ("c", path("linked"), String::new(), 5, 0),
            ("d", path("old"), path("alias"), 5, 0),
            ("e", path("gone"), path("ignored"), 5, 1),
            ("f", path("stream"), path("ignored"), 19, 0),
            ("g", String::new(), path("no-current"), 5, 0),
        ] {
            db.execute("INSERT INTO djmdContent(ID,FolderPath,OrgFolderPath,FileSize,FileType,rb_local_deleted)
                        VALUES(?1,?2,?3,20,?4,?5)",rusqlite::params![id,current,org,kind,deleted])?;
        }
        let mut audio = vec![];
        walk(dir, &mut audio)?;
        let (files, linked) = classify(audio, collection(&db, &names, Some("target"))?)?;
        let get = |name: &str| {
            files
                .iter()
                .find(|f| f.path == Path::new(&path(name)))
                .unwrap()
        };
        assert_eq!(get("original").status, View::Elsewhere);
        assert!(get("original").playlists.contains("all 1"));
        assert_eq!(get("original").track.as_ref().unwrap().id, "a");
        assert!(linked.contains(&identity(Path::new(&path("original")))?));
        assert_eq!(get("other/original").status, View::Unimported);
        assert_eq!(get("ignored").status, View::Unimported);
        assert_eq!(get("no-current").status, View::Unlisted);
        assert_eq!(get("alias").status, View::Unlisted);
        assert_eq!(get("managed").status, View::Filed);
        assert_eq!(get("linked").status, View::Filed);
        assert_eq!(get("linked").playlists.len(), 2);
        assert_eq!(get("linked").track.as_ref().unwrap().id, "c");
        assert!(references(&db, "a", &get("original").path)?);
        assert!(references(&db, "b", &get("linked").path)?);
        assert!(references(&db, "b", &get("managed").path)?);
        assert!(!references(&db, "a", &get("other/original").path)?);
        db.execute("UPDATE djmdContent SET OrgFolderPath=NULL WHERE ID='a'", [])?;
        assert!(!references(&db, "a", &get("original").path)?);
        Ok(())
    }

    #[test]
    fn membership_is_per_file_and_ignores_deleted_stream_and_smart_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = test_db()?;
        for (id, name, kind, deleted) in [
            ("a", "1", 5, 0),
            ("b", "1", 5, 0),
            ("c", "2", 5, 0),
            ("d", "3", 5, 0),
            ("e", "4", 5, 1),
            ("f", "5", 19, 0),
        ] {
            let path = dir.path().join(format!("{name}.flac"));
            fs::write(&path, b"test")?;
            db.execute(
                "INSERT INTO djmdContent(ID,FolderPath,FileSize,FileType,rb_local_deleted) VALUES(?1,?2,4,?3,?4)",
                rusqlite::params![id, path.to_str(), kind, deleted],
            )?;
        }
        let names = ["target", "other", "gone", "smart"]
            .map(|s| (s.to_owned(), s.to_owned()))
            .into();
        let records = collection(&db, &names, Some("target"))?;
        let mut audio = vec![];
        walk(dir.path(), &mut audio)?;
        let (files, linked) = classify(audio, records)?;
        let get = |n| {
            files
                .iter()
                .find(|f| f.path.ends_with(format!("{n}.flac")))
                .unwrap()
        };
        assert_eq!(get(1).status, View::Filed);
        assert!(linked.contains(&identity(&get(1).path)?));
        assert_eq!(get(1).playlists.len(), 2);
        assert_eq!(get(2).status, View::Elsewhere);
        assert_eq!(get(3).status, View::Unlisted);
        assert_eq!(get(4).status, View::Unimported);
        assert_eq!(get(5).status, View::Unimported);

        // With no playlist target, a live local track is sufficient. Keep
        // playlist names available for inspection without requiring membership.
        let mut audio = vec![];
        walk(dir.path(), &mut audio)?;
        let (files, _) = classify(audio, collection(&db, &names, None)?)?;
        for (n, status) in [
            (1, View::Filed),
            (2, View::Filed),
            (3, View::Filed),
            (4, View::Unimported),
            (5, View::Unimported),
        ] {
            let file = files
                .iter()
                .find(|f| f.path.ends_with(format!("{n}.flac")))
                .unwrap();
            assert_eq!(file.status, status);
            assert_eq!(file.track.is_some(), status == View::Filed);
            if n == 3 {
                assert!(file.playlists.is_empty());
            }
        }

        Ok(())
    }

    #[test]
    fn configured_playlist_tracks_outside_watched_folders_are_indexed_as_filed() -> Result<()> {
        let watched = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let db = test_db()?;
        let names = [
            ("target".into(), "all 2".into()),
            ("other".into(), "all 1".into()),
            ("unrelated".into(), "Random".into()),
        ]
        .into();
        db.execute(
            "INSERT INTO djmdPlaylist VALUES ('unrelated',0,'',0)",
            [],
        )?;
        db.execute(
            "INSERT INTO djmdSongPlaylist VALUES ('ext-series','other',0),('ext-target','target',0),('ext-other','unrelated',0)",
            [],
        )?;
        let series_file = outside.path().join("from-all-1.flac");
        let target_file = outside.path().join("from-all-2.flac");
        let unrelated_file = outside.path().join("from-random.flac");
        for p in [&series_file, &target_file, &unrelated_file] {
            fs::write(p, b"audio")?;
        }
        for (id, p) in [
            ("ext-series", &series_file),
            ("ext-target", &target_file),
            ("ext-other", &unrelated_file),
        ] {
            db.execute(
                "INSERT INTO djmdContent(ID,FolderPath,FileSize,FileType,rb_local_deleted,Title)
                 VALUES(?1,?2,5,5,0,?1)",
                rusqlite::params![id, p.to_str()],
            )?;
        }
        let mut audio = vec![];
        walk(watched.path(), &mut audio)?;
        let records = collection(&db, &names, Some("target"))?;
        let (files, _) = classify_with_prefix(audio, records, Some("all "))?;
        let paths: HashSet<_> = files.iter().map(|f| f.path.clone()).collect();
        assert!(paths.contains(&series_file));
        assert!(paths.contains(&target_file));
        assert!(!paths.contains(&unrelated_file));
        assert!(files.iter().all(|f| f.status == View::Filed));
        Ok(())
    }

    #[test]
    fn all_local_tracks_includes_collection_and_unrelated_playlist_tracks() -> Result<()> {
        let outside = tempfile::tempdir()?;
        let db = test_db()?;
        let col_file = outside.path().join("fresh-import.flac");
        let stream_path = "https://soundcloud.com/artist/track";
        fs::write(&col_file, b"audio")?;
        db.execute(
            "INSERT INTO djmdContent(ID,FolderPath,FileSize,FileType,rb_local_deleted,Title)
             VALUES('c1',?1,5,5,0,'Fresh Import'),('s1',?2,0,19,0,'Stream Track')",
            rusqlite::params![col_file.to_str(), stream_path],
        )?;
        let locals = all_local_tracks_from_conn(&db, None)?;
        assert_eq!(locals.len(), 1);
        assert_eq!(locals[0].track.as_deref(), Some("c1"));
        assert_eq!(locals[0].title, "Fresh Import");
        assert!(locals[0].filed);
        Ok(())
    }

    #[test]
    fn file_id_ignores_invalid_paths_from_other_os() -> Result<()> {
        let bad = PathBuf::from(if cfg!(windows) {
            "C:\\nonexistent\\jhl - black dress (jhl club edit)\n.m4a"
        } else {
            "/nonexistent/jhl - black dress (jhl club edit)\n.m4a"
        });
        assert_eq!(file_id(&bad)?, None);
        Ok(())
    }
}
