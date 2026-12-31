//! Freeze one peer's folder at review time. Only the complete, verified
//! directory becomes visible to the library watcher.
use crate::{
    acquire::{Selection, peer_file, verified_tags},
    downloads::rename_exclusive,
    filing::stamp,
    offers::Choice,
    platform::{safe_join_dir, safe_join_file, sanitize_dir_name, sanitize_file_name},
    sources::plain,
};
use anyhow::{Context, Result, ensure};
use rekord_ripper::acquire::soulseek::api::PeerDirectory;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub target: String,
    pub name: String,
    pub seconds: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub folder: String,
    pub tracks: Vec<Track>,
}

fn safe(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 240
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
}

fn source(target: &str) -> Result<(&str, &str, &str)> {
    let (user, path) = peer_file(target).context("Select a Soulseek track")?;
    let (dir, leaf) = path.rsplit_once(['\\', '/']).context("No album folder")?;
    ensure!(
        !dir.is_empty()
            && !leaf.is_empty()
            && !dir.split(['\\', '/']).any(|s| s == ".." || s == "."),
        "Invalid peer folder"
    );
    Ok((user, dir, leaf))
}

pub fn lookup(track: Choice) -> Result<Choice> {
    let selection = track.fetch.as_ref().context("Select a Soulseek track")?;
    let (user, dir, _) = source(&selection.target)?;
    let listing = crate::remote::directory(user, dir)?;
    release(selection, listing)
}

fn release(selection: &Selection, listing: PeerDirectory) -> Result<Choice> {
    let (user, dir, leaf) = source(&selection.target)?;
    ensure!(
        listing.name.is_empty() || listing.name == dir,
        "Peer returned another folder"
    );
    let path = peer_file(&selection.target).unwrap().1;
    let prefix = &path[..path.len() - leaf.len()];
    let mut tracks = vec![];
    for f in listing.files {
        let name = f.filename.strip_prefix(prefix).unwrap_or(&f.filename);
        let ext = name
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(
            ext.as_str(),
            "jpg"
                | "jpeg"
                | "png"
                | "webp"
                | "gif"
                | "pdf"
                | "txt"
                | "log"
                | "cue"
                | "m3u"
                | "m3u8"
                | "nfo"
                | "sfv"
                | "md5"
        ) {
            continue;
        }
        let format = match ext.as_str() {
            "flac" => "FLAC",
            "wav" => "WAV",
            "aiff" | "aif" => "AIFF",
            "mp3" if f.bit_rate == Some(320) && !f.is_variable_bit_rate.unwrap_or(false) => {
                "MP3-320"
            }
            _ => anyhow::bail!("Mixed or unsupported folder · try another offer"),
        };
        ensure!(
            format == selection.format && !f.is_locked && f.size > 0,
            "Locked, empty or mixed-format tracks · try another offer"
        );
        let target = if name == leaf {
            ensure!(
                selection
                    .target
                    .starts_with(&format!("soulseek:{}:", f.size)),
                "Selected track changed · refresh offers"
            );
            selection.target.clone()
        } else {
            format!(
                "soulseek:{}:{}:{user}:{prefix}{name}",
                f.size,
                f.bit_rate.unwrap_or(0)
            )
        };
        tracks.push(Track {
            target,
            name: name.into(),
            seconds: f.length.unwrap_or(0).max(0),
        });
    }
    tracks.sort_by_cached_key(|t| t.name.to_lowercase());
    let folder = dir.rsplit(['\\', '/']).next().unwrap_or_default();
    let album = Album {
        folder: folder.into(),
        tracks,
    };
    album.validate(&selection.target)?;
    let label = format!(
        "{} · {} tracks · {}",
        plain(folder),
        album.tracks.len(),
        selection.format
    );
    Ok(Choice {
        source: "Slsk album".into(),
        label,
        detail: plain(&format!("{user} · {dir}")),
        url: None,
        fetch: Some(Selection {
            album: Some(album),
            backups: vec![],
            ..selection.clone()
        }),
    })
}

