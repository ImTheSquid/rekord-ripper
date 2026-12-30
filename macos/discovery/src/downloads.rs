//! Only watch new browser downloads, never the pre-existing contents.
use crate::{
    catalog::{self, Local},
    filing::stamp,
    inbox::Inbox,
    library::{LinkedFiles, identity},
    queue::{self, Group, Key, Query},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(Default)]
pub struct Downloads {
    archives: crate::archive::Archives,
    seen: HashSet<(PathBuf, String)>,
    cache: HashMap<(PathBuf, String), Local>,
}

fn incoming(root: &Path, baseline: u64, depth: usize, paths: &mut Vec<PathBuf>) -> Result<()> {
    for e in fs::read_dir(root)? {
        let e = e?;
        if e.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let p = e.path();
        let kind = e.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        if depth == 0 {
            let m = e.metadata()?;
            let created = m
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let born = created.max(modified);
            if born < baseline {
                continue;
            }
        }
        if kind.is_dir()
            && depth < 2
            && p.extension()
                .is_none_or(|ext| ext != "download" && ext != "app" && ext != "crdownload")
        {
            incoming(&p, baseline, depth + 1, paths)?;
        } else if kind.is_file()
            && p.extension().is_some_and(|ext| {
                matches!(
                    ext.to_string_lossy().to_lowercase().as_str(),
                    "flac" | "mp3" | "m4a" | "wav" | "aif" | "aiff" | "aac"
                )
            })
        {
            paths.push(p);
        }
    }
    Ok(())
}

type Download = (PathBuf, String);

pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .with_context(|| format!("Cannot move {} to {}", from.display(), to.display()))
}

// Also check nested singles so we don't pull one track out of a mixed folder.
fn check_album(folder: &Path, tracks: &[Download]) -> Result<()> {
    ensure!(
        fs::symlink_metadata(folder)?.is_dir(),
        "Invalid album folder"
    );
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let companion = entry.file_name() == ".DS_Store"
            || path.extension().is_some_and(|ext| {
                matches!(
                    ext.to_string_lossy().to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "webp" | "gif" | "pdf" | "txt"
                )
            });
        ensure!(
            entry.file_type()?.is_file()
                && (companion || tracks.iter().any(|(src, _)| src == &path)),
            "Check mixed or unfinished album folder: {}",
            folder.display()
        );
    }
    Ok(())
}

fn move_download(db: &Inbox, home: &Path, linked: &LinkedFiles, tracks: &[Download]) -> Result<()> {
    let first = &tracks.first().context("No downloads")?.0;
    let album = tracks.len() > 1;
    let (from, root) = if album {
        (
            first.parent().context("No album folder")?,
            home.join(&crate::config::get().albums),
        )
    } else {
        (first.as_path(), home.join(&crate::config::get().singles))
    };
    ensure!(fs::symlink_metadata(&root)?.is_dir(), "Invalid destination");
    let to = root.join(from.file_name().context("No filename")?);
    let tx = db.writer()?;
    let folder = first.parent().context("No download directory")?;
    if folder != home.join(&crate::config::get().downloads) {
        check_album(folder, tracks)?;
    } else {
        ensure!(!album, "Expected an album subfolder");
    }
    for (source, signature) in tracks {
        ensure!(stamp(source)? == *signature, "Download still changing");
        ensure!(
            !linked.contains(&identity(&fs::metadata(source)?)),
            "Already linked in Rekordbox: {}",
            source.display()
        );
        let dest = if album {
            to.join(source.strip_prefix(from)?)
        } else {
            to.clone()
        };
        // Preserve the old copy history so upgrades never reprocess those sources.
        tx.execute(
            "INSERT OR REPLACE INTO copied(source,stamp,destination) VALUES(?1,?2,?3)",
            params![source.to_str(), signature, dest.to_str()],
        )?;
    }
    rename_exclusive(from, &to)?;
    if let Err(err) = tx.commit() {
        rename_exclusive(&to, from).context("Could not undo unrecorded move")?;
        return Err(err.into());
    }
    Ok(())
}

impl Downloads {
    pub fn check(&mut self, home: &Path, db: &Inbox, linked: &LinkedFiles) -> Result<usize> {
        let Some(start) = catalog::setting(db, "baseline")? else {
            return Ok(0);
        };
        let (moved, _, _) = self.check_inner(home, db, linked, start.parse()?, false)?;
        Ok(moved)
    }

