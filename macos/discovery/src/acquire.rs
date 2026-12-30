//! Only an explicit live-mode confirmation starts a fetch. Keep incomplete
//! files outside both the Downloads watcher and Rekordbox's library folders.
use crate::{
    inbox::Inbox,
    queue::{self, Group, Request},
    shop,
    sources::plain,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::params;
use std::{
    fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};
use tempfile::TempDir;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Selection {
    pub target: String,
    pub format: String,
    pub duration: i64,
    // Frozen at confirmation so a later search cannot change the approved set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<crate::peer_album::Album>,
}

const MAX_BACKUPS: usize = 3;

// Rekord Ripper's Soulseek offer ref contains size:bitrate:user:path.
// The path may itself contain colons.
pub(crate) fn peer_file(target: &str) -> Option<(&str, &str)> {
    let mut fields = target.strip_prefix("soulseek:")?.splitn(4, ':');
    fields.next()?.parse::<u64>().ok()?;
    fields.next()?.parse::<u32>().ok()?;
    let user = fields.next()?;
    let file = fields.next()?;
    (!user.is_empty() && !file.is_empty() && !target.contains('\0')).then_some((user, file))
}

/// True when the user configured `[soulseek] fetch_timeout_secs = 0` to wait
/// indefinitely in Soulseek peer queues without auto-cancelling stalled/queued
/// transfers.
fn soulseek_timeout_disabled() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        rekord_ripper::paths::config_path(None)
            .ok()
            .and_then(|p| rekord_ripper::config::Config::load(&p).ok())
            .is_some_and(|cfg| cfg.soulseek.fetch_timeout_secs == 0)
    }
}

fn same_artist(a: &shop::Hit, b: &shop::Hit, r: &Request) -> bool {
    let artist = queue::norm(&a.artist);
    let other = queue::norm(&b.artist);
    if !artist.is_empty() && !other.is_empty() {
        return artist == other;
    }
    // A bare track filename may have its artist only in a parent directory.
    let Some(m) = &r.meta else { return false };
    let expected = queue::norm(&m.artist);
    if expected.len() < 3 {
        return false;
    }
    let supported = |hit: &shop::Hit| {
        peer_file(&hit.item_ref).is_some_and(|(_, path)| {
            path.rsplit(['/', '\\']).skip(1).any(|dir| {
                queue::norm(dir.split(" [").next().unwrap_or_default()) == expected
                    || dir
                        .split_once(" - ")
                        .is_some_and(|(a, _)| queue::norm(a) == expected)
            })
        })
    };
    // A conflicting credit needs an explicit artist folder on both paths.
    (artist == expected || supported(a)) && (other == expected || supported(b))
}

impl Selection {
    pub fn refresh_backups(&mut self, r: &Request) {
        self.backups.clear();
        if self.album.is_some() {
            return;
        }
        let Some((user, _)) = peer_file(&self.target) else {
            return;
        };
        let Some(hits) = r.offer.as_ref().map(|o| &o.hits) else {
            return;
        };
        let Some(primary) = hits.iter().find(|h| {
            h.backend == "soulseek"
                && h.item_ref == self.target
                && h.format() == self.format
                && h.duration_secs == Some(self.duration)
        }) else {
            return;
        };
        let title = queue::norm(&primary.title);
        if self.duration <= 0 || title.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::from([user.to_lowercase()]);
        for h in hits {
            if h.backend != "soulseek"
                || h.kind != "track"
                || h.format() != self.format
                || !h
                    .duration_secs
                    .is_some_and(|d| d > 0 && self.duration.abs_diff(d) <= 2)
                || queue::norm(&h.title) != title
                || !same_artist(primary, h, r)
            {
                continue;
            }
            if let Some((peer, _)) = peer_file(&h.item_ref)
                && seen.insert(peer.to_lowercase())
            {
                self.backups.push(h.item_ref.clone());
                if self.backups.len() == MAX_BACKUPS {
                    break;
                }
            }
        }
    }
    pub fn peer_info(&self) -> Option<String> {
        let (user, _) = peer_file(&self.target)?;
        if let Some(a) = &self.album {
            return Some(format!(
                "{} tracks · {} · one peer · {}",
                a.tracks.len(),
                self.format,
                plain(user)
            ));
        }
        Some(match self.backups.len() {
            0 => "No matching backup peers".into(),
            1 => format!("1 {} backup peer", self.format),
            n => format!("{n} {} backup peers", self.format),
        })
    }

    pub(crate) fn command(&self, path: &Path) -> Result<Command> {
        ensure!(self.album.is_none(), "Choose an individual album track");
        if self.target.starts_with("https://") && !shop::domain(&self.target, "soundcloud.com") {
            return direct_command(&self.target, path);
        }
        let mut cmd = crate::cli();
        cmd.args(["fetch", "--out"]).arg(path);
        if self.target.starts_with("soulseek:") {
            ensure!(
                shop::PREFERRED_FORMATS.contains(&self.format.as_str()),
                "Unrecognized Soulseek format"
            );
            cmd.args(["--format", &self.format, "--offer", &self.target]);
        } else if self
            .target
            .strip_prefix("soundcloud:track/")
            .is_some_and(|id| id.parse::<u64>().is_ok())
        {
            if self.format == "original" {
                cmd.arg("--original-only");
            }
            cmd.args(["--offer", &self.target]);
        } else {
            ensure!(
                crate::discovery::web(&self.target).is_some()
                    && shop::domain(&self.target, "soundcloud.com")
                    && !self.target.contains("/sets/"),
                "Expected a SoundCloud track"
            );
            if self.format == "original" {
                cmd.arg("--original-only");
            }
            cmd.arg(&self.target);
        }
        Ok(cmd)
    }
}

