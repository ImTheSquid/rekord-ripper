//! Relocate missing or moved Rekordbox tracks to their new files on disk.
//!
//! Updating `djmdContent` in place preserves the track's `ID`, `UUID`, cues
//! (`djmdCue`), beat grids (`AnalysisDataPath` / `ANLZ0000.DAT`), playlists
//! (`djmdSongPlaylist`), ratings, play counts, and artwork — matching
//! Rekordbox's own Relocate / Auto Relocate workflow while backing up
//! `master.db` first and bumping `rb_local_usn` so Cloud Library Sync sees the
//! updated path.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, params};

use crate::audio::AudioInfo;
use crate::db::{MasterDb, now_db_string};
use crate::format::{self, Origin};

/// Planned in-place relocation for one `djmdContent` row.
#[derive(Debug, Clone)]
pub struct RelocatePlan {
    pub content_id: String,
    pub title: String,
    pub artist: String,
    pub old_path: String,
    pub new_path: String,
    pub file_name: String,
    pub file_size: u64,
    pub file_type: i64,
    pub length: i64,
    pub sample_rate: i64,
    pub bit_rate: i64,
    pub bit_depth: i64,
    pub warnings: Vec<String>,
}

/// Snapshot of a missing track sent to the background worker for Auto Relocate.
#[derive(Debug, Clone)]
pub struct MissingTrackSpec {
    pub content_id: String,
    pub title: String,
    pub artist: String,
    pub old_path: String,
    pub file_name: String,
    pub file_size: Option<u64>,
    pub length_secs: Option<i64>,
}

/// Result of scanning one or more directories for missing tracks.
pub struct AutoRelocateScan {
    pub matched: Vec<(String, PathBuf, Result<AudioInfo, String>)>,
    pub unmatched: Vec<(String, String)>,
    pub ambiguous: Vec<(String, String)>,
}

fn bit_rate_kbps(info: &AudioInfo) -> i64 {
    info.bit_rate
        .map(|bps| bps.saturating_add(500) / 1000)
        .unwrap_or(0)
}

fn norm_alnum(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "flac" | "wav" | "aiff" | "aif" | "mp3" | "m4a" | "aac" | "alac"
            )
        })
}

