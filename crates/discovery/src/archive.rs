//! Never unpack arbitrary Downloads. Require a newly approved Bandcamp
//! album, an exact archive name and a complete, consistently tagged release.
use crate::{
    acquire,
    bandcamp::Release,
    batch,
    catalog::{self, Local},
    filing::stamp,
    inbox::Inbox,
    queue::norm,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(Default)]
pub struct Archives {
    seen: HashSet<(PathBuf, String)>,
    failed: HashSet<(PathBuf, String, i64)>,
}

/// Strip a trailing browser duplicate suffix like `" (1)"` from a ZIP stem.
fn strip_copy_suffix(stem: &str) -> &str {
    let trimmed = stem.trim_end();
    if let Some(open) = trimmed.rfind(" (")
        && trimmed.ends_with(')')
    {
        let digits = &trimmed[open + 2..trimmed.len() - 1];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return &trimmed[..open];
        }
    }
    trimmed
}

impl Archives {
    #[cfg(test)]
    pub fn check(&mut self, home: &Path, db: &Inbox, dir: &Path) -> Result<usize> {
        self.check_with_options(home, db, dir, None, false)
    }

    pub fn check_with_options(
        &mut self,
        home: &Path,
        db: &Inbox,
        dir: &Path,
        baseline_override: Option<i64>,
        immediate: bool,
    ) -> Result<usize> {
        if immediate {
            self.failed.clear();
        }
        if !db.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM batch WHERE state IN ('opened','browser'))",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(0);
        }
        let baseline = match baseline_override {
            Some(v) => v,
            None => catalog::setting(db, "baseline")?
                .map(|v| v.parse::<i64>())
                .transpose()?
                .unwrap_or(0),
        };
        let prices = batch::prices(db)?;
        let mut wanted = vec![];
        for e in batch::entries(db)?.into_iter().filter(|e| e.page()) {
            let Some(url) = e
                .pick
                .bc()
                .filter(|s| s.contains("/album/") || s.contains("/track/"))
            else {
                continue;
            };
            let is_album = url.contains("/album/");
            let release = prices.get(&url).cloned().or_else(|| {
                let m = e.req.meta.as_ref()?;
                if crate::bandcamp::canonical(&e.req.item.url).as_ref() != Some(&url) {
                    return None;
                }
                Some(Release {
                    title: m.title.clone(),
                    artist: m.artist.clone(),
                    count: m.count,
                    ..Default::default()
                })
            });
            let Some(r) = release else { continue };
            if (is_album && r.count == 0) || norm(&r.artist).is_empty() || norm(&r.title).is_empty()
            {
                continue;
            }
            wanted.push((e.id(), baseline, r, url, is_album));
        }
        if wanted.is_empty() {
            return Ok(0);
        }
        let mut now = HashSet::new();
        let mut imported = 0;
        for f in fs::read_dir(dir)? {
            let f = f?;
            let path = f.path();
            if !path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("zip"))
                || f.file_name().as_encoded_bytes().starts_with(b".")
                || !f.file_type()?.is_file()
            {
                continue;
            }
            let raw_stem = path.file_stem().unwrap().to_string_lossy();
            let name = norm(strip_copy_suffix(&raw_stem));
            let md = f.metadata()?;
            let created = md
                .created()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let modified = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let born = created.max(modified);
            let matches = wanted
                .iter()
                .filter(|(_, since, r, _, _)| {
                    let artist_norm = norm(&r.artist);
                    let title_norm = norm(&r.title);
                    born as i64 >= *since
                        && (name == norm(&format!("{} - {}", r.artist, r.title))
                            || (title_norm.starts_with(&artist_norm) && name == title_norm))
                })
                .collect::<Vec<_>>();
            let [(id, _, release, url, is_album)] = matches.as_slice() else {
                continue;
            };
            let is_album = *is_album;
            let key = (path.clone(), stamp(&path)?);
            now.insert(key.clone());
            let failed = (key.0.clone(), key.1.clone(), *id);
            let copied =
                db.0.query_row(
                    "SELECT stamp FROM copied WHERE source=?1",
                    [path.to_str()],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if (!immediate && !self.seen.contains(&key))
                || self.failed.contains(&failed)
                || copied
                    .as_deref()
                    .is_some_and(|old| crate::platform::file_stamp_matches(old, &key.1))
            {
                continue;
            }
            let result = (|| -> Result<usize> {
                let root = if is_album {
                    home.join(&crate::config::get().albums)
                } else {
                    home.join(&crate::config::get().singles)
                };
                ensure!(
                    fs::symlink_metadata(&root)?.is_dir(),
                    if is_album {
                        "Check your albums folder"
                    } else {
                        "Check your singles folder"
                    }
                );
                let stage = tempfile::Builder::new()
                    .prefix(".magpie-")
                    .tempdir_in(&root)?;
                let (manifest, single_audio) = unpack(&path, stage.path(), release, is_album)?;
                ensure!(stamp(&path)? == key.1, "ZIP is still changing");
                let tx = db.writer()?;
                ensure!(
                    batch::entries(db)?
                        .iter()
                        .any(|e| e.id() == *id && e.page() && e.pick.key() == *url),
                    "Selection changed"
                );
                let (src_to_move, dest, count) = if is_album {
                    let raw_stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .context("Invalid album name")?;
                    let dest = crate::platform::safe_join_dir(&root, raw_stem)
                        .context("Invalid album name")?;
                    ensure!(!dest.try_exists()?, "Album folder already exists");
                    let album = norm(&release.title);
                    ensure!(
                        !catalog::inventory(db)?
                            .iter()
                            .any(|v| norm(&v.file.album) == album
                                && (norm(&v.file.artist) == norm(&release.artist)
                                    || norm(&v.file.album_artist) == norm(&release.artist))),
                        "Possible duplicate album · check your library"
                    );
                    (stage.path().to_path_buf(), dest, release.count)
                } else {
                    let audio_path = single_audio.context("Missing track in single ZIP")?;
                    let dest = root.join(audio_path.file_name().context("Invalid track name")?);
                    ensure!(!dest.try_exists()?, "Track file already exists");
                    (audio_path, dest, 1)
                };
                tx.execute(
                    "INSERT OR REPLACE INTO copied(source,stamp,destination) VALUES(?1,?2,?3)",
                    params![path.to_str(), key.1, dest.to_str()],
                )?;
                // Only newly published, fully preserved ZIPs are eligible.
                // Existing copied rows do not imply permission to trash anything.
                tx.execute(
                    "DELETE FROM pending_zip_cleanup WHERE source=?1",
                    [path.to_str()],
                )?;
                let cleanup_manifest = if is_album {
                    manifest
                } else {
                    // Single-track ZIP only moves the audio file to Singles; keep
                    // the ZIP if it also contained artwork/extras.
                    manifest.filter(|m| m.extras.is_empty())
                };
                if let Some(files) = cleanup_manifest {
                    tx.execute(
                        "INSERT INTO pending_zip_cleanup(source,stamp,files) VALUES(?1,?2,?3)",
                        params![path.to_str(), key.1, serde_json::to_string(&files)?],
                    )?;
                } else {
                    tx.execute("UPDATE batch SET note='ZIP kept in Downloads · contains additional files' WHERE id=?1",[id])?;
                }
                crate::platform::rename_exclusive(&src_to_move, &dest)?;
                tx.commit()?;
                Ok(count)
            })();
            match result {
                Ok(n) => imported += n,
                Err(err) => {
                    self.failed.insert(failed);
                    db.0.execute(
                        "UPDATE batch SET note=?2 WHERE id=?1 AND state IN ('browser','opened')",
                        params![id, format!("Check ZIP manually · {err}")],
                    )?;
                }
            }
        }
        self.seen = now;
        Ok(imported)
    }
}