fn still_wanted(db: &Inbox, r: &Request) -> Result<()> {
    ensure!(!crate::batch::skipped(db, r.item.id)?, "Manual only");
    ensure!(
        queue::snapshot(db)?
            .iter()
            .any(|row| row.group == Group::Need
                && row.hint.is_none()
                && row.request.as_ref().is_some_and(|v| v.item.id == r.item.id
                    && crate::batch::signature(v) == crate::batch::signature(r)
                    && v.manual.as_ref().is_none_or(|p| !Path::new(p).exists()))),
        "Track already acquired or changed · check Wanted"
    );
    Ok(())
}

// The CLI prints progress to stderr before the terminal error. A local
// timeout leaves the transfer queued on sky, so never race a second peer.
fn peer_failed(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    if [
        "cancel",
        "still queued",
        "no space left",
        "disk full",
        "permission denied",
        "unauthorized",
        "rate limited",
    ]
    .iter()
    .any(|s| m.contains(s))
        || m.lines().any(|line| line.trim() == "soulseek: complete")
    {
        return false;
    }
    m.lines().any(|line| {
        if let Some(flags) = line.trim().strip_prefix("soulseek: completed,") {
            return flags
                .split(" — ")
                .next()
                .unwrap_or_default()
                .split(',')
                .any(|flag| {
                    matches!(flag.trim(), "timedout" | "rejected" | "aborted" | "errored")
                });
        }
        (line.contains("slskd refused this download:") || line.contains("soulseek: network error"))
            && [
                "offline",
                "not online",
                "user unavailable",
                "user is unavailable",
                "peer unavailable",
                "peer went away",
                "file not shared",
                "file not found",
                "file is no longer shared",
                "user not found",
                "user does not exist",
                "does not exist",
            ]
            .iter()
            .any(|reason| line.contains(reason))
    })
}

enum Progress {
    Waiting,
    Retrying(String),
    Saved(String),
}

pub(crate) type FetchCommand = fn(&Selection, &Path) -> Result<Command>;

pub struct Job {
    request: Request,
    selection: Selection,
    temp: Option<TempDir>,
    child: Option<Child>,
    album: Option<crate::peer_album::Run>,
    log: fs::File,
    pub batch: bool,
    started: std::time::Instant,
    pub(crate) attempt: usize,
    command: FetchCommand,
    meter: crate::meter::Meter,
    stall: Option<std::thread::JoinHandle<Result<bool>>>,
    next_check: std::time::Instant,
    warning: String,
}

impl Job {
    pub fn id(&self) -> i64 {
        self.request.item.id
    }
    pub fn status(&self) -> String {
        if self.stall.is_some() {
            return "Checking stalled peer…".into();
        }
        let status = self.meter.status();
        if !self.warning.is_empty() {
            return format!("{} · {status}", self.warning);
        }
        match self.peer_status() {
            Some(peer) => format!("{status} · {peer}"),
            None => status,
        }
    }
    pub fn target(&self) -> &str {
        if let Some(run) = &self.album {
            return run.current().map_or("", |t| t.target.as_str());
        }
        &self.selection.target
    }
    pub fn label(&self) -> String {
        match self.peer_status() {
            Some(status) => format!("{status} · {}", self.request.label()),
            None => self.request.label(),
        }
    }
    fn peer_status(&self) -> Option<String> {
        if let Some(run) = &self.album {
            return Some(run.progress());
        }
        let (peer, _) = peer_file(&self.selection.target)?;
        Some(format!(
            "peer {}/{} · {}",
            self.attempt,
            self.attempt + self.selection.backups.len(),
            plain(peer)
        ))
    }
    pub(crate) fn launch(
        db: &Inbox,
        home: &Path,
        r: &Request,
        selection: Selection,
        command: FetchCommand,
    ) -> Result<Self> {
        still_wanted(db, r)?;
        let review = crate::state_dir(home).join("review");
        fs::create_dir_all(&review)?;
        let album = selection
            .album
            .clone()
            .map(|a| crate::peer_album::Run::open(home, &review, &selection, a))
            .transpose()?;
        let mut job = Self {
            request: r.clone(),
            selection,
            album,
            temp: None,
            child: None,
            log: tempfile::tempfile()?,
            batch: false,
            started: std::time::Instant::now(),
            attempt: 1,
            command,
            meter: crate::meter::Meter::new(),
            stall: None,
            next_check: std::time::Instant::now(),
            warning: String::new(),
        };
        job.start_file(db, &review)?;
        Ok(job)
    }

