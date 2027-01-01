//! Remove tracks from the collection, optionally handing local paths to the
//! frontend for its operating system's Trash.

use std::collections::HashSet;
use std::path::Path;

use crate::db::MasterDb;
use crate::format::{self, Origin};
use crate::library::AUDIO_FILE_TYPES;

use super::{Session, suggested_destinations};

impl Session {
    /// The paths returned are eligible for Trash only after the database commit.
    pub fn delete_tracks(&mut self, tracks: &[(&str, &str)], with_audio: bool) -> Vec<String> {
        if tracks.is_empty() || !self.preflight() {
            return Vec::new();
        }
        let ids: HashSet<_> = tracks.iter().map(|&(id, _)| id).collect();
        let files = if with_audio {
            match audio_to_trash(&self.db, &ids) {
                Ok(files) => files,
                Err(e) => {
                    self.status
                        .err(format!("Could not check audio paths: {e:#}"));
                    return Vec::new();
                }
            }
        } else {
            Vec::new()
        };
        if let Err(e) = self.ensure_session_backup() {
            self.status
                .err(format!("Could not back up master.db: {e:#}"));
            return Vec::new();
        }
        let checked: Vec<_> = tracks.iter().map(|&(id, uuid)| (id, Some(uuid))).collect();
        let count = match crate::import::tombstone_tracks(&self.db, &checked) {
            Ok(count) => count,
            Err(e) => {
                self.status.err(format!("Could not delete tracks: {e:#}"));
                return Vec::new();
            }
        };

        self.rows.retain(|row| !ids.contains(row.id.as_str()));
        self.rebuild_row_indices();
        self.rows_revision += 1;
        self.playlists_revision += 1;
        self.status
            .ok(format!("Deleted {count} track(s) from the library."));
        if with_audio && count > 0 && files.is_empty() {
            self.status
                .warn("Tracks deleted. No unshared local files to trash.");
        }
        match suggested_destinations(&self.db) {
            Ok(suggested) => self.suggested = suggested,
            Err(e) => self.status.warn(format!(
                "Tracks deleted; failed to refresh suggested transfers: {e:#}"
            )),
        }
        if count > 0 { files } else { Vec::new() }
    }
}

fn audio_to_trash(db: &MasterDb, ids: &HashSet<&str>) -> anyhow::Result<Vec<String>> {
    // Check other live rows as well. A file can be used by multiple tracks,
    // including via another spelling of the path or a symlink.
    let mut stmt = db.conn.prepare(
        "SELECT ID, FolderPath, OrgFolderPath, FileType, ServiceID FROM djmdContent
         WHERE (rb_local_deleted = 0 OR rb_local_deleted IS NULL)
           AND (FolderPath IS NOT NULL OR OrgFolderPath IS NOT NULL)",
    )?;
    let mut rows = stmt.query([])?;
    let mut selected = Vec::new();
    let mut retained = HashSet::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let path: Option<String> = row.get(1)?;
        if ids.contains(id.as_str()) {
            let kind = row.get(3)?;
            if format::origin(kind, path.as_deref(), row.get(4)?) == Origin::Local
                && kind.is_some_and(|kind| AUDIO_FILE_TYPES.contains(&kind))
                && let Some(path) = path
                && let Some(key) = path_key(&path)
                && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
                && !crate::presence::online_only(Path::new(&path))
            {
                selected.push((path, key));
            }
        } else {
            let original: Option<String> = row.get(2)?;
            retained.extend(
                path.iter()
                    .chain(original.iter())
                    .filter_map(|p| path_key(p)),
            );
        }
    }
    Ok(selected
        .into_iter()
        .filter_map(|(path, key)| retained.insert(key).then_some(path))
        .collect())
}

fn path_key(path: &str) -> Option<String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    // Be conservative about case on case-insensitive volumes.
    let resolved = crate::platform::canonicalize_clean(path).ok()?;
    Some(resolved.to_string_lossy().to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unshared_local_audio_is_eligible_for_trash() {
        let db = MasterDb {
            conn: rusqlite::Connection::open_in_memory().unwrap(),
            app_dir: ".".into(),
        };
        db.conn
            .execute_batch(
                "CREATE TABLE djmdContent (
                    ID TEXT, FolderPath TEXT, OrgFolderPath TEXT, FileType INTEGER,
                    ServiceID INTEGER, rb_local_deleted INTEGER
                );",
            )
            .unwrap();
        let shared = concat!(env!("CARGO_MANIFEST_DIR"), "/src/session/delete.rs");
        let unshared = concat!(env!("CARGO_MANIFEST_DIR"), "/src/session/../import.rs");
        let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
        for (id, path, original, file_type) in [
            ("1", shared, "", 5),
            ("2", "", shared, 5),
            ("3", unshared, "", 5),
            ("4", directory, "", 5),
            ("5", shared, "", 0),
        ] {
            db.conn
                .execute(
                    "INSERT INTO djmdContent VALUES (?1, ?2, ?3, ?4, 0, 0)",
                    rusqlite::params![id, path, original, file_type],
                )
                .unwrap();
        }
        assert_eq!(
            audio_to_trash(&db, &HashSet::from(["1", "3", "4", "5"])).unwrap(),
            [unshared]
        );
        assert_eq!(
            audio_to_trash(&db, &HashSet::from(["1", "2", "5"])).unwrap(),
            [shared]
        );
    }

    #[test]
    fn delete_tracks_invalidates_row_indices_and_playlist_cache() {
        // Regression test: deleting a track from `self.rows` used to leave raw
        // `Vec<usize>` indices in `playlist_members_cache` and `row_index_by_id`
        // pointing at shifted neighbor tracks from outside the playlist.
        let mut session = super::super::test_session_with_playlist_rows();
        let before = session.scoped_visible(
            &crate::session::collections::Scope::Playlist("pl-1".into()),
            "",
        );
        assert_eq!(before.len(), 2);
        assert_eq!(session.rows[before[0]].id, "t1");
        assert_eq!(session.rows[before[1]].id, "t2");

        // Delete t2 from the library; t3 (not in pl-1) shifts into rows[1].
        let _ = session.delete_tracks(&[("t2", "u2")], false);

        let after = session.scoped_visible(
            &crate::session::collections::Scope::Playlist("pl-1".into()),
            "",
        );
        assert_eq!(
            after.len(),
            1,
            "ghost neighbor track must not appear in playlist"
        );
        assert_eq!(session.rows[after[0]].id, "t1");
        assert_eq!(session.row_index_by_id.get("t2"), None);
        assert_eq!(session.row_index_by_id.get("t3"), Some(&1));
    }
}