// File identity and modification time survive the atomic directory rename.
// Store stamps rather than ZIP path spellings, which can change on macOS.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Manifest {
    audio: HashSet<String>,
    extras: HashSet<String>,
}

fn unpack(
    zip: &Path,
    stage: &Path,
    release: &Release,
    is_album: bool,
) -> Result<(Option<Manifest>, Option<PathBuf>)> {
    use zip::ZipArchive;
    const MAX: u64 = 4 * 1024 * 1024 * 1024;
    let file = fs::File::open(zip)?;
    ensure!(file.metadata()?.len() <= MAX, "Archive over 4 GiB");
    let mut archive = ZipArchive::new(file)?;
    ensure!(archive.len() <= 512, "Too many files");
    let mut remaining = MAX;
    let mut tracks = HashSet::new();
    let mut single_audio = None;
    let mut manifest = Manifest::default();
    let mut complete = true;
    for i in 0..archive.len() {
        let mut f = archive.by_index(i)?;
        let enclosed = f.enclosed_name().context("Unsafe ZIP path")?;
        ensure!(
            !f.is_symlink() && !f.name().contains('\\') && !f.name().split('/').any(|p| p == ".."),
            "Unsafe ZIP entry"
        );
        if f.is_dir() {
            continue;
        }
        if !f.is_file()
            || enclosed
                .iter()
                .any(|s| s.as_encoded_bytes().starts_with(b".") || s == "__MACOSX")
        {
            complete = false;
            continue;
        }
        let ext = enclosed
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let audio = matches!(
            ext.as_str(),
            "flac" | "wav" | "mp3" | "aif" | "aiff" | "m4a" | "aac"
        );
        if !audio
            && !matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "png" | "webp" | "gif" | "pdf" | "txt"
            )
        {
            complete = false;
            continue;
        }
        let size = f.size();
        ensure!(
            size <= remaining && size <= 1024 * 1024 * 1024,
            "ZIP extraction limit"
        );
        remaining -= size;
        let raw_name = enclosed
            .file_name()
            .and_then(|s| s.to_str())
            .context("Missing track name")?;
        let path =
            crate::platform::safe_join_file(stage, raw_name).context("Invalid track name")?;
        let mut dest = fs::File::create_new(&path)?;
        ensure!(
            std::io::copy(&mut (&mut f).take(size + 1), &mut dest)? == size,
            "ZIP size mismatch"
        );
        dest.sync_all()?;
        drop(dest);
        if !audio {
            manifest.extras.insert(stamp(&path)?);
            continue;
        }
        manifest.audio.insert(stamp(&path)?);
        let format = match ext.as_str() {
            "flac" => "FLAC",
            "wav" => "WAV",
            "aiff" | "aif" => "AIFF",
            "mp3" => "MP3-320",
            _ => "",
        };
        acquire::verify(
            &path,
            &acquire::Selection {
                album: None,
                backups: vec![],
                target: String::new(),
                duration: 0,
                format: format.into(),
            },
        )?;
        let track = Local::probe(&path)?;
        // Bandcamp WAV files carry no embedded tags; fall back to Bandcamp's
        // canonical filename pattern (`Artist - Album - 01 Title` or `Artist - Title`).
        let untagged = track.title.is_empty() && track.artist.is_empty();
        let mut track_artist = norm(&track.artist);
        let track_album_artist = norm(&track.album_artist);
        let mut track_album = norm(&track.album);
        let mut track_title = norm(&track.title);
        if untagged
            && let Some((fa, ft, falb)) = crate::queue::parse_untagged_filename(&track.stem())
        {
            track_artist = fa;
            track_title = ft;
            if track_album.is_empty() {
                track_album = falb;
            }
        }
        let rel_artist = norm(&release.artist);
        let rel_title = norm(&release.title);
        if is_album {
            let in_tracklist = !release.tracks.is_empty()
                && release
                    .tracks
                    .iter()
                    .any(|t| norm(t) == track_title || norm(t) == norm(&track.stem()));
            let album_ok = track_album == rel_title
                || (untagged
                    && track_album.is_empty()
                    && (release.tracks.is_empty() || in_tracklist));
            let artist_ok = track_artist == rel_artist
                || track_album_artist == rel_artist
                || (untagged && (track_album == rel_title || in_tracklist));
            ensure!(
                album_ok && artist_ok && !track_title.is_empty() && tracks.insert(track_title),
                "Ambiguous album tags"
            );
        } else {
            let stem_norm = norm(&track.stem());
            let title_ok = track_title == rel_title
                || stem_norm == rel_title
                || stem_norm == norm(&format!("{} - {}", release.artist, release.title));
            let artist_ok = track_artist.is_empty()
                || track_artist == rel_artist
                || track_album_artist == rel_artist;
            ensure!(
                title_ok
                    && artist_ok
                    && tracks.insert(if track_title.is_empty() {
                        stem_norm
                    } else {
                        track_title
                    }),
                "Ambiguous track tags"
            );
            single_audio = Some(path);
        }
    }
    let expected_count = if is_album { release.count } else { 1 };
    ensure!(
        tracks.len() == expected_count && !tracks.is_empty(),
        "Unexpected track count"
    );
    Ok((complete.then_some(manifest), single_audio))
}