    fn start_file(&mut self, db: &Inbox, review: &Path) -> Result<()> {
        let active;
        let selection = if let Some(run) = &self.album {
            let Some(track) = run.selection() else {
                return Ok(());
            };
            active = track;
            &active
        } else {
            &self.selection
        };
        let temp = tempfile::Builder::new()
            .prefix("track-")
            .tempdir_in(review)?;
        let mut command = (self.command)(selection, temp.path())?;
        if self.album.is_some() {
            db.0.execute("UPDATE batch SET pick=json_set(pick,'$.album_active',?2) WHERE id=?1 AND state='running'",params![self.id(),selection.target])?;
            self.log = tempfile::tempfile()?;
            self.warning.clear();
            self.meter = crate::meter::Meter::new();
            self.started = std::time::Instant::now();
        }
        self.child = Some(
            command
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(self.log.try_clone()?)
                .spawn()?,
        );
        self.temp = Some(temp);
        Ok(())
    }

    fn publish_album(&self, db: &Inbox) -> Result<Progress> {
        let run = self.album.as_ref().context("Missing album")?;
        let tx = db.writer()?;
        bind(db, &self.request, &run.anchor)?;
        run.publish()?;
        tx.commit()?;
        Ok(Progress::Saved(format!(
            "Saved {} tracks · {} · waiting for scan",
            run.album.tracks.len(),
            plain(&run.dest.file_name().unwrap().to_string_lossy())
        )))
    }

    pub fn tick(slot: &mut Option<Self>, db: &Inbox, home: &Path, preview: bool) -> Option<String> {
        if preview {
            return None;
        }
        let job = slot.as_mut()?;
        let result = if job.stall.is_none() && job.started.elapsed().as_secs() > 1800 {
            Err(anyhow::anyhow!("Timed out after 30 minutes"))
        } else {
            job.poll(db, home)
        };
        let (state, msg) = match result {
            Ok(Progress::Saved(saved)) => ("saved", saved),
            Ok(Progress::Waiting) => return None,
            Ok(Progress::Retrying(msg)) => {
                if job.batch
                    && let Err(e) = crate::batch::finish(db, job.id(), "running", &msg)
                {
                    return Some(format!("{msg} · {e}"));
                }
                return Some(msg);
            }
            Err(e) => ("failed", format!("{e:#}")),
        };
        let record = if job.batch && state != "saved" {
            crate::batch::finish(db, job.id(), state, &msg)
        } else {
            Ok(())
        };
        *slot = None;
        Some(record.err().map(|e| e.to_string()).unwrap_or(msg))
    }
    fn poll(&mut self, db: &Inbox, home: &Path) -> Result<Progress> {
        if self.stall.as_ref().is_some_and(|w| !w.is_finished()) {
            return Ok(Progress::Waiting);
        }
        if let Some(worker) = self.stall.take() {
            match worker.join() {
                Ok(Ok(true)) => {
                    self.stop_local();
                    if self.selection.backups.is_empty() {
                        let retry = self
                            .album
                            .as_ref()
                            .map(|a| format!("{} · retry to resume album", a.progress()))
                            .unwrap_or_else(|| "choose another offer or retry".into());
                        bail!("Stalled in queue for 2 min; stopped on slskd · {retry}");
                    }
                    return self.fallback(db, home, "Peer stalled");
                }
                Ok(Ok(false)) => self.warning.clear(),
                _ => self.warning = "Check slskd · couldn't confirm stop".into(),
            }
            self.next_check = std::time::Instant::now() + std::time::Duration::from_secs(60);
        }
        let Some(child) = self.child.as_mut() else {
            return self.publish_album(db);
        };
        let Some(status) = child.try_wait()? else {
            let peer = peer_file(self.target()).is_some();
            self.meter
                .update(&self.log, self.temp.as_ref().unwrap().path(), peer);
            if peer
                && std::time::Instant::now() >= self.next_check
                && let Some(reason) = self.meter.stop_due(!self.selection.backups.is_empty())
            {
                if soulseek_timeout_disabled() {
                    self.next_check =
                        std::time::Instant::now() + std::time::Duration::from_secs(60);
                } else {
                    let target = self.target().to_owned();
                    self.stall = Some(std::thread::spawn(move || {
                        crate::remote::stop(&target, reason)
                    }));
                }
            }
            return Ok(Progress::Waiting);
        };
        self.child = None;
        let temp = self.temp.take().unwrap();
        if !status.success() {
            let message = crate::meter::tail(&self.log)?;
            let mut prefix = self
                .album
                .as_ref()
                .map(|a| format!("{} failed · retry to resume", a.progress()))
                .unwrap_or_else(|| "Fetch failed".to_owned());
            if status.code().is_some()
                && self.album.is_none()
                && peer_file(&self.selection.target).is_some()
                && peer_failed(&message)
            {
                if !self.selection.backups.is_empty() && self.attempt <= MAX_BACKUPS {
                    return self.fallback(db, home, "Transfer failed");
                }
                prefix = if self.attempt == 1 {
                    "Peer failed · no matching backups".into()
                } else {
                    format!("All {} peers failed", self.attempt)
                };
            }
            bail!(
                "{prefix} · {}",
                plain(
                    message
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("Retry the search")
                )
                .chars()
                .take(160)
                .collect::<String>()
            )
        }
        if let Some(run) = &mut self.album {
            let progress = run.progress();
            if let Err(err) = audio_file(temp.path()).and_then(|p| run.accept(&p)) {
                bail!(
                    "{progress} · {err} · kept for review in {}",
                    temp.keep().display()
                );
            }
            if run.current().is_none() {
                return self.publish_album(db);
            }
            still_wanted(db, &self.request)?;
            self.start_file(db, temp.path().parent().context("Missing review folder")?)?;
            return Ok(Progress::Retrying(self.label()));
        }
        match publish(db, home, &self.request, &self.selection, temp.path()) {
            Ok(path) => Ok(Progress::Saved(format!(
                "Saved {}{} · waiting for scan",
                self.peer_status()
                    .map(|s| format!("via {s} · "))
                    .unwrap_or_default(),
                path.file_name().unwrap().to_string_lossy()
            ))),
            Err(e) => bail!("{e} · kept for review in {}", temp.keep().display()),
        }
    }
    fn fallback(&mut self, db: &Inbox, home: &Path, reason: &str) -> Result<Progress> {
        let mut selection = self.selection.clone();
        ensure!(
            !selection.backups.is_empty() && self.attempt <= MAX_BACKUPS,
            "No more approved peers"
        );
        selection.target = selection.backups.remove(0);
        ensure!(
            peer_file(&selection.target).is_some(),
            "Invalid Soulseek backup"
        );
        if self.batch {
            crate::batch::record_attempt(db, self.id(), self.attempt + 1)?;
        }
        let mut next = Self::launch(db, home, &self.request, selection, self.command)?;
        next.attempt = self.attempt + 1;
        next.started = self.started;
        next.batch = self.batch;
        *self = next;
        Ok(Progress::Retrying(format!(
            "{reason} · trying {}",
            self.label()
        )))
    }