    /// Explicitly scan all matching files in the configured `Browser downloads`
    /// directory regardless of the baseline timestamp, returning `(moved, summary)`.
    pub fn scan_now(
        &mut self,
        home: &Path,
        db: &Inbox,
        linked: &LinkedFiles,
    ) -> Result<(usize, String)> {
        let dir = home.join(&crate::config::get().downloads);
        if !dir.try_exists()? {
            return Ok((0, format!("Browser downloads folder not found: {}", dir.display())));
        }
        let zip_count = fs::read_dir(&dir)?
            .flatten()
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
            })
            .count();
        let (moved, audio_count, probed_count) = self.check_inner(home, db, linked, 0, true)?;
        let summary = if moved > 0 {
            format!("Scanned {} · moved {moved} file(s)", dir.display())
        } else if audio_count == 0 && zip_count == 0 {
            format!("Scanned {} · no audio or ZIP files found", dir.display())
        } else {
            format!(
                "Scanned {} · 0 matched ({audio_count} audio [{probed_count} probed], {zip_count} ZIP)",
                dir.display()
            )
        };
        Ok((moved, summary))
    }

    fn check_inner(
        &mut self,
        home: &Path,
        db: &Inbox,
        linked: &LinkedFiles,
        baseline: u64,
        immediate: bool,
    ) -> Result<(usize, usize, usize)> {
        let dir = home.join(&crate::config::get().downloads);
        if !dir.try_exists()? {
            return Ok((0, 0, 0));
        }
        let imported = self.archives.check_with_options(
            home,
            db,
            &dir,
            immediate.then_some(0),
            immediate,
        )?;
        let mut paths = vec![];
        incoming(&dir, baseline, 0, &mut paths)?;
        let audio_count = paths.len();
        let mut current = HashSet::new();
        let mut pending_dirs = HashSet::new();
        let mut pending_files = HashSet::new();
        for p in paths {
            let sig = stamp(&p)?;
            let copied =
                db.0.query_row(
                    "SELECT stamp FROM copied WHERE source=?1",
                    [p.to_str()],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            if copied.as_ref() == Some(&sig) {
                continue;
            }
            let k = (p, sig);
            if !immediate && !self.seen.contains(&k) {
                let parent = k.0.parent().unwrap();
                if parent == dir {
                    pending_files.insert(k.0.clone());
                } else {
                    pending_dirs.insert(parent.to_owned());
                }
            }
            current.insert(k);
        }
        let is_pending = |p: &Path| {
            pending_files.contains(p) || p.parent().is_some_and(|d| pending_dirs.contains(d))
        };
        self.seen = current;
        self.cache.retain(|k, _| self.seen.contains(k));
        for k in &self.seen {
            if !is_pending(&k.0)
                && !self.cache.contains_key(k)
                && let Ok(v) = Local::probe(&k.0)
            {
                self.cache.insert(k.clone(), v);
            }
        }
        let probed_count = self.cache.len();
        if self.cache.is_empty() {
            return Ok((imported, audio_count, probed_count));
        }
        // Also match against approved Bandcamp releases whose artist/title may
        // differ slightly from the SoundCloud discovery metadata.
        let bc_prices = crate::batch::prices(db)?;
        let mut approved_bc: HashMap<i64, crate::bandcamp::Release> = HashMap::new();
        for e in crate::batch::entries(db)?.into_iter().filter(|e| e.page()) {
            let Some(url) = e.pick.bc() else { continue };
            if let Some(rel) = bc_prices.get(&url) {
                approved_bc.insert(e.id(), rel.clone());
            }
        }
        let mut chosen = HashSet::new();
        for row in queue::snapshot(db)?.into_iter().filter(|r| {
            r.group == Group::Need
                && (r
                    .hint
                    .as_ref()
                    .is_none_or(|h| h.reason == "Missing")
                    || r.request
                        .as_ref()
                        .is_some_and(|req| approved_bc.contains_key(&req.item.id)))
        }) {
            let Some(r) = row.request else { continue };
            let q = Query::new(&r);
            let bc_rel = approved_bc.get(&r.item.id);
            let bc_query = bc_rel.and_then(|rel| {
                // Single-track Bandcamp query (`count = 0` so `matches_track` runs).
                (rel.count == 0).then(|| {
                    let mut bc_req = r.clone();
                    let mut meta = bc_req.meta.clone().unwrap_or_default();
                    meta.artist = rel.artist.clone();
                    meta.title = rel.title.clone();
                    meta.count = 0;
                    bc_req.custom = None;
                    bc_req.meta = Some(meta);
                    Query::new(&bc_req)
                })
            });
            let matches: Vec<_> = self
                .cache
                .iter()
                .filter(|((p, _), v)| {
                    if is_pending(p) {
                        return false;
                    }
                    let key = Key::new(v);
                    q.matches_download(&key)
                        || bc_query
                            .as_ref()
                            .is_some_and(|bq| bq.matches_download(&key))
                })
                .collect();
            if let [(key, _)] = matches.as_slice() {
                chosen.insert((*key).clone());
            }
            let album_specs: Vec<(String, String, usize)> = {
                let mut specs = Vec::new();
                if let Some(m) = r.meta.as_ref()
                    && m.count > 0
                    && !m.artist.is_empty()
                {
                    specs.push((m.artist.clone(), m.title.clone(), m.count));
                }
                if let Some(rel) = bc_rel
                    && rel.count > 0
                    && !rel.artist.is_empty()
                {
                    specs.push((rel.artist.clone(), rel.title.clone(), rel.count));
                }
                specs
            };
            for (alb_artist, alb_title, alb_count) in album_specs {
                let norm_artist = queue::norm(&alb_artist);
                let norm_title = queue::norm(&alb_title);
                let norm_folder = queue::norm(&format!("{alb_artist} - {alb_title}"));
                let albums: Vec<_> = self
                    .cache
                    .iter()
                    .filter(|((p, _), v)| {
                        let parsed_alb = (v.album.is_empty() && v.artist.is_empty())
                            .then(|| queue::parse_untagged_filename(&v.stem()))
                            .flatten();
                        let v_album = if !v.album.is_empty() {
                            queue::norm(&v.album)
                        } else {
                            parsed_alb.as_ref().map(|(_, _, a)| a.clone()).unwrap_or_default()
                        };
                        let v_artist = if !v.artist.is_empty() {
                            queue::norm(&v.artist)
                        } else {
                            parsed_alb.as_ref().map(|(a, _, _)| a.clone()).unwrap_or_default()
                        };
                        let tag_match = !v_album.is_empty()
                            && v_album == norm_title
                            && (v_artist.starts_with(&norm_artist)
                                || queue::norm(&v.album_artist) == norm_artist
                                || v.album.is_empty());
                        let folder_match = p.parent().is_some_and(|parent| {
                            parent != dir
                                && parent
                                    .file_name()
                                    .map(|n| queue::norm(&n.to_string_lossy()))
                                    .is_some_and(|fnm| fnm == norm_folder || fnm == norm_title)
                        });
                        tag_match || folder_match
                    })
                    .collect();
                if albums.len() == alb_count
                    && albums.iter().all(|(k, _)| {
                        k.0.parent() == (albums[0].0).0.parent() && !is_pending(&k.0)
                    })
                {
                    chosen.extend(albums.into_iter().map(|(k, _)| k.clone()));
                }
            }
        }
        let mut count = imported;
        let mut done = HashSet::new();
        let mut failure = None;
        for key in chosen {
            if done.contains(&key) {
                continue;
            }
            let parent = key.0.parent().unwrap();
            let entry = &self.cache[&key];
            let album = &entry.album;
            let siblings: Vec<_> = if parent != dir {
                if !album.is_empty() {
                    self.cache
                        .iter()
                        .filter(|((p, _), v)| p.parent() == Some(parent) && v.album == *album)
                        .map(|(k, _)| k.clone())
                        .collect()
                } else {
                    // Untagged WAV album subfolder: group sibling audio files in
                    // the same folder so the entire album moves together.
                    self.cache
                        .iter()
                        .filter(|((p, _), _)| p.parent() == Some(parent) && !is_pending(p))
                        .map(|(k, _)| k.clone())
                        .collect()
                }
            } else {
                Vec::new()
            };
            let tracks = if siblings.len() > 1 && parent != dir {
                siblings
            } else {
                vec![key]
            };
            match move_download(db, home, linked, &tracks) {
                Ok(()) => count += tracks.len(),
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
            done.extend(tracks);
        }
        if let Some(err) = failure {
            return Err(err);
        }
        Ok((count, audio_count, probed_count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{discovery::Meta, inbox::Link};
    use rusqlite::Connection;

    #[test]
    fn stable_browser_edits_move_once() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.0.execute("INSERT INTO settings VALUES('baseline','0')", [])?;
        let home = tempfile::tempdir()?;
        let dir = home.path().join("Downloads");
        let out = home.path().join("Documents/dj");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(&out)?;
        let mut paths = vec![];
        for (slug, artist, sc, file, tag) in [
            (
                "spoink",
                "spoink dubz",
                "Trap Queen X Hands Up In The Club",
                "Trap Queen X Hands Up In The Club 175bpm",
                false,
            ),
            (
                "ghosty",
                "Ghosty",
                "Loski - Money And Beef (Ghosty promises this is the last edit) [FREE DL]",
                "moneyandbeef (Ghosty promises this is the last edit)",
                true,
            ),
        ] {
            let mut link = Link::parse(&format!("https://soundcloud.com/{slug}/edit"))?;
            link.meta = Some(Meta {
                artist: artist.into(),
                title: sc.into(),
                seconds: 2,
                ..Default::default()
            });
            db.save(&[link])?;
            let path = dir.join(format!("{file}.mp3"));
            let mut cmd = std::process::Command::new("ffmpeg");
            cmd.args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
            ]);
            if tag {
                cmd.arg("-metadata")
                    .arg(format!("title={file}"))
                    .arg("-metadata")
                    .arg(format!("artist={artist}"));
            }
            ensure!(cmd.arg(&path).status()?.success(), "Test MP3");
            paths.push((path.clone(), stamp(&path)?));
        }
        let mut watch = Downloads::default();
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 0);
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 2);
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 0);
        for (source, sig) in paths {
            let dest = out.join(source.file_name().unwrap());
            assert!(!source.try_exists()?);
            assert_eq!(stamp(&dest)?, sig);
            let recorded: String = db.0.query_row(
                "SELECT destination FROM copied WHERE source=?1 AND stamp=?2",
                params![source.to_str(), sig],
                |r| r.get(0),
            )?;
            assert_eq!(Path::new(&recorded), dest);
        }
        Ok(())
    }

    #[test]
    fn watcher_waits_for_album_and_moves_unrequested_sibling() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.0.execute("INSERT INTO settings VALUES('baseline','0')", [])?;
        let mut link = Link::parse("https://music.apple.com/us/album/example/1?i=2")?;
        link.meta = Some(Meta {
            title: "Magpie Test One".into(),
            artist: "Fixture".into(),
            seconds: 4,
            ..Default::default()
        });
        db.save(&[link])?;
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let source = home.join("Downloads/Release");
        let dest = home.join("Documents/albums/Release");
        fs::create_dir_all(&source)?;
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::create_dir_all(home.join("Documents/dj"))?;
        let mut watch = Downloads::default();
        let linked = LinkedFiles::default();
        for title in ["Magpie Test One", "Magpie Test Two"] {
            let result = std::process::Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=4",
                    "-metadata",
                    "artist=Fixture",
                    "-metadata",
                    "album=Fixture album",
                    "-metadata",
                    &format!("title={title}"),
                ])
                .arg(source.join(format!("{title}.flac")))
                .status()?;
            assert!(result.success());
            assert_eq!(watch.check(home, &db, &linked)?, 0);
        }
        assert_eq!(watch.check(home, &db, &linked)?, 2);
        assert!(!source.exists());
        assert!(dest.join("Magpie Test One.flac").is_file());
        assert!(dest.join("Magpie Test Two.flac").is_file());
        assert_eq!(watch.check(home, &db, &linked)?, 0);
        Ok(())
    }

    #[test]
    fn album_moves_together_with_cover_or_stays_intact() -> Result<()> {
        let db = Inbox::init(Connection::open_in_memory()?)?;
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let source = home.join("Downloads/Release");
        let dest = home.join("Documents/albums/Release");
        fs::create_dir_all(&source)?;
        fs::create_dir_all(&dest)?;
        let mut tracks = vec![];
        for name in ["a.flac", "b.flac"] {
            let file = source.join(name);
            fs::write(&file, name)?;
            tracks.push((file.clone(), stamp(&file)?));
        }
        fs::write(source.join("cover.jpg"), b"cover")?;
        let linked = LinkedFiles::default();
        let attempt = || move_download(&db, home, &linked, &tracks);
        assert!(attempt().is_err()); // even an empty destination must survive
        fs::remove_dir(&dest)?;
        fs::write(source.join("unrelated.wav"), b"other")?;
        assert!(attempt().is_err());
        fs::remove_file(source.join("unrelated.wav"))?;
        let referenced = LinkedFiles::from([identity(&fs::metadata(&tracks[1].0)?)]);
        assert!(move_download(&db, home, &referenced, &tracks).is_err());
        assert_eq!(
            db.0.query_row("SELECT count(*) FROM copied", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert!(!dest.exists());
        attempt()?;
        assert!(!source.exists());
        for (file, sig) in tracks {
            assert_eq!(stamp(&dest.join(file.file_name().unwrap()))?, sig);
        }
        assert_eq!(fs::read(dest.join("cover.jpg"))?, b"cover");
        Ok(())
    }

    #[test]
    fn collision_changed_source_and_database_failure_preserve_single() -> Result<()> {
        let db = Inbox::init(Connection::open_in_memory()?)?;
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let source = home.join("Downloads/song.wav");
        let dest = home.join("Documents/dj/song.wav");
        fs::create_dir_all(source.parent().unwrap())?;
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(&source, b"song")?;
        fs::write(&dest, b"other")?;
        let song = (source.clone(), stamp(&source)?);
        let attempt = || {
            move_download(
                &db,
                home,
                &LinkedFiles::default(),
                std::slice::from_ref(&song),
            )
        };
        assert!(attempt().is_err());
        assert_eq!(fs::read(&dest)?, b"other");
        assert_eq!(fs::read(&source)?, b"song");
        assert_eq!(
            db.0.query_row("SELECT count(*) FROM copied", [], |r| r.get::<_, i64>(0))?,
            0
        );
        fs::remove_file(&dest)?;
        db.0.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON copied BEGIN SELECT RAISE(ABORT,'blocked'); END;",
        )?;
        assert!(attempt().is_err());
        assert_eq!(fs::read(&source)?, b"song");
        db.0.execute_batch("DROP TRIGGER fail")?;
        fs::write(&source, b"changed")?;
        assert!(attempt().is_err());
        assert_eq!(fs::read(&source)?, b"changed");
        assert!(!dest.exists());
        Ok(())
    }

    #[test]
    fn untagged_wav_and_bandcamp_three_part_filenames_match_downloads() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.0.execute("INSERT INTO settings VALUES('baseline','0')", [])?;
        let home = tempfile::tempdir()?;
        let dir = home.path().join("Downloads");
        let out = home.path().join("Documents/dj");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(&out)?;

        // Case 1: SoundCloud title already includes "Artist - Title" uploaded by a label,
        // downloaded as an untagged 24-bit WAV.
        let mut link1 = Link::parse("https://soundcloud.com/somelabel/he-says-she-says")?;
        link1.meta = Some(Meta {
            artist: "SomeLabel".into(),
            uploader: "SomeLabel".into(),
            title: "NVADRZ - he says, she says".into(),
            seconds: 1,
            ..Default::default()
        });
        // Case 2: Bandcamp 3-part single filename "Artist - Album - 02 Title.wav".
        let mut link2 = Link::parse("https://soundcloud.com/nvadrz/track-two")?;
        link2.meta = Some(Meta {
            artist: "NVADRZ".into(),
            title: "Track Two".into(),
            seconds: 1,
            ..Default::default()
        });
        db.save(&[link1, link2])?;

        for name in [
            "NVADRZ - he says, she says.wav",
            "NVADRZ - Big EP - 02 Track Two.wav",
        ] {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-c:a",
                    "pcm_s24le",
                ])
                .arg(dir.join(name))
                .status()?;
            assert!(status.success());
        }

        let mut watch = Downloads::default();
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 0);
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 2);
        assert!(out.join("NVADRZ - he says, she says.wav").is_file());
        assert!(out.join("NVADRZ - Big EP - 02 Track Two.wav").is_file());
        Ok(())
    }

    #[test]
    fn unzipped_wav_album_subfolder_moves_together_to_albums() -> Result<()> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.0.execute("INSERT INTO settings VALUES('baseline','0')", [])?;
        let mut link = Link::parse("https://soundcloud.com/nvadrz/he-says-she-says")?;
        link.meta = Some(Meta {
            artist: "NVADRZ".into(),
            title: "he says, she says".into(),
            seconds: 1,
            ..Default::default()
        });
        db.save(&[link])?;
        let home = tempfile::tempdir()?;
        let alb_dir = home.path().join("Downloads/Various Artists - Big Compilation");
        let albums_out = home.path().join("Documents/albums/Various Artists - Big Compilation");
        fs::create_dir_all(&alb_dir)?;
        fs::create_dir_all(home.path().join("Documents/albums"))?;
        fs::create_dir_all(home.path().join("Documents/dj"))?;
        for name in [
            "NVADRZ - he says, she says.wav",
            "Other Artist - Sibling Track.wav",
        ] {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-c:a",
                    "pcm_s24le",
                ])
                .arg(alb_dir.join(name))
                .status()?;
            assert!(status.success());
        }
        let mut watch = Downloads::default();
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 0);
        assert_eq!(watch.check(home.path(), &db, &LinkedFiles::default())?, 2);
        assert!(!alb_dir.exists());
        assert!(albums_out.join("NVADRZ - he says, she says.wav").is_file());
        assert!(albums_out.join("Other Artist - Sibling Track.wav").is_file());
        Ok(())
    }
}