impl Album {
    fn validate(&self, selected: &str) -> Result<()> {
        let (user, dir, _) = source(selected)?;
        ensure!(
            safe(&self.folder)
                && Some(self.folder.as_str()) == dir.rsplit(['\\', '/']).next()
                && sanitize_dir_name(&self.folder).is_some(),
            "Unsafe album name"
        );
        ensure!(
            self.tracks.len() >= 2,
            "Only one track in this folder · choose another offer"
        );
        let mut seen = HashSet::new();
        let mut seen_local = HashSet::new();
        for t in &self.tracks {
            let Some(local) = sanitize_file_name(&t.name) else {
                anyhow::bail!("Unexpected or duplicate track name");
            };
            ensure!(
                safe(&t.name)
                    && seen.insert(t.name.to_lowercase())
                    && seen_local.insert(local.to_lowercase())
                    && source(&t.target)? == (user, dir, t.name.as_str()),
                "Unexpected or duplicate track name"
            );
        }
        ensure!(
            self.tracks.iter().any(|t| t.target == selected),
            "Selected recording missing · refresh offers"
        );
        Ok(())
    }
    pub fn summary(&self, format: &str) -> String {
        let bytes: u128 = self
            .tracks
            .iter()
            .filter_map(|t| t.target.split(':').nth(1)?.parse::<u64>().ok())
            .map(u128::from)
            .sum();
        let mut summary = format!(
            "{} tracks · {format} · {:.1} MiB",
            self.tracks.len(),
            bytes as f64 / 1_048_576.0
        );
        if let Some(seconds) = self.tracks.iter().try_fold(0i64, |n, t| {
            n.checked_add(t.seconds).filter(|_| t.seconds > 0)
        }) {
            summary.push_str(&format!(" · {}", crate::shop::length(seconds)));
        }
        summary
    }
    fn progress(&self, n: usize) -> String {
        format!(
            "Track {}/{} · {}",
            n + 1,
            self.tracks.len(),
            plain(&self.tracks[n].name)
        )
    }
}

pub struct Run {
    pub stage: PathBuf,
    pub dest: PathBuf,
    pub anchor: PathBuf,
    pub album: Album,
    format: String,
    stamps: Vec<String>,
    title: Option<String>,
    positions: HashSet<usize>,
}