/// Plan relocating `content_id` to `path` without writing anything.
pub fn plan_relocate(
    db: &MasterDb,
    content_id: &str,
    path: &Path,
    info: &AudioInfo,
) -> Result<RelocatePlan> {
    let abs = crate::platform::canonicalize_clean(path)
        .with_context(|| format!("resolving {}", path.display()))?;
    if !abs.is_file() {
        bail!("{} is not a regular file", abs.display());
    }

    let file_type = info.rekordbox_file_type(&abs).ok_or_else(|| {
        anyhow!(
            "rekordbox cannot read {} (codec {:?})",
            abs.display(),
            info.codec
        )
    })?;
    if file_type == crate::import::UNPLAYABLE_FILE_TYPE {
        bail!(
            "cannot relocate to {} with FileType 0 (unknown format, codec {:?})",
            abs.display(),
            info.codec
        );
    }

    type ContentRow = (
        String,
        String,
        String,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let row: Option<ContentRow> = db
        .conn
        .query_row(
            "SELECT COALESCE(c.Title, ''), COALESCE(a.Name, ''), COALESCE(c.FolderPath, ''),
                    c.FileType, c.Length, c.ServiceID
             FROM djmdContent c
             LEFT JOIN djmdArtist a ON a.ID = c.ArtistID
             WHERE c.ID = ?1 AND (c.rb_local_deleted = 0 OR c.rb_local_deleted IS NULL)",
            params![content_id],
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
        .optional()?;

    let Some((title, artist, old_path, old_file_type, old_length, service_id)) = row else {
        bail!("track {content_id} no longer exists in rekordbox");
    };

    let origin = format::origin(old_file_type, Some(&old_path), service_id);
    if origin == Origin::Stream {
        bail!("cannot relocate streaming track \"{title}\" — import or upgrade it instead");
    }

    let new_path = crate::paths::rekordbox_folder_path(&abs);
    if origin == Origin::Local && crate::platform::paths_match_str(&old_path, &new_path) {
        bail!("track already points to {new_path}");
    }

    let conflict: Option<(String, String)> = db
        .conn
        .query_row(
            "SELECT ID, COALESCE(Title, '') FROM djmdContent
             WHERE ID != ?1
               AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
               AND (FolderPath = ?2 OR OrgFolderPath = ?2)
             LIMIT 1",
            params![content_id, new_path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((other_id, other_title)) = conflict {
        let label = if other_title.trim().is_empty() {
            format!("track {other_id}")
        } else {
            format!("\"{}\" (track {other_id})", other_title.trim())
        };
        bail!("{new_path} is already linked to {label} in rekordbox");
    }

    let file_name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("{} has no filename", abs.display()))?;

    let new_length = info.length_secs();
    let mut warnings = Vec::new();
    if let Some(prev_len) = old_length
        && prev_len > 0
        && (prev_len - new_length).abs() > 2
    {
        warnings.push(format!(
            "duration differs (was {prev_len}s, new file is {new_length}s) — existing cues may be offset"
        ));
    }
    if let Some(prev_ft) = old_file_type
        && prev_ft != file_type
    {
        warnings.push(format!(
            "format changes from {} to {}",
            format::file_type_name(Some(prev_ft)),
            format::file_type_name(Some(file_type))
        ));
    }
    if origin == Origin::Cloud {
        warnings.push("switching from Cloud Sync path to a local file".into());
    }

    Ok(RelocatePlan {
        content_id: content_id.to_owned(),
        title,
        artist,
        old_path,
        new_path,
        file_name,
        file_size: info.file_size,
        file_type,
        length: new_length,
        sample_rate: info.sample_rate.unwrap_or(0),
        bit_rate: bit_rate_kbps(info),
        bit_depth: info.bit_depth.unwrap_or(0),
        warnings,
    })
}

/// Apply one or more planned relocations in a single transaction, bumping
/// `rb_local_usn` so Rekordbox and Cloud Library Sync pick up the updated paths.
pub fn apply_relocate(db: &mut MasterDb, plans: &[RelocatePlan]) -> Result<usize> {
    if plans.is_empty() {
        return Ok(0);
    }

    let base_usn = db.read_local_usn()?;
    let mut next_usn = base_usn;
    let mut allocate = || {
        next_usn += 1;
        next_usn
    };
    let now = now_db_string();

    let tx = db.conn.unchecked_transaction()?;
    let mut updated = 0usize;

    for plan in plans {
        let conflict: Option<String> = tx
            .query_row(
                "SELECT ID FROM djmdContent
                 WHERE ID != ?1
                   AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
                   AND (FolderPath = ?2 OR OrgFolderPath = ?2)
                 LIMIT 1",
                params![plan.content_id, plan.new_path],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(other_id) = conflict {
            bail!(
                "{} is already linked to track {other_id} in rekordbox",
                plan.new_path
            );
        }

        let n = tx.execute(
            "UPDATE djmdContent
             SET FolderPath = :folder_path,
                 OrgFolderPath = :folder_path,
                 FileNameL = :file_name,
                 FileNameS = :file_name,
                 FileSize = :file_size,
                 FileType = :file_type,
                 Length = :length,
                 SampleRate = :sample_rate,
                 BitRate = :bit_rate,
                 BitDepth = :bit_depth,
                 ServiceID = 0,
                 rb_local_usn = :usn,
                 rb_local_synced = 0,
                 updated_at = :now
             WHERE ID = :id AND (rb_local_deleted = 0 OR rb_local_deleted IS NULL)",
            rusqlite::named_params! {
                ":folder_path": plan.new_path,
                ":file_name": plan.file_name,
                ":file_size": plan.file_size as i64,
                ":file_type": plan.file_type,
                ":length": plan.length,
                ":sample_rate": plan.sample_rate,
                ":bit_rate": plan.bit_rate,
                ":bit_depth": plan.bit_depth,
                ":usn": allocate(),
                ":now": now,
                ":id": plan.content_id,
            },
        )?;
        updated += n;
    }

    db.write_local_usn(next_usn)?;
    tx.commit()?;
    Ok(updated)
}

fn collect_audio_files(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, u64)>) {
    if depth > 12 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_audio_files(&path, depth + 1, out);
        } else if ft.is_file() && is_audio_file(&path) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path, size));
        }
    }
}