    fn stop_local(&mut self) {
        use rustix::process::{Pid, Signal, kill_process_group};
        // Each fetch has its own group, including yt-dlp / ffmpeg. Never
        // signal a group after reaping its leader (PID reuse).
        if let Some(child) = self.child.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            if let Some(pid) = Pid::from_raw(child.id() as i32) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop_local();
        if let Some(worker) = self.stall.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) fn verify(p: &Path, s: &Selection) -> Result<()> {
    verified_tags(p, s).map(|_| ())
}

pub(crate) fn verified_tags(p: &Path, s: &Selection) -> Result<serde_json::Value> {
    let out = rekord_ripper::media_command("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,bit_rate:format=duration,format_name:format_tags=album,album_artist,albumartist,disc,track,totaltracks,tracktotal,disctotal,totaldiscs",
            "-of",
            "json",
        ])
        .arg(p)
        .output()?;
    let data: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let stream = &data["streams"][0];
    let codec = stream["codec_name"].as_str().context("Audio missing")?;
    let duration = data["format"]["duration"]
        .as_str()
        .context("Unknown duration")?
        .parse::<f64>()?;
    ensure!(
        out.status.success() && duration.is_finite() && duration > 0.0,
        "Invalid audio"
    );
    ensure!(
        s.duration <= 0 || (duration - s.duration as f64).abs() <= 4.0,
        "Duration differs from selected offer (expected {}, got {})",
        shop::length(s.duration),
        shop::length(duration.round() as i64)
    );
    let ext = p
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let format_name = data["format"]["format_name"].as_str().unwrap_or("unknown");
    let valid = match s.format.as_str() {
        "FLAC" => ext == "flac" && codec == "flac",
        "WAV" => ext == "wav" && format_name == "wav" && codec.starts_with("pcm_"),
        "AIFF" => {
            matches!(ext.as_str(), "aiff" | "aif")
                && format_name == "aiff"
                && (codec.starts_with("pcm_s") || codec.starts_with("pcm_f"))
        }
        "MP3-320" => ext == "mp3" && codec == "mp3" && stream["bit_rate"] == "320000",
        "" => match ext.as_str() {
            "flac" => codec == "flac",
            "wav" => {
                format_name == "wav" && (codec.starts_with("pcm_s") || codec.starts_with("pcm_f"))
            }
            "aiff" | "aif" => {
                format_name == "aiff" && (codec.starts_with("pcm_s") || codec.starts_with("pcm_f"))
            }
            "mp3" => codec == "mp3",
            "m4a" | "aac" => matches!(codec, "aac" | "alac"),
            _ => false,
        },
        _ => false,
    };
    if !valid {
        let expected = if s.format.is_empty() {
            "supported audio"
        } else {
            s.format.as_str()
        };
        let ext_label = if ext.is_empty() {
            "no ext".to_owned()
        } else {
            format!(".{ext}")
        };
        let bitrate = stream["bit_rate"]
            .as_str()
            .and_then(|b| b.parse::<u64>().ok())
            .map(|b| format!(" {} kbps", b / 1000))
            .unwrap_or_default();
        bail!(
            "Unexpected audio format (expected {expected}, got {ext_label} {codec} in {format_name}{bitrate})"
        );
    }
    Ok(data["format"]["tags"].clone())
}

fn audio_file(stage: &Path) -> Result<PathBuf> {
    let mut audio = vec![];
    for e in fs::read_dir(stage)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_file()
            && !e.file_name().as_encoded_bytes().starts_with(b".")
            && !matches!(
                p.extension().and_then(|v| v.to_str()),
                Some("jpg" | "jpeg" | "png" | "webp")
            )
        {
            audio.push(p);
        }
    }
    let [p] = audio.as_slice() else {
        bail!("Expected one audio file")
    };
    Ok(p.clone())
}