/// Called only after a successful live inventory scan, including on restart.
/// A changed or missing source revokes this cleanup. Never fall back to unlink.
pub fn cleanup(home: &Path, db: &Inbox) -> Result<usize> {
    cleanup_with(home, db, crate::platform::move_to_trash)
}

fn cleanup_with(
    home: &Path,
    db: &Inbox,
    mut trash: impl FnMut(&Path) -> Result<()>,
) -> Result<usize> {
    let pending =
        db.0.prepare(
            "SELECT p.source,p.stamp,c.destination,p.files FROM pending_zip_cleanup p
         JOIN copied c ON c.source=p.source AND c.stamp=p.stamp",
        )?
        .query_map([], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                r.get::<_, String>(1)?,
                PathBuf::from(r.get::<_, String>(2)?),
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if pending.is_empty() {
        return Ok(0);
    }
    let downloads = home.join(&crate::config::get().downloads);
    let albums = home.join(&crate::config::get().albums);
    let singles = home.join(&crate::config::get().singles);
    ensure!(
        fs::symlink_metadata(&downloads)?.is_dir() && fs::symlink_metadata(&albums)?.is_dir(),
        "Check Downloads and albums before ZIP cleanup"
    );
    let mut count = 0;
    let mut filed = db.0.prepare(
        "SELECT EXISTS(SELECT 1 FROM inventory
        WHERE path=?1 AND stamp=?2 AND active=1 AND json_extract(info,'$.filed')=1)",
    )?;
    for (source, expected, dest, raw) in pending {
        // Leave work belonging to an earlier folder configuration untouched.
        let in_albums = dest.parent() == Some(albums.as_path());
        let in_singles = dest.parent() == Some(singles.as_path());
        if source.parent() != Some(downloads.as_path()) || (!in_albums && !in_singles) {
            continue;
        }
        ensure!(
            source
                .extension()
                .is_some_and(|v| v.eq_ignore_ascii_case("zip"))
                && (!in_albums || dest.file_name() == source.file_stem()),
            "Unexpected ZIP cleanup path"
        );
        let forget = || {
            db.0.execute(
                "DELETE FROM pending_zip_cleanup WHERE source=?1 AND stamp=?2",
                params![source.to_str(), expected],
            )
        };
        if !source.try_exists()? || stamp(&source).ok().as_ref() != Some(&expected) {
            forget()?;
            continue;
        }
        let mut manifest: Manifest = serde_json::from_str(&raw)?;
        if manifest.audio.is_empty() {
            continue;
        }
        if in_albums {
            if !fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            for entry in fs::read_dir(&dest)? {
                let path = entry?.path();
                let Ok(sig) = stamp(&path) else { continue };
                if manifest.audio.contains(&sig)
                    && filed.query_row(params![path.to_str(), sig], |r| r.get::<_, bool>(0))?
                {
                    manifest.audio.remove(&sig);
                }
                manifest.extras.remove(&sig);
            }
        } else {
            if !fs::symlink_metadata(&dest).is_ok_and(|m| m.is_file()) {
                continue;
            }
            if let Ok(sig) = stamp(&dest)
                && manifest.audio.contains(&sig)
                && filed.query_row(params![dest.to_str(), sig], |r| r.get::<_, bool>(0))?
            {
                manifest.audio.remove(&sig);
            }
        }
        if manifest.audio.is_empty() && manifest.extras.is_empty() && stamp(&source)? == expected {
            trash(&source)?;
            forget()?;
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{discovery::Meta, inbox::Link};
    use std::{io::Write, process::Command};
    use zip::{ZipWriter, write::SimpleFileOptions};
    #[test]
    fn reject_traversal_and_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let zip = tmp.path().join("x.zip");
        for link in [false, true] {
            let mut z = ZipWriter::new(fs::File::create(&zip)?);
            if link {
                z.add_symlink("link.flac", "../escape", SimpleFileOptions::default())?;
            } else {
                z.start_file("../escape.flac", SimpleFileOptions::default())?;
            }
            z.finish()?;
            assert!(unpack(&zip, tmp.path(), &Release::default(), true).is_err());
            assert!(!tmp.path().join("link.flac").exists());
        }
        Ok(())
    }
    #[test]
    fn only_publish_stable_complete_approved_albums_once() -> Result<()> {
        let mut db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
        let mut link = Link::parse("https://dj.bandcamp.com/album/release")?;
        link.meta = Some(Meta {
            title: "Release".into(),
            artist: "Artist".into(),
            count: 2,
            ..Default::default()
        });
        db.save(&[link])?;
        let home = tempfile::tempdir()?;
        let dir = home.path().join("Downloads");
        let out = home
            .path()
            .join("Documents")
            .join("albums")
            .join("Artist - Release");
        fs::create_dir_all(out.parent().unwrap())?;
        fs::create_dir(&dir)?;
        let mut watch = Archives::default();
        let zip = dir.join("Artist - Release.zip");
        batch::Plan::new(&batch::entries(&db)?, &batch::Prices::new()).approve(&db, false)?;
        let mut z = ZipWriter::new(fs::File::create(&zip)?);
        for i in 1..=2 {
            let p = home.path().join(format!("{i}.flac"));
            let ok = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-metadata",
                    "artist=Guest",
                    "-metadata",
                    "album_artist=Artist",
                    "-metadata",
                    "album=Release",
                    "-metadata",
                    &format!("title=Test {i}"),
                ])
                .arg(&p)
                .status()?;
            ensure!(ok.success(), "ffmpeg failed");
            z.start_file(format!("{i}.flac"), SimpleFileOptions::default())?;
            z.write_all(&fs::read(p)?)?;
        }
        for extra in ["booklet.pdf", "cover.jpg", "notes.txt"] {
            z.start_file(extra, SimpleFileOptions::default())?;
            z.write_all(extra.as_bytes())?;
        }
        z.finish()?;
        assert_eq!(watch.check(home.path(), &db, &dir)?, 0);
        assert!(!out.exists());
        assert_eq!(watch.check(home.path(), &db, &dir)?, 2);
        assert!(zip.exists());
        assert_eq!(fs::read_dir(&out)?.count(), 5);
        for extra in ["booklet.pdf", "cover.jpg", "notes.txt"] {
            assert_eq!(fs::read_to_string(out.join(extra))?, extra);
        }
        assert_eq!(watch.check(home.path(), &db, &dir)?, 0);
        let must_keep = || cleanup_with(home.path(), &db, |_| panic!("trashed too soon"));
        // An incomplete album, an unfiled track or a missing extra blocks cleanup.
        for i in 1..=2 {
            assert_eq!(must_keep()?, 0);
            let song = out.join(format!("{i}.flac"));
            db.0.execute(
                "INSERT INTO inventory(path,stamp,info,decision) VALUES(?1,?2,?3,'complete')",
                params![
                    song.to_str(),
                    stamp(&song)?,
                    serde_json::json!({"filed":i==1}).to_string()
                ],
            )?;
        }
        assert_eq!(must_keep()?, 0);
        db.0.execute("UPDATE inventory SET info=?1", [r#"{"filed":true}"#])?;
        let missing = home.path().join("cover.jpg");
        fs::rename(out.join("cover.jpg"), &missing)?;
        assert_eq!(must_keep()?, 0);
        fs::rename(&missing, out.join("cover.jpg"))?;
        let pending: String =
            db.0.query_row("SELECT files FROM pending_zip_cleanup", [], |r| r.get(0))?;
        assert!(cleanup_with(home.path(), &db, |_| anyhow::bail!("Trash unavailable")).is_err());
        assert!(zip.is_file());
        let trash = home.path().join("trash.zip");
        assert_eq!(
            cleanup_with(home.path(), &db, |src| {
                assert_eq!(src, zip);
                fs::rename(src, &trash)?;
                Ok(())
            })?,
            1
        );
        assert!(trash.is_file() && !zip.exists());
        fs::rename(&trash, &zip)?;
        assert_eq!(must_keep()?, 0); // restored by user
        db.0.execute(
            "INSERT INTO pending_zip_cleanup(source,stamp,files) VALUES(?1,?2,?3)",
            params![zip.to_str(), stamp(&zip)?, pending],
        )?;
        fs::write(&zip, b"replacement")?;
        assert_eq!(must_keep()?, 0);
        assert_eq!(
            db.0.query_row("SELECT count(*) FROM pending_zip_cleanup", [], |r| r
                .get::<_, u32>(0))?,
            0
        );
        Ok(())
    }
    #[test]
    fn unsupported_extras_keep_the_archive() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let zip = tmp.path().join("release.zip");
        let file = tmp.path().join("source.flac");
        ensure!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-metadata",
                    "artist=DJ",
                    "-metadata",
                    "title=Track",
                    "-metadata",
                    "album=Album"
                ])
                .arg(&file)
                .status()?
                .success(),
            "fixture"
        );
        let mut z = ZipWriter::new(fs::File::create(&zip)?);
        z.start_file("track.flac", SimpleFileOptions::default())?;
        z.write_all(&fs::read(&file)?)?;
        z.start_file("bonus.bin", SimpleFileOptions::default())?;
        z.write_all(b"unrecognized")?;
        z.finish()?;
        let release = Release {
            title: "Album".into(),
            artist: "DJ".into(),
            count: 1,
            ..Default::default()
        };
        assert!(unpack(&zip, tmp.path(), &release, true)?.0.is_none());
        assert!(tmp.path().join("track.flac").is_file());
        assert!(zip.is_file() && !tmp.path().join("bonus.bin").exists());
        Ok(())
    }

    #[test]
    fn bandcamp_single_track_wav_zip_unpacks_to_singles() -> Result<()> {
        let mut db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
        db.0.execute("INSERT INTO settings VALUES('baseline','0')", [])?;
        let mut link = Link::parse("https://nvadrz.bandcamp.com/track/he-says-she-says")?;
        link.meta = Some(Meta {
            title: "he says, she says".into(),
            artist: "NVADRZ".into(),
            seconds: 1,
            ..Default::default()
        });
        db.save(&[link])?;
        batch::Plan::new(&batch::entries(&db)?, &batch::Prices::new()).approve(&db, false)?;
        let home = tempfile::tempdir()?;
        let dir = home.path().join("Downloads");
        let singles = home.path().join("Documents/dj");
        let albums = home.path().join("Documents/albums");
        fs::create_dir_all(&dir)?;
        fs::create_dir_all(&singles)?;
        fs::create_dir_all(&albums)?;
        let wav = home.path().join("NVADRZ - he says, she says.wav");
        ensure!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-c:a",
                    "pcm_s24le"
                ])
                .arg(&wav)
                .status()?
                .success(),
            "wav fixture"
        );
        let zip = dir.join("NVADRZ - he says, she says.zip");
        let mut z = ZipWriter::new(fs::File::create(&zip)?);
        z.start_file(
            "NVADRZ - he says, she says.wav",
            SimpleFileOptions::default(),
        )?;
        z.write_all(&fs::read(&wav)?)?;
        z.finish()?;
        let mut archives = Archives::default();
        assert_eq!(archives.check(home.path(), &db, &dir)?, 0);
        assert_eq!(archives.check(home.path(), &db, &dir)?, 1);
        assert!(singles.join("NVADRZ - he says, she says.wav").is_file());
        Ok(())
    }

    #[test]
    fn unpack_sanitizes_windows_unsafe_entry_names() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let zip = tmp.path().join("release.zip");
        let file = tmp.path().join("source.flac");
        ensure!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1",
                    "-metadata",
                    "artist=Zoey808",
                    "-metadata",
                    "title=OSCILLATOR",
                    "-metadata",
                    "album=WHOISZOEY?"
                ])
                .arg(&file)
                .status()?
                .success(),
            "fixture"
        );
        let mut z = ZipWriter::new(fs::File::create(&zip)?);
        z.start_file(
            "Zoey808 - WHOISZOEY? - 01 OSCILLATOR.flac",
            SimpleFileOptions::default(),
        )?;
        z.write_all(&fs::read(&file)?)?;
        z.finish()?;
        let release = Release {
            title: "WHOISZOEY?".into(),
            artist: "Zoey808".into(),
            count: 1,
            ..Default::default()
        };
        let stage = tmp.path().join("stage");
        fs::create_dir_all(&stage)?;
        let (manifest, _) = unpack(&zip, &stage, &release, true)?;
        assert!(manifest.is_some());
        assert!(
            stage
                .join("Zoey808 - WHOISZOEY_ - 01 OSCILLATOR.flac")
                .is_file()
        );
        Ok(())
    }
}