/// Scan `search_dirs` for audio files matching `targets` by filename (or exact
/// file size + duration/title when renamed) and probe each unique match.
pub fn scan_auto_relocate(
    targets: &[MissingTrackSpec],
    search_dirs: &[PathBuf],
) -> AutoRelocateScan {
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    for dir in search_dirs {
        if dir.is_dir() {
            collect_audio_files(dir, 0, &mut files);
        }
    }

    let mut by_name: HashMap<String, Vec<(PathBuf, u64)>> = HashMap::new();
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    for (path, size) in files {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            by_name
                .entry(name.to_lowercase())
                .or_default()
                .push((path.clone(), size));
        }
        if size >= 65_536 {
            by_size.entry(size).or_default().push(path);
        }
    }

    let mut matched = Vec::new();
    let mut unmatched = Vec::new();
    let mut ambiguous = Vec::new();
    let mut claimed: HashSet<PathBuf> = HashSet::new();

    for target in targets {
        let label = if target.artist.trim().is_empty() {
            target.title.clone()
        } else {
            format!("{} — {}", target.artist, target.title)
        };
        let lookup_name = if !target.file_name.trim().is_empty() {
            target.file_name.trim().to_lowercase()
        } else {
            target
                .old_path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_lowercase()
        };

        // 1. Exact case-insensitive filename match (narrowed by FileSize when multiple exist).
        if !lookup_name.is_empty()
            && let Some(cands) = by_name.get(&lookup_name)
        {
            let free: Vec<&(PathBuf, u64)> =
                cands.iter().filter(|(p, _)| !claimed.contains(p)).collect();
            let narrowed: Vec<&(PathBuf, u64)> = if free.len() > 1
                && let Some(sz) = target.file_size.filter(|&s| s > 0)
            {
                let exact: Vec<_> = free.iter().copied().filter(|(_, s)| *s == sz).collect();
                if exact.is_empty() { free } else { exact }
            } else {
                free
            };

            if narrowed.len() == 1 {
                let path = narrowed[0].0.clone();
                claimed.insert(path.clone());
                let probed = crate::audio::probe(&path).map_err(|e| format!("{e:#}"));
                matched.push((target.content_id.clone(), path, probed));
                continue;
            } else if narrowed.len() > 1 {
                ambiguous.push((
                    label,
                    format!("{} files named \"{}\"", narrowed.len(), target.file_name),
                ));
                continue;
            }
        }

        // 2. Fallback: exact file size + duration (+ title/stem match for PCM) for renamed files.
        if let Some(sz) = target.file_size.filter(|&s| s >= 65_536)
            && let Some(cands) = by_size.get(&sz)
        {
            let target_title = norm_alnum(&target.title);
            let mut verified: Vec<(PathBuf, AudioInfo)> = Vec::new();
            for p in cands {
                if claimed.contains(p) {
                    continue;
                }
                let Ok(info) = crate::audio::probe(p) else {
                    continue;
                };
                if let Some(expected_len) = target.length_secs.filter(|&l| l > 0)
                    && (info.length_secs() - expected_len).abs() > 1
                {
                    continue;
                }
                let is_pcm = info.codec.as_deref().is_some_and(|c| c.starts_with("pcm_"));
                if is_pcm {
                    let cand_title = info
                        .tags
                        .title
                        .as_deref()
                        .map(norm_alnum)
                        .unwrap_or_default();
                    let cand_stem = p
                        .file_stem()
                        .map(|s| norm_alnum(&s.to_string_lossy()))
                        .unwrap_or_default();
                    let name_ok = !target_title.is_empty()
                        && (cand_title == target_title || cand_stem.contains(&target_title));
                    if !name_ok {
                        continue;
                    }
                }
                verified.push((p.clone(), info));
            }
            if verified.len() == 1 {
                let (path, info) = verified.remove(0);
                claimed.insert(path.clone());
                matched.push((target.content_id.clone(), path, Ok(info)));
                continue;
            } else if verified.len() > 1 {
                ambiguous.push((
                    label,
                    format!("{} files match size and duration", verified.len()),
                ));
                continue;
            }
        }

        unmatched.push((label, lookup_name));
    }

    AutoRelocateScan {
        matched,
        unmatched,
        ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> MasterDb {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agentRegistry (
                 registry_id TEXT PRIMARY KEY,
                 int_1 INTEGER,
                 updated_at TEXT
             );
             INSERT INTO agentRegistry VALUES ('localUpdateCount', 100, '');
             CREATE TABLE djmdArtist (
                 ID TEXT PRIMARY KEY,
                 Name TEXT
             );
             INSERT INTO djmdArtist VALUES ('a1', 'DEBASEMENT');
             CREATE TABLE djmdContent (
                 ID TEXT PRIMARY KEY,
                 UUID TEXT,
                 Title TEXT,
                 ArtistID TEXT,
                 FolderPath TEXT,
                 OrgFolderPath TEXT,
                 FileNameL TEXT,
                 FileNameS TEXT,
                 FileSize INTEGER,
                 FileType INTEGER,
                 Length INTEGER,
                 SampleRate INTEGER,
                 BitRate INTEGER,
                 BitDepth INTEGER,
                 ServiceID INTEGER,
                 AnalysisDataPath TEXT,
                 rb_local_deleted INTEGER,
                 rb_local_synced INTEGER,
                 rb_local_usn INTEGER,
                 updated_at TEXT
             );
             INSERT INTO djmdContent VALUES (
                 '146588920', 'uuid-1', 'STAY IN UR LANE', 'a1',
                 '/Users/mac/Music/02 - STAY IN UR LANE.flac',
                 '/Users/mac/Music/02 - STAY IN UR LANE.flac',
                 '02 - STAY IN UR LANE.flac',
                 '02 - STAY IN UR LANE.flac',
                 4096, 5, 180, 44100, 900, 16, 0,
                 '/PIONEER/USBANLZ/abc/ANLZ0000.DAT',
                 0, 1, 50, '2026-01-01 00:00:00.000 +00:00'
             );",
        )
        .unwrap();
        MasterDb {
            conn,
            app_dir: PathBuf::from("."),
        }
    }

    fn flac_info(size: u64, duration: f64) -> AudioInfo {
        AudioInfo {
            duration_secs: duration,
            sample_rate: Some(44100),
            bit_depth: Some(16),
            channels: Some(2),
            bit_rate: Some(900_000),
            codec: Some("flac".into()),
            file_size: size,
            tags: Default::default(),
        }
    }

    #[test]
    fn plan_and_apply_relocate_updates_path_while_preserving_identity_and_anlz() {
        let dir = std::env::temp_dir().join(format!("rr-relocate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let new_file = dir.join("02 - STAY IN UR LANE.flac");
        std::fs::write(&new_file, vec![0xAAu8; 4096]).unwrap();

        let mut db = test_db();
        let plan = plan_relocate(&db, "146588920", &new_file, &flac_info(4096, 180.0)).unwrap();
        assert_eq!(plan.content_id, "146588920");
        assert!(plan.warnings.is_empty());
        assert!(!plan.new_path.starts_with(r"\\?\"));

        let count = apply_relocate(&mut db, std::slice::from_ref(&plan)).unwrap();
        assert_eq!(count, 1);

        let (folder, org, fname, anlz, synced, usn): (String, String, String, String, i64, i64) =
            db.conn
                .query_row(
                    "SELECT FolderPath, OrgFolderPath, FileNameL, AnalysisDataPath, rb_local_synced, rb_local_usn
                     FROM djmdContent WHERE ID = '146588920'",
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
        assert_eq!(folder, plan.new_path);
        assert_eq!(org, plan.new_path);
        assert_eq!(fname, "02 - STAY IN UR LANE.flac");
        assert_eq!(anlz, "/PIONEER/USBANLZ/abc/ANLZ0000.DAT");
        assert_eq!(synced, 0);
        assert_eq!(usn, 101);
        assert_eq!(db.read_local_usn().unwrap(), 101);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relocate_rejects_conflict_with_another_row_and_warns_on_duration_or_format_change() {
        let dir = std::env::temp_dir().join(format!("rr-relocate-warn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav_file = dir.join("02 - STAY IN UR LANE.wav");
        std::fs::write(&wav_file, vec![0xBBu8; 8192]).unwrap();
        let taken_file = dir.join("taken.flac");
        std::fs::write(&taken_file, vec![0xCCu8; 4096]).unwrap();

        let db = test_db();
        let taken_norm = crate::paths::rekordbox_folder_path(
            &crate::platform::canonicalize_clean(&taken_file).unwrap(),
        );
        db.conn
            .execute(
                "INSERT INTO djmdContent VALUES (
                     '999', 'uuid-2', 'Other', 'a1', ?1, ?1, 'taken.flac', 'taken.flac',
                     4096, 5, 180, 44100, 900, 16, 0, '', 0, 1, 51, ''
                 )",
                params![taken_norm],
            )
            .unwrap();

        // Pointing at another track's path must fail cleanly.
        let err = plan_relocate(&db, "146588920", &taken_file, &flac_info(4096, 180.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("already linked"), "got: {err}");

        // Relocating FLAC -> WAV with different duration succeeds with warnings.
        let wav_info = AudioInfo {
            duration_secs: 186.0,
            sample_rate: Some(44100),
            bit_depth: Some(24),
            channels: Some(2),
            bit_rate: Some(2_116_800),
            codec: Some("pcm_s24le".into()),
            file_size: 8192,
            tags: Default::default(),
        };
        let plan = plan_relocate(&db, "146588920", &wav_file, &wav_info).unwrap();
        assert_eq!(plan.file_type, 11);
        assert_eq!(plan.warnings.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relocate_rejects_streaming_tracks() {
        let dir = std::env::temp_dir().join(format!("rr-relocate-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("song.flac");
        std::fs::write(&f, vec![0xAAu8; 4096]).unwrap();

        let db = test_db();
        db.conn
            .execute(
                "UPDATE djmdContent SET FileType = 19, FolderPath = 'soundcloud:tracks:123' WHERE ID = '146588920'",
                [],
            )
            .unwrap();
        let err = plan_relocate(&db, "146588920", &f, &flac_info(4096, 180.0))
            .unwrap_err()
            .to_string();
        assert!(err.contains("streaming"), "got: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_auto_relocate_matches_by_filename_and_skips_ambiguous_duplicates() {
        let dir = std::env::temp_dir().join(format!("rr-auto-relocate-{}", std::process::id()));
        let sub_a = dir.join("album_a");
        let sub_b = dir.join("album_b");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();

        let unique_track = sub_a.join("02 - STAY IN UR LANE.flac");
        assert!(
            crate::media_command("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-metadata",
                    "title=STAY IN UR LANE",
                ])
                .arg(&unique_track)
                .status()
                .unwrap()
                .success()
        );
        // Same filename in two subfolders with identical size -> ambiguous.
        let bytes = std::fs::read(&unique_track).unwrap();
        std::fs::write(sub_a.join("dup.flac"), &bytes).unwrap();
        std::fs::write(sub_b.join("dup.flac"), &bytes).unwrap();

        let targets = vec![
            MissingTrackSpec {
                content_id: "1".into(),
                title: "STAY IN UR LANE".into(),
                artist: "DEBASEMENT".into(),
                old_path: "/old/02 - STAY IN UR LANE.flac".into(),
                file_name: "02 - STAY IN UR LANE.flac".into(),
                file_size: Some(bytes.len() as u64),
                length_secs: Some(1),
            },
            MissingTrackSpec {
                content_id: "2".into(),
                title: "Dup".into(),
                artist: "Artist".into(),
                old_path: "/old/dup.flac".into(),
                file_name: "dup.flac".into(),
                file_size: Some(bytes.len() as u64),
                length_secs: Some(1),
            },
            MissingTrackSpec {
                content_id: "3".into(),
                title: "Gone".into(),
                artist: "Nobody".into(),
                old_path: "/old/gone.flac".into(),
                file_name: "gone.flac".into(),
                file_size: Some(99999),
                length_secs: Some(200),
            },
        ];

        let scan = scan_auto_relocate(&targets, std::slice::from_ref(&dir));
        assert_eq!(scan.matched.len(), 1);
        assert_eq!(scan.matched[0].0, "1");
        assert!(scan.matched[0].2.is_ok());
        assert_eq!(scan.ambiguous.len(), 1);
        assert_eq!(scan.unmatched.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