impl Run {
    pub fn open(home: &Path, review: &Path, s: &Selection, album: Album) -> Result<Self> {
        album.validate(&s.target)?;
        let root = home.join(&crate::config::get().albums);
        ensure!(
            fs::symlink_metadata(&root)?.is_dir(),
            "Check your albums folder"
        );
        let dest = safe_join_dir(&root, &album.folder).context("Unsafe album name")?;
        ensure!(
            !dest.try_exists()?,
            "Album folder already exists · {}",
            dest.display()
        );
        let id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, &serde_json::to_vec(&album)?);
        let stage = review.join(format!("album-{id}"));
        fs::create_dir_all(&stage)?;
        ensure!(
            fs::symlink_metadata(&stage)?.is_dir(),
            "Invalid staging folder"
        );
        let anchor = safe_join_file(&dest, source(&s.target)?.2).context("Unsafe track name")?;
        let mut run = Self {
            stage,
            dest,
            anchor,
            album,
            format: s.format.clone(),
            stamps: vec![],
            title: None,
            positions: HashSet::new(),
        };
        // Previously verified tracks survive pause, quit, failed transfers and retries.
        while let Some(track) = run.current() {
            let path = safe_join_file(&run.stage, &track.name).context("Unsafe track name")?;
            if !path.try_exists()? {
                break;
            }
            let sig = stamp(&path)?;
            run.check_track(&path)?;
            run.stamps.push(sig);
        }
        run.check_stage()?;
        Ok(run)
    }

    fn check_track(&mut self, file: &Path) -> Result<()> {
        let tags = verified_tags(file, &self.selection().context("Missing album track")?)?;
        self.check_tags(&tags)
    }

    fn check_tags(&mut self, tags: &serde_json::Value) -> Result<()> {
        let tag = |key: &str| {
            tags.as_object()
                .and_then(|fields| fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
                .and_then(|(_, v)| v.as_str())
                .unwrap_or("")
                .trim()
        };
        let number = |s: &str| s.parse::<usize>().ok().filter(|n| *n > 0);
        let (pos, total) = tag("track").split_once('/').unwrap_or((tag("track"), ""));
        let (disc, discs) = tag("disc").split_once('/').unwrap_or((tag("disc"), ""));
        ensure!(
            [disc, discs, tag("disctotal"), tag("totaldiscs")]
                .into_iter()
                .filter_map(number)
                .all(|n| n == 1),
            "Multi-disc release · check the full set manually"
        );
        for count in [total, tag("totaltracks"), tag("tracktotal")]
            .into_iter()
            .filter_map(number)
        {
            ensure!(
                count == self.album.tracks.len(),
                "Tags indicate {count} tracks, folder contains {}",
                self.album.tracks.len()
            );
        }
        if let Some(n) = number(pos) {
            ensure!(
                n <= self.album.tracks.len() && self.positions.insert(n),
                "Duplicate or out-of-range track number {n}"
            );
        }
        let title = tag("album");
        if !title.is_empty() {
            let normalized = crate::queue::norm(title);
            let prior = self.title.get_or_insert_with(|| normalized.clone());
            ensure!(
                *prior == normalized,
                "Conflicting album tags · check the folder manually"
            );
            // Prefer a readable artist and release title over the peer's catalog codes.
            if self.stamps.is_empty()
                && let Some(artist) = [tag("album_artist"), tag("albumartist")]
                    .into_iter()
                    .find(|v| !v.is_empty())
                && let Some(folder) = sanitize_dir_name(&format!("{artist} - {title}"))
            {
                let mut candidate = self.dest.clone();
                candidate.set_file_name(folder);
                ensure!(
                    !candidate.try_exists()?,
                    "Already exists · {}",
                    candidate.display()
                );
                self.dest = candidate;
                self.anchor = self.dest.join(
                    self.anchor
                        .file_name()
                        .context("Missing selected filename")?,
                );
            }
        }
        Ok(())
    }

    fn check_stage(&self) -> Result<()> {
        ensure!(
            fs::read_dir(&self.stage)?
                .collect::<std::io::Result<Vec<_>>>()?
                .len()
                == self.stamps.len(),
            "Unexpected files in {}",
            self.stage.display()
        );
        for (track, sig) in self.album.tracks.iter().zip(&self.stamps) {
            let path = safe_join_file(&self.stage, &track.name).context("Unsafe track name")?;
            ensure!(stamp(&path)? == *sig, "Staged track changed");
        }
        Ok(())
    }
    pub fn current(&self) -> Option<&Track> {
        self.album.tracks.get(self.stamps.len())
    }
    pub fn selection(&self) -> Option<Selection> {
        self.current().map(|t| Selection {
            target: t.target.clone(),
            format: self.format.clone(),
            duration: t.seconds,
            album: None,
            backups: vec![],
        })
    }
    pub fn progress(&self) -> String {
        if self.current().is_none() {
            "Verifying album".into()
        } else {
            self.album.progress(self.stamps.len())
        }
    }
    pub fn accept(&mut self, file: &Path) -> Result<()> {
        let dest = safe_join_file(&self.stage, &self.current().context("Album complete")?.name)
            .context("Unsafe track name")?;
        let sig = stamp(file)?;
        self.check_track(file)?;
        rename_exclusive(file, &dest)?;
        self.stamps.push(sig);
        Ok(())
    }
    pub fn publish(&self) -> Result<()> {
        ensure!(self.current().is_none(), "Incomplete album");
        self.check_stage()?;
        rename_exclusive(&self.stage, &self.dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        batch::{self, Pick, Plan, Prices},
        inbox::{Inbox, Link},
    };
    use serde_json::json;
    fn single() -> Selection {
        Selection {
            target: r"soulseek:30:0:peer:music\Artist\Album\02 MOVE.flac".into(),
            format: "FLAC".into(),
            duration: 133,
            backups: vec!["soulseek:30:0:other:somewhere.flac".into()],
            album: None,
        }
    }
    fn fixture() -> PeerDirectory {
        serde_json::from_value(json!({"name":r"music\Artist\Album","files":[
            {"filename":"02 MOVE.flac","size":30,"length":133},
            {"filename":"cover.jpg","size":10},
            {"filename":r"music\Artist\Album\01 First.flac","size":20,"length":180},
        ]}))
        .unwrap()
    }
    #[test]
    fn release_metadata_keeps_the_anchor_and_rejects_incomplete_folders() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        fs::create_dir_all(home.join("Documents/albums"))?;
        let selection = release(&single(), fixture())?.fetch.unwrap();
        let mut run = Run::open(
            home,
            &home.join("review"),
            &selection,
            selection.album.clone().unwrap(),
        )?;
        assert!(run.check_tags(&json!({"track":"1/3"})).is_err());
        assert!(run.check_tags(&json!({"TRACKTOTAL":"11"})).is_err());
        assert!(run.check_tags(&json!({"disc":"1/2"})).is_err());
        run.check_tags(
            &json!({"ALBUM":"Only Because I Want To","album_artist":"Warpstr","track":"1/2"}),
        )?;
        assert!(
            run.anchor
                .ends_with("Warpstr - Only Because I Want To/02 MOVE.flac")
        );
        assert!(run.check_tags(&json!({"track":"1/2"})).is_err());
        assert!(run.check_tags(&json!({"ALBUM":"Different album"})).is_err());
        Ok(())
    }

    #[test]
    fn windows_unsafe_album_and_track_names_are_sanitized_for_local_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        fs::create_dir_all(home.join("Documents/albums"))?;
        let mut s = single();
        s.target = r"soulseek:30:0:peer:music\Artist\WHOISZOEY?\02 WHAT?.flac".into();
        let listing: PeerDirectory = serde_json::from_value(json!({
            "name": r"music\Artist\WHOISZOEY?",
            "files": [
                {"filename": "02 WHAT?.flac", "size": 30, "length": 133},
                {"filename": r"music\Artist\WHOISZOEY?\01 OSCILLATOR.flac", "size": 20, "length": 136},
            ]
        }))
        .unwrap();
        let selection = release(&s, listing)?.fetch.unwrap();
        let mut run = Run::open(
            home,
            &home.join("review"),
            &selection,
            selection.album.clone().unwrap(),
        )?;
        assert_eq!(run.dest.file_name().unwrap(), "WHOISZOEY_");
        assert_eq!(run.anchor.file_name().unwrap(), "02 WHAT_.flac");

        // Embedded tags with Windows-forbidden characters like `?` must sanitize
        // cleanly instead of failing with Windows ERROR_INVALID_NAME (os error 123).
        run.check_tags(&json!({
            "album": "WHOISZOEY?",
            "album_artist": "Zoey808",
            "track": "1/2"
        }))?;
        assert_eq!(run.dest.file_name().unwrap(), "Zoey808 - WHOISZOEY_");
        assert!(
            run.anchor
                .ends_with(Path::new("Zoey808 - WHOISZOEY_").join("02 WHAT_.flac"))
        );

        // Two remote tracks that collide after Windows sanitization must be rejected.
        let colliding: PeerDirectory = serde_json::from_value(json!({
            "name": r"music\Artist\WHOISZOEY?",
            "files": [
                {"filename": "02 WHAT?.flac", "size": 30, "length": 133},
                {"filename": "02 WHAT*.flac", "size": 20, "length": 136},
            ]
        }))
        .unwrap();
        assert!(release(&s, colliding).is_err());
        Ok(())
    }

    #[test]
    fn accept_and_publish_album_with_question_mark_tag_and_peer_names() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let albums = home.join("Documents/albums");
        let review = home.join("review");
        fs::create_dir_all(&albums)?;
        fs::create_dir_all(&review)?;

        let mut s = single();
        s.duration = 1;
        s.target = r"soulseek:30:0:peer:music\Zoey808\WHOISZOEY?\02 LEFTRIGHT?.flac".into();
        let listing: PeerDirectory = serde_json::from_value(json!({
            "name": r"music\Zoey808\WHOISZOEY?",
            "files": [
                {"filename": "01 - Zoey808 - OSCILLATOR.flac", "size": 20, "length": 1},
                {"filename": "02 LEFTRIGHT?.flac", "size": 30, "length": 1},
            ]
        }))
        .unwrap();
        let selection = release(&s, listing)?.fetch.unwrap();
        let mut run = Run::open(home, &review, &selection, selection.album.clone().unwrap())?;

        for (track_num, filename) in [
            ("1/2", "track1.flac"),
            ("2/2", "track2.flac"),
        ] {
            let incoming = temp.path().join(filename);
            ensure!(
                rekord_ripper::media_command("ffmpeg")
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
                        "album_artist=Zoey808",
                        "-metadata",
                        "album=WHOISZOEY?",
                        "-metadata",
                        &format!("track={track_num}"),
                        "-metadata",
                        "disc=1/1",
                    ])
                    .arg(&incoming)
                    .status()?
                    .success(),
                "ffmpeg fixture"
            );
            run.accept(&incoming)?;
        }

        run.publish()?;
        let published = albums.join("Zoey808 - WHOISZOEY_");
        assert!(published.join("01 - Zoey808 - OSCILLATOR.flac").is_file());
        assert!(published.join("02 LEFTRIGHT_.flac").is_file());
        assert_eq!(run.anchor, published.join("02 LEFTRIGHT_.flac"));
        Ok(())
    }
    #[test]
    fn exact_listing_is_frozen_and_ignores_artwork() -> Result<()> {
        let choice = release(&single(), fixture())?;
        let s = choice.fetch.unwrap();
        assert!(s.backups.is_empty());
        let a = s.album.as_ref().unwrap();
        assert_eq!(a.tracks.len(), 2);
        assert_eq!(a.summary("FLAC"), "2 tracks · FLAC · 0.0 MiB · 5:13");
        assert_eq!(
            a.tracks[0].target,
            r"soulseek:20:0:peer:music\Artist\Album\01 First.flac"
        );
        assert_eq!(a.tracks[1].target, single().target);
        assert_eq!(a.tracks[0].seconds, 180);
        assert!(s.command(Path::new(".")).is_err());
        Ok(())
    }
    #[test]
    fn aiff_release_accepts_both_extensions() -> Result<()> {
        let mut s = single();
        s.target = s.target.replace(".flac", ".aiff");
        s.format = "AIFF".into();
        let mut listing = fixture();
        listing.files[0].filename = "02 MOVE.aiff".into();
        listing.files[2].filename = "01 First.AIF".into();
        let result = release(&s, listing)?.fetch.unwrap();
        assert_eq!(result.format, "AIFF");
        assert_eq!(result.album.unwrap().tracks.len(), 2);
        Ok(())
    }

    #[test]
    fn refuse_mixed_locked_ambiguous_and_changed_folders() {
        for name in [
            "../outside.flac",
            r"sub\extra.flac",
            "02 move.flac",
            "01 First.wav",
            ".hidden.flac",
            "song.mp3",
        ] {
            let mut listing = fixture();
            listing.files[2].filename = name.into();
            assert!(release(&single(), listing).is_err(), "{name}");
        }
        let mut listing = fixture();
        listing.files[2].is_locked = true;
        assert!(release(&single(), listing).is_err());
        let mut listing = fixture();
        listing.files[0].size = 31;
        assert!(release(&single(), listing).is_err());
        let mut listing = fixture();
        listing.name = "Other".into();
        assert!(release(&single(), listing).is_err());
        let mut listing = fixture();
        listing.files.pop();
        assert!(release(&single(), listing).is_err());
    }
    #[test]
    fn batch_album_supersedes_matching_single_and_can_toggle_back() -> Result<()> {
        let mut db = Inbox::init(rusqlite::Connection::open_in_memory()?)?;
        db.save(&[
            Link::parse("https://soundcloud.com/fixture/one")?,
            Link::parse("https://soundcloud.com/fixture/two")?,
        ])?;
        let mut rows = batch::entries(&db)?;
        let make = |s: Selection| Choice {
            source: "Slsk FLAC".into(),
            label: "single".into(),
            detail: String::new(),
            url: None,
            fetch: Some(s),
        };
        let mut first = single();
        first.target = r"soulseek:20:1080:peer:music\Artist\Album\01 First.flac".into();
        rows[0].change(&db, Pick::new(make(first)))?;
        let mut album = Pick::new(release(&single(), fixture())?);
        album.track = Some(make(single()));
        rows[1].change(&db, album.clone())?;
        let plan = Plan::new(&batch::entries(&db)?, &Prices::new());
        assert_eq!(plan.work.len(), 1);
        assert_eq!(plan.work[0].pick, album);
        assert_eq!(plan.covered, vec![rows[0].id()]);
        assert!(plan.approve(&db, true).is_err());
        crate::batch::switch_release(&mut rows[1], &db, &Prices::new())?;
        assert_eq!(rows[1].pick.fetch(), Some(&single()));
        assert!(plan.approve(&db, false).is_err());
        assert_eq!(
            Plan::new(&batch::entries(&db)?, &Prices::new()).work.len(),
            2
        );
        Ok(())
    }
}