fn publish(db: &Inbox, home: &Path, r: &Request, s: &Selection, stage: &Path) -> Result<PathBuf> {
    let p = audio_file(stage)?;
    verify(&p, s)?;
    let folder = home.join(&crate::config::get().singles);
    ensure!(
        fs::symlink_metadata(&folder)?.is_dir(),
        "Check your singles folder"
    );
    let dest = folder.join(p.file_name().context("Missing name")?);
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    std::io::copy(&mut fs::File::open(p)?, &mut file)?;
    file.as_file().sync_all()?;
    let tx = db.writer()?;
    bind(db, r, &dest)?;
    file.persist_noclobber(&dest)
        .context("Could not save safely · check for an existing file")?;
    tx.commit()?;
    Ok(dest)
}

fn bind(db: &Inbox, r: &Request, dest: &Path) -> Result<()> {
    let path = dest.to_str().context("Invalid filename")?;
    still_wanted(db, r)?;
    db.0.execute("DELETE FROM match_memory WHERE id=?1", [r.item.id])?;
    db.0.execute("INSERT INTO details(id,manual_path) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET manual_path=excluded.manual_path",params![r.item.id,path])?;
    // Commit the file binding and terminal queue state together. A restart
    // between publish and the next UI tick must not re-fetch this recording.
    crate::batch::finish(db, r.item.id, "saved", "Saved · waiting for scan")?;
    Ok(())
}

// Raw artist links are untrusted. Restrict automatic downloads to literal
// audio paths on public HTTPS hosts and pin DNS for the request. No redirects.
pub fn direct_name(raw: &str) -> Option<String> {
    let url = url::Url::parse(&crate::discovery::web(raw)?).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || url.domain().is_none()
        || shop::domain(raw, "soundcloud.com")
        || shop::domain(raw, "bandcamp.com")
    {
        return None;
    }
    let name = url.path_segments()?.next_back()?;
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    (matches!(
        ext.as_str(),
        "flac" | "wav" | "mp3" | "m4a" | "aiff" | "aif" | "aac"
    ) && !name.starts_with('.')
        && name.len() <= 240)
        .then(|| name.to_string())
}
fn direct_command(raw: &str, dir: &Path) -> Result<Command> {
    use std::net::{IpAddr, ToSocketAddrs};
    let name = direct_name(raw).context("Invalid artist audio link")?;
    let url = url::Url::parse(raw)?;
    let host = url.domain().context("Missing host")?;
    let ip = (host, 443)
        .to_socket_addrs()?
        .map(|s| s.ip())
        .find(|ip| {
            let IpAddr::V4(v) = ip else { return false };
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && !matches!(
                    v.octets(),
                    [0 | 224..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..] | [192, 0, 0, _]
                )
        })
        .context("No public IPv4 address · use the browser")?;
    let mut cmd = rekord_ripper::media_command("curl");
    cmd.args([
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--noproxy",
        "*",
        "--proto",
        "=https",
        "--resolve",
        &format!("{host}:443:{ip}"),
        "--max-filesize",
        "536870912",
        "--max-time",
        "300",
        "--output",
    ])
    .arg(dir.join(name))
    .arg("--")
    .arg(raw);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::Link;
    use rusqlite::Connection;

    fn request() -> Result<(Inbox, Request)> {
        let mut db = Inbox::init(Connection::open_in_memory()?)?;
        db.save(&[Link::parse("https://soundcloud.com/test/recording")?])?;
        let req = queue::requests(&db)?.remove(0);
        Ok((db, req))
    }
    fn selection() -> Selection {
        Selection {
            album: None,
            backups: vec![],
            target: "soulseek:42:0:peer:Test file.wav".into(),
            format: "WAV".into(),
            duration: 1,
        }
    }
    fn hit(peer: &str) -> shop::Hit {
        shop::Hit {
            backend: "soulseek".into(),
            kind: "track".into(),
            title: "Signal (Club Mix)".into(),
            artist: "Artist".into(),
            formats: Some(vec!["WAV".into()]),
            duration_secs: Some(1),
            item_ref: format!("soulseek:42:0:{peer}:Test file.wav"),
            ..Default::default()
        }
    }
    #[test]
    fn backup_peers_are_distinct_and_match_the_selected_version() -> Result<()> {
        let (_, mut r) = request()?;
        r.offer = Some(crate::discovery::Offer {
            hits: vec![
                hit("peer"),
                hit("PEER"),
                hit("two"),
                hit("two"),
                shop::Hit {
                    title: "Signal".into(),
                    ..hit("other-version")
                },
                shop::Hit {
                    artist: "Another".into(),
                    ..hit("wrong")
                },
                shop::Hit {
                    formats: Some(vec!["FLAC".into()]),
                    ..hit("format")
                },
                shop::Hit {
                    duration_secs: Some(11),
                    ..hit("length")
                },
                shop::Hit {
                    duration_secs: None,
                    ..hit("unknown")
                },
                shop::Hit {
                    backend: "soundcloud".into(),
                    ..hit("elsewhere")
                },
                hit("three"),
                hit("four"),
                hit("five"),
            ],
            ..Default::default()
        });
        let mut s = selection();
        s.refresh_backups(&r);
        assert_eq!(s.backups, ["two", "three", "four"].map(|u| hit(u).item_ref));
        s.target = "https://soundcloud.com/test/recording".into();
        s.refresh_backups(&r);
        assert!(s.backups.is_empty());
        Ok(())
    }

    #[test]
    fn only_retry_definitive_peer_failures() {
        for log in [
            "soulseek: Completed, TimedOut",
            "soulseek: Completed, Rejected — file not shared",
            "Error: slskd refused this download: user is offline",
            "Error: soulseek: network error — peer went away",
        ] {
            assert!(peer_failed(log), "{log}");
        }
        for log in [
            "soulseek: Completed, Cancelled",
            "soulseek: Completed, Errored — disk full",
            "soulseek: complete\nsoulseek: Completed, Errored",
            "soulseek: giving up waiting — the transfer is still queued in slskd",
            "soulseek: timed out after 1800s during download",
            "Error: soulseek: network error — connection refused",
            "Error: soulseek: HTTP 401",
            "soulseek: Completed, Aborted — cancelled",
        ] {
            assert!(!peer_failed(log), "{log}");
        }
    }

    fn simulated_peer(s: &Selection, path: &Path) -> Result<Command> {
        if s.target == hit("online").item_ref {
            tone(&path.join("Signal.wav"), &[])?;
            return Ok(Command::new("/usr/bin/true"));
        }
        fs::write(path.join("partial.wav"), b"incomplete")?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "echo 'soulseek: Completed, Errored — peer went away' >&2; exit 1",
        ]);
        Ok(cmd)
    }
    fn step(job: &mut Option<Job>, db: &Inbox, home: &Path) -> Result<String> {
        job.as_mut().unwrap().child.as_mut().unwrap().wait()?;
        Job::tick(job, db, home, false).context("missing job status")
    }
    #[test]
    fn backup_success_publishes_once_and_keeps_the_batch_running_until_saved() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        fs::create_dir_all(home.path().join("Documents/dj"))?;
        let mut e = crate::batch::entries(&db)?.remove(0);
        e.set(&db, "running", "")?;
        let mut s = selection();
        s.backups = vec![hit("offline").item_ref, hit("online").item_ref];
        let mut j = Job::launch(&db, home.path(), &r, s, simulated_peer)?;
        j.batch = true;
        let mut slot = Some(j);
        let state = || {
            db.0.query_row("select state from batch", [], |row| row.get::<_, String>(0))
        };
        for peer in ["2/3", "3/3"] {
            assert!(step(&mut slot, &db, home.path())?.contains(peer));
            assert_eq!(state()?, "running");
            assert!(queue::requests(&db)?[0].manual.is_none());
        }
        assert!(step(&mut slot, &db, home.path())?.contains("Saved via peer 3/3"));
        assert!(slot.is_none());
        assert_eq!(state()?, "saved");
        assert_eq!(fs::read_dir(home.path().join("Documents/dj"))?.count(), 1);
        assert!(
            queue::requests(&db)?[0]
                .manual
                .as_ref()
                .unwrap()
                .ends_with("/Signal.wav")
        );
        Ok(())
    }
    #[test]
    fn only_a_confirmed_remote_stop_permits_stall_fallback() -> Result<()> {
        for confirmed in [false, true] {
            let (db, r) = request()?;
            let home = tempfile::tempdir()?;
            let mut s = selection();
            s.backups = vec![hit("other").item_ref];
            let mut job = Job::launch(&db, home.path(), &r, s, |_, _| {
                let mut cmd = Command::new("/bin/sleep");
                cmd.arg("60");
                Ok(cmd)
            })?;
            job.stall = Some(std::thread::spawn(move || Ok(confirmed)));
            while !job.stall.as_ref().unwrap().is_finished() {
                std::thread::yield_now()
            }
            let result = job.poll(&db, home.path())?;
            assert_eq!(matches!(result, Progress::Retrying(_)), confirmed);
            assert_eq!(job.target() == hit("other").item_ref, confirmed);
        }
        Ok(())
    }
    #[test]
    fn stopped_queue_without_a_backup_frees_slot_and_preserves_retry() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        let mut entry = crate::batch::entries(&db)?.remove(0);
        entry.pick = crate::batch::Pick::new(crate::offers::Choice {
            source: "Slsk WAV".into(),
            label: "Test".into(),
            detail: String::new(),
            url: None,
            fetch: Some(selection()),
        });
        entry.set(&db, "running", "")?;
        let mut job = Job::launch(&db, home.path(), &r, selection(), |_, _| {
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("60");
            Ok(cmd)
        })?;
        job.batch = true;
        job.stall = Some(std::thread::spawn(|| Ok(true)));
        while !job.stall.as_ref().unwrap().is_finished() {
            std::thread::yield_now()
        }
        let mut slot = Some(job);
        let result = Job::tick(&mut slot, &db, home.path(), false).unwrap();
        assert!(result.contains("2 min"));
        assert!(slot.is_none());
        let saved = crate::batch::entries(&db)?.remove(0);
        assert_eq!(saved.state, "failed");
        assert_eq!(saved.pick.fetch(), Some(&selection()));
        assert!(queue::requests(&db)?[0].manual.is_none());
        Ok(())
    }

    #[test]
    fn exhausted_or_skipped_jobs_stop_without_publishing() -> Result<()> {
        for skip in [false, true] {
            let (db, r) = request()?;
            let home = tempfile::tempdir()?;
            let mut s = selection();
            s.backups = vec![hit("offline").item_ref];
            let mut slot = Some(Job::launch(&db, home.path(), &r, s, simulated_peer)?);
            if skip {
                crate::batch::entries(&db)?.remove(0).skip(&db)?;
                assert!(step(&mut slot, &db, home.path())?.contains("Manual only"));
            } else {
                assert!(step(&mut slot, &db, home.path())?.contains("2/2"));
                assert!(step(&mut slot, &db, home.path())?.contains("All 2 peers failed"));
            }
            assert!(slot.is_none());
            assert!(queue::requests(&db)?[0].manual.is_none());
        }
        Ok(())
    }
    #[test]
    fn preview_stale_and_invalid_targets_block_fetch() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        let mut preview = crate::transfers::Scheduler::new(&db, true)?;
        assert!(preview.tick(&db, home.path()).is_none());
        assert!(!home.path().join("Library").exists());
        let cmd = selection().command(home.path())?;
        let args = cmd
            .get_args()
            .map(|v| v.to_string_lossy())
            .collect::<Vec<_>>();
        assert_eq!(
            &args[3..],
            [
                "--format",
                "WAV",
                "--offer",
                "soulseek:42:0:peer:Test file.wav"
            ]
        );
        for invalid in [
            "--overwrite",
            "https://evilsoundcloud.com/x",
            "https://soundcloud.com/dj/sets/demo",
            "bandcamp:x",
        ] {
            assert!(
                Selection {
                    target: invalid.into(),
                    ..selection()
                }
                .command(home.path())
                .is_err()
            );
        }
        queue::snapshot(&db)?[0].toggle_excluded(&db)?;
        assert!(still_wanted(&db, &r).is_err());
        Ok(())
    }
    fn tone(path: &Path, opts: &[&str]) -> Result<()> {
        ensure!(
            rekord_ripper::media_command("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=1"
                ])
                .args(opts)
                .arg(path)
                .status()?
                .success(),
            "Cannot generate test tone"
        );
        Ok(())
    }
    #[test]
    fn aiff_fetch_checks_the_container_and_pcm_audio() -> Result<()> {
        let home = tempfile::tempdir()?;
        let s = Selection {
            target: "soulseek:42:0:peer:Test.aiff".into(),
            format: "AIFF".into(),
            ..selection()
        };
        let cmd = s.command(home.path())?;
        let args = cmd
            .get_args()
            .map(|v| v.to_string_lossy())
            .collect::<Vec<_>>();
        assert_eq!(
            &args[3..],
            ["--format", "AIFF", "--offer", s.target.as_str()]
        );
        for ext in ["aif", "AIFF"] {
            let audio = home.path().join(format!("track.{ext}"));
            tone(&audio, &["-f", "aiff", "-c:a", "pcm_s24be"])?;
            verify(&audio, &s)?;
        }
        let fake = home.path().join("wrong.aiff");
        tone(&fake, &["-f", "wav", "-c:a", "pcm_s16le"])?;
        assert!(verify(&fake, &s).is_err());
        let compressed = home.path().join("compressed.aiff");
        tone(&compressed, &["-f", "aiff", "-c:a", "pcm_alaw"])?;
        assert!(verify(&compressed, &s).is_err());
        Ok(())
    }
    #[test]
    fn verify_quality_from_file_not_name() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let flac = tmp.path().join("test.flac");
        tone(&flac, &[])?;
        verify(
            &flac,
            &Selection {
                format: "FLAC".into(),
                ..selection()
            },
        )?;
        for kbps in ["128", "320"] {
            let p = tmp.path().join(format!("{kbps}.mp3"));
            tone(&p, &["-b:a", &format!("{kbps}k")])?;
            assert_eq!(
                verify(
                    &p,
                    &Selection {
                        format: "MP3-320".into(),
                        ..selection()
                    }
                )
                .is_ok(),
                kbps == "320"
            );
        }
        let fake = tmp.path().join("mislabelled.flac");
        fs::copy(tmp.path().join("128.mp3"), &fake)?;
        let err = verify(
            &fake,
            &Selection {
                format: "FLAC".into(),
                ..selection()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("expected FLAC"), "got: {err}");
        assert!(err.contains(".flac mp3"), "got: {err}");
        assert!(err.contains("128 kbps"), "got: {err}");

        let float_wav = tmp.path().join("float32.wav");
        tone(&float_wav, &["-c:a", "pcm_f32le"])?;
        verify(
            &float_wav,
            &Selection {
                format: String::new(),
                ..selection()
            },
        )?;
        Ok(())
    }
    #[test]
    fn stable_download_binds_once_and_never_overwrites() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        let stage = tempfile::tempdir()?;
        let p = stage.path().join("Untitled.wav");
        tone(&p, &[])?;
        let dest = home.path().join("Documents/dj/Untitled.wav");
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(&dest, b"original")?;
        let save = || publish(&db, home.path(), &r, &selection(), stage.path());
        assert!(save().is_err());
        assert_eq!(fs::read(&dest)?, b"original");
        assert_eq!(queue::requests(&db)?[0].manual, None);
        fs::rename(&dest, dest.with_extension("old"))?;
        assert!(
            verify(
                &p,
                &Selection {
                    duration: 180,
                    ..selection()
                }
            )
            .is_err()
        );
        assert_eq!(save()?, dest);
        assert_eq!(fs::read(&dest)?, fs::read(p)?);
        let latest = &queue::requests(&db)?[0];
        assert_eq!(latest.manual.as_deref(), dest.to_str());
        assert!(still_wanted(&db, latest).is_err());
        Ok(())
    }
    fn mock_album() -> Selection {
        use crate::peer_album::{Album, Track};
        let tracks = ["01 Intro.wav", "02 Single.wav", "03 Outro.wav"].map(|name| Track {
            name: name.into(),
            target: format!(r"soulseek:42:0:peer:A\Release\{name}"),
            seconds: 1,
        });
        Selection {
            target: tracks[1].target.clone(),
            album: Some(Album {
                folder: "Release".into(),
                tracks: tracks.into(),
            }),
            ..selection()
        }
    }
    fn song(s: &Selection, temp: &Path) -> Result<Command> {
        assert!(s.album.is_none());
        assert!(s.backups.is_empty());
        tone(&temp.join("returned.wav"), &[])?;
        Ok(Command::new("/usr/bin/true"))
    }
    #[test]
    fn peer_album_restarts_on_missing_track_and_binds_the_selected_single() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        let home = home.path();
        let albums = home.join("Documents/albums");
        fs::create_dir_all(&albums)?;
        let mut entry = crate::batch::entries(&db)?.remove(0);
        let choice = crate::offers::Choice {
            source: "Slsk album".into(),
            label: "Release".into(),
            detail: String::new(),
            url: None,
            fetch: Some(mock_album()),
        };
        entry.pick = crate::batch::Pick::new(choice);
        entry.set(&db, "queued", "")?;
        let mut slot = crate::batch::next(&db, home, true, song)?;
        assert!(slot.as_ref().unwrap().target().ends_with("01 Intro.wav"));
        assert!(step(&mut slot, &db, home)?.contains("2/3"));
        assert_eq!(slot.as_ref().unwrap().target(), mock_album().target);
        assert_eq!(fs::read_dir(&albums)?.count(), 0);
        assert_eq!(queue::requests(&db)?[0].manual, None);
        drop(slot);
        // Simulate quitting during track 2 and recovering the durable queue.
        db.0.execute("UPDATE batch SET state='queued' WHERE state='running'", [])?;
        let mut slot = crate::batch::next(&db, home, true, song)?;
        assert_eq!(slot.as_ref().unwrap().target(), mock_album().target);
        assert!(step(&mut slot, &db, home)?.contains("3/3"));
        let active: String = db.0.query_row(
            "SELECT json_extract(pick,'$.album_active') FROM batch",
            [],
            |r| r.get(0),
        )?;
        assert!(active.ends_with("03 Outro.wav"));
        assert_eq!(fs::read_dir(&albums)?.count(), 0);
        assert!(step(&mut slot, &db, home)?.contains("Saved 3 tracks"));
        assert!(slot.is_none());
        let dest = albums.join("Release");
        assert_eq!(fs::read_dir(&dest)?.count(), 3);
        assert!(!home.join("Documents/dj").exists());
        assert_eq!(
            queue::requests(&db)?[0].manual.as_deref(),
            dest.join("02 Single.wav").to_str()
        );
        assert_eq!(
            db.0.query_row("SELECT state FROM batch", [], |r| r.get::<_, String>(0))?,
            "saved"
        );
        assert!(Job::launch(&db, home, &r, mock_album(), song).is_err());
        Ok(())
    }

    #[test]
    fn album_collision_at_publish_keeps_both_directories_intact() -> Result<()> {
        let (db, r) = request()?;
        let home = tempfile::tempdir()?;
        let dest = home.path().join("Documents/albums/Release");
        fs::create_dir_all(dest.parent().unwrap())?;
        let mut job = Some(Job::launch(&db, home.path(), &r, mock_album(), song)?);
        let stage = job.as_ref().unwrap().album.as_ref().unwrap().stage.clone();
        step(&mut job, &db, home.path())?;
        step(&mut job, &db, home.path())?;
        fs::create_dir(&dest)?;
        fs::write(dest.join("original.wav"), b"original")?;
        assert!(step(&mut job, &db, home.path())?.contains("Cannot move"));
        assert_eq!(fs::read(dest.join("original.wav"))?, b"original");
        assert_eq!(fs::read_dir(&stage)?.count(), 3);
        assert_eq!(queue::requests(&db)?[0].manual, None);
        fs::rename(&dest, dest.with_file_name("older"))?;
        let mut job = Some(Job::launch(&db, home.path(), &r, mock_album(), |_, _| {
            panic!("redownload")
        })?);
        assert!(
            Job::tick(&mut job, &db, home.path(), false)
                .unwrap()
                .contains("Saved 3 tracks")
        );
        assert_eq!(fs::read_dir(&dest)?.count(), 3);
        Ok(())
    }
}
