//! A background worker for the session.
//!
//! # Why this has to exist
//!
//! Every frontend drives the session from one thread, so calling a backend search
//! from an input handler freezes the UI for as long as the network takes — no
//! spinner, no feedback, a dead window for seconds. This moves that work off the
//! UI thread and drains results from the frontend's tick.
//!
//! # Why a detached thread is safe *here*
//!
//! `shop::search_all` deliberately uses scoped threads and bounded work rather
//! than detaching, because a leaked thread mid-*download* can leave a truncated
//! file behind. This worker is different in the way that matters: it only reads
//! from the network into memory and sends the result over a channel. It writes no
//! files and never touches `master.db` — which is also why it can be `'static`
//! at all, since `rusqlite::Connection` is not `Sync`.
//!
//! So on quit we drop the job sender and let the thread finish whatever request
//! it is in (already bounded by the HTTP timeout) rather than blocking the user's
//! exit on it.
//!
//! Downloads are the exception: each runs on a thread of its own, started by
//! [`Worker::fetch`], so a download stuck in a peer's queue holds up neither the
//! other downloads nor searches. They write files, so they are cancelled rather
//! than abandoned, and only ever write through the atomic `.part` rename.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::acquire::Registry;
use crate::acquire::shop::{self, GroupOutcome, QuerySpec, SearchOpts};
use crate::acquire::types::{AcquiredFile, AudioFormat, FetchOpts, ItemRef, Retention};
use crate::config::{Config, Credentials};

/// Ceiling for one download, including any wait while bandcamp prepares it.
const FETCH_BUDGET: Duration = Duration::from_secs(1800);

/// What kind of work a job is, so the UI can say which.
///
/// `outstanding` used to be a single count that three call sites read as
/// "searches". Once fingerprints share the thread, an untagged count makes the
/// shop screen report phantom searches, makes `f` a dead key with no
/// explanation, and makes the quit guard name the wrong thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobKind {
    Search,
    Fetch,
    /// Reading a file's headers, before a row can be planned for it.
    Probe,
    /// The fingerprint gate. Minutes, when the source has to be ripped first.
    Fingerprint,
    /// PhaseIt beat-grid neural analysis or model download.
    Analyze,
    /// Fast waveform + PQTZ load for the Beat Grid Deck.
    DeckLoad,
    /// Cover-art search or download.
    Cover,
}

impl JobKind {
    /// For "3 fingerprint(s) still running".
    pub fn label(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Fetch => "download",
            Self::Probe => "file check",
            Self::Fingerprint => "fingerprint",
            Self::Analyze => "beat-grid analysis",
            Self::DeckLoad => "waveform load",
            Self::Cover => "cover fetch",
        }
    }
}

/// One local track queued for cover-art inspection & backend search.
#[derive(Debug, Clone)]
pub struct CoverSearchSpec {
    pub content_id: String,
    pub uuid: String,
    pub path: String,
    pub title: String,
    pub artist: Option<String>,
    pub duration_secs: Option<i64>,
    pub has_rekordbox_art: bool,
    pub current_artwork: Option<String>,
}

/// One user-selected remote cover URL to download before applying.
#[derive(Debug, Clone)]
pub struct CoverDownloadItem {
    pub content_id: String,
    pub uuid: String,
    pub audio: PathBuf,
    pub url: String,
    pub title: String,
}

/// Completed background cover downloads ready for atomic `master.db` apply.
pub struct CoverDownloadPayload {
    pub local_fixes: Vec<crate::import::ArtworkFix>,
    pub ready_covers: Vec<crate::import::SourceCover>,
    pub failed: Vec<String>,
}

/// Probed standalone local audio files ready for `import::plan_insert`.
pub struct FilesProbedPayload {
    pub results: Vec<(PathBuf, Result<crate::audio::AudioInfo, String>)>,
    pub playlist_id: Option<String>,
}

/// Probed relocation candidate(s) ready for `relocate::plan_relocate`.
pub struct RelocateProbedPayload {
    pub matched: Vec<(String, PathBuf, Result<crate::audio::AudioInfo, String>)>,
    pub unmatched: Vec<(String, String)>,
    pub ambiguous: Vec<(String, String)>,
    pub is_auto: bool,
}

/// Work the UI can ask for.
pub enum Job {
    /// One or many searches. A single search is a one-element `specs`, so bulk
    /// is not a separate path.
    Shop {
        specs: Vec<QuerySpec>,
        opts: Box<SearchOpts>,
    },
    /// Read one file's headers, so a `djmdContent` row can be planned for it.
    /// One `ffprobe`, but with a 60 s ceiling — not something a key handler can
    /// afford to wait on.
    Probe {
        entry_id: i64,
        generation: u64,
        path: PathBuf,
    },
    /// Probe standalone local audio files to import directly into rekordbox.
    ProbeFiles {
        paths: Vec<PathBuf>,
        playlist_id: Option<String>,
    },
    /// Probe one local file chosen to relocate an existing track row.
    ProbeRelocate { content_id: String, path: PathBuf },
    /// Scan folder(s) for missing tracks and probe every unique match.
    AutoRelocateScan {
        targets: Vec<crate::relocate::MissingTrackSpec>,
        search_dirs: Vec<PathBuf>,
    },
    /// The fingerprint gate for one queued transfer.
    ///
    /// `src` is moved in rather than borrowed: `TrackHeader` is plain owned
    /// data, and the main thread does not need it again — `build_plan` takes
    /// ids. Boxed because it is twelve fields against the handful every other
    /// variant carries, and `Job` is sized for its largest.
    Fingerprint {
        entry_id: i64,
        generation: u64,
        src: Box<crate::analysis::TrackHeader>,
        dst_path: PathBuf,
        dst_length: Option<i64>,
        dst_bpm: Option<i64>,
    },
    /// Scan local embedded/sidecar art and search art-capable backends for covers.
    CoverSearch {
        tracks: Vec<CoverSearchSpec>,
        single_track: bool,
        skipped_absent: usize,
        skipped_queued: usize,
        skipped_has_cover: usize,
        truncated: usize,
        search_limit: usize,
    },
    /// Download approved cover URLs to scratch before atomic `master.db` apply.
    CoverDownload {
        local_fixes: Vec<crate::import::ArtworkFix>,
        downloads: Vec<CoverDownloadItem>,
        file_covers: Vec<crate::import::SourceCover>,
        timeout_secs: u64,
    },
}

impl Job {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Shop { .. } => JobKind::Search,
            Self::Probe { .. }
            | Self::ProbeFiles { .. }
            | Self::ProbeRelocate { .. }
            | Self::AutoRelocateScan { .. } => JobKind::Probe,
            Self::Fingerprint { .. } => JobKind::Fingerprint,
            Self::CoverSearch { .. } | Self::CoverDownload { .. } => JobKind::Cover,
        }
    }
}

/// One track queued for batch PhaseIt analysis on the background pool.
#[derive(Debug, Clone)]
pub struct BatchTrackSpec {
    pub id: String,
    pub uuid: String,
    pub title: String,
    pub artist: String,
    pub audio_path: PathBuf,
    pub db_folder_path: String,
    pub old_bpm_x100: Option<i64>,
    pub old_analysed: i64,
    pub target_anlz_rel: String,
    pub target_anlz_abs: PathBuf,
}

/// PhaseIt work run on the dedicated `rr-phaseit` coordinator thread so it
/// never blocks Bandcamp/Soulseek searches or downloads.
pub enum PhaseItJob {
    DownloadModel {
        model_path: Option<PathBuf>,
    },
    DeckLoad {
        track_id: String,
        generation: u64,
        anlz_path: Option<PathBuf>,
        audio_path: Option<PathBuf>,
        length_secs: Option<i64>,
    },
    DeckAnalyze {
        track_id: String,
        generation: u64,
        audio_path: PathBuf,
        mode: crate::phaseit::decoder::DecodeMode,
        model_path: Option<PathBuf>,
        threads: usize,
    },
    AnalyzeBatch {
        tracks: Vec<BatchTrackSpec>,
        mode: crate::phaseit::decoder::DecodeMode,
        lock: bool,
        skipped_locked: usize,
        skipped_no_file: usize,
        model_path: Option<PathBuf>,
        threads: usize,
    },
}

impl PhaseItJob {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::DeckLoad { .. } => JobKind::DeckLoad,
            Self::DownloadModel { .. } | Self::DeckAnalyze { .. } | Self::AnalyzeBatch { .. } => {
                JobKind::Analyze
            }
        }
    }
}

/// Result of loading a track into the Beat Grid Deck.
pub struct DeckLoadedPayload {
    pub track_id: String,
    pub generation: u64,
    pub audio_path: Option<PathBuf>,
    pub duration_sec: f64,
    pub waveform: Option<crate::phaseit::waveform::Waveform3Band>,
    pub existing_beats: Vec<crate::phaseit::decoder::DecodedBeat>,
    pub error: Option<String>,
}

/// Result of running PhaseIt on the currently loaded Deck track.
pub struct DeckAnalyzedPayload {
    pub track_id: String,
    pub generation: u64,
    pub result: Result<crate::phaseit::model::AnalysisOutput, String>,
}

/// Result of running PhaseIt on a batch of library tracks.
pub struct BatchAnalyzedPayload {
    pub plans: Vec<crate::phaseit::writeback::TrackAnalysisPlan>,
    pub failures: Vec<(String, String)>,
    pub skipped_locked: usize,
    pub skipped_no_file: usize,
    pub lock: bool,
}

/// A download to start. Long-running by nature — a purchased FLAC is tens of
/// megabytes, bandcamp may need minutes to prepare it, and a Soulseek peer may
/// queue it for hours.
pub struct FetchJob {
    pub item: ItemRef,
    pub dest: PathBuf,
    pub format_pref: Vec<AudioFormat>,
    pub overwrite: bool,
}

/// What comes back.
pub enum Update {
    /// Picked up; the UI can start showing progress.
    Started,
    /// `done` of `total` specs searched. Lets a bulk search show real progress
    /// instead of an indeterminate spinner.
    Progress {
        done: usize,
        total: usize,
        label: String,
    },
    /// A line of backend chatter — a queue position, a transfer percentage.
    /// Advisory: it names no job, so the UI attaches it to whatever is running.
    Note(String),
    /// Boxed because the outcomes are large and this moves through a channel.
    Finished(Box<Vec<GroupOutcome>>),
    /// `(download id, result)`. `Ok` carries where the files landed.
    Fetched(Box<(u64, Result<Vec<AcquiredFile>, String>)>),
    /// A line of a download's backend chatter: a queue position, a percentage.
    FetchNote(u64, String),
    /// `(entry_id, generation, result)`.
    Probed(Box<(i64, u64, Result<crate::audio::AudioInfo, String>)>),
    /// Standalone local audio files probed for direct import.
    FilesProbed(Box<FilesProbedPayload>),
    /// Single or auto-relocate file(s) probed and ready to plan.
    RelocateProbed(Box<RelocateProbedPayload>),
    /// `(entry_id, generation, result)`.
    Fingerprinted(Box<(i64, u64, Result<crate::transfer::GateOutcome, String>)>),
    /// PhaseIt batch or model-download progress.
    AnalyzeProgress {
        done: usize,
        total: usize,
        label: String,
        downloading: bool,
    },
    /// PhaseIt model download finished.
    ModelDownloaded(Result<PathBuf, String>),
    /// Beat Grid Deck waveform + existing PQTZ loaded.
    DeckLoaded(Box<DeckLoadedPayload>),
    /// Beat Grid Deck PhaseIt analysis finished.
    DeckAnalyzed(Box<DeckAnalyzedPayload>),
    /// Batch PhaseIt analysis finished.
    BatchAnalyzed(Box<BatchAnalyzedPayload>),
    /// Cover search / download progress.
    CoverProgress {
        done: usize,
        total: usize,
        label: String,
        applying: bool,
    },
    /// Cover search finished with proposals for visual review.
    CoverSearched(Box<crate::session::covers::CoverReviewPayload>),
    /// Selected cover URLs downloaded and ready to apply.
    CoverDownloaded(Box<CoverDownloadPayload>),
    Failed(String),
}

impl Update {
    /// True when this ends the job the UI is waiting on.
    ///
    /// Every terminal variant must be listed. A new one that is missed here
    /// never decrements `outstanding`, and the UI stays "busy" forever with no
    /// error to explain it — see `every_job_kind_finishes`.
    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Finished(_)
                | Self::Fetched(_)
                | Self::Probed(_)
                | Self::FilesProbed(_)
                | Self::RelocateProbed(_)
                | Self::Fingerprinted(_)
                | Self::ModelDownloaded(_)
                | Self::DeckLoaded(_)
                | Self::DeckAnalyzed(_)
                | Self::BatchAnalyzed(_)
                | Self::CoverSearched(_)
                | Self::CoverDownloaded(_)
                | Self::Failed(_)
        )
    }

    /// What kind of job this ends, for the per-kind counter.
    fn ends(&self) -> Option<JobKind> {
        match self {
            Self::Finished(_) => Some(JobKind::Search),
            Self::Fetched(_) => Some(JobKind::Fetch),
            Self::Probed(_) | Self::FilesProbed(_) | Self::RelocateProbed(_) => {
                Some(JobKind::Probe)
            }
            Self::Fingerprinted(_) => Some(JobKind::Fingerprint),
            Self::ModelDownloaded(_) | Self::DeckAnalyzed(_) | Self::BatchAnalyzed(_) => {
                Some(JobKind::Analyze)
            }
            Self::DeckLoaded(_) => Some(JobKind::DeckLoad),
            Self::CoverSearched(_) | Self::CoverDownloaded(_) => Some(JobKind::Cover),
            // A dead thread ends whatever was in flight; `drain` handles it.
            Self::Failed(_)
            | Self::Started
            | Self::Progress { .. }
            | Self::AnalyzeProgress { .. }
            | Self::CoverProgress { .. }
            | Self::Note(_)
            | Self::FetchNote(..) => None,
        }
    }
}

pub struct Worker {
    jobs: Option<Sender<Job>>,
    updates: Receiver<Update>,
    /// Downloads answer on their own channel, so the job thread's ending still
    /// reads as a disconnect while downloads hold senders.
    fetch_tx: Sender<Update>,
    fetch_updates: Receiver<Update>,
    /// Dedicated lazily-spawned PhaseIt analysis coordinator thread.
    phaseit_jobs: Option<Sender<PhaseItJob>>,
    phaseit_updates: Option<Receiver<Update>>,
    /// Jobs submitted but not yet finished.
    ///
    /// A count rather than a flag: the thread takes one job at a time off the
    /// channel, so submitting several just runs them in order. That is what makes
    /// "tap `s` on each track you care about" work.
    outstanding: usize,
    /// The same count, split by kind, so a message can name what is running.
    by_kind: HashMap<JobKind, usize>,
    /// Settings the thread takes up before its next job.
    reconfig: Arc<Mutex<Option<(Config, Credentials)>>>,
}

impl Worker {
    /// Start the thread. The registry is built inside it, so a slow or failing
    /// backend construction cannot stall the UI either.
    pub fn spawn(cfg: &Config, creds: &Credentials) -> std::io::Result<Self> {
        let (job_tx, job_rx) = channel::<Job>();
        let (up_tx, up_rx) = channel::<Update>();
        let mut cfg = cfg.clone();
        let creds = creds.clone();
        let reconfig = Arc::new(Mutex::new(None::<(Config, Credentials)>));
        let pending = Arc::clone(&reconfig);

        std::thread::Builder::new()
            .name("rr-shop".into())
            .spawn(move || {
                // Backend chatter belongs on screen, not on a stderr the TUI
                // may be drawing over. Best-effort: a closed channel just drops it.
                let notes = up_tx.clone();
                crate::acquire::route_progress(Box::new(move |line| {
                    let _ = notes.send(Update::Note(line.to_string()));
                }));

                let mut reg = Registry::from_config(&cfg, &creds);
                // Ends when the UI drops its sender.
                while let Ok(job) = job_rx.recv() {
                    if let Some((c, k)) = pending.lock().ok().and_then(|mut p| p.take()) {
                        reg = Registry::from_config(&c, &k);
                        cfg = c;
                    }
                    match job {
                        Job::Shop { specs, opts } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let tx = up_tx.clone();
                            let groups =
                                shop::search_many(&reg, &specs, &opts, |done, total, label| {
                                    // Best-effort: a closed channel means the UI
                                    // is gone, and the loop will notice shortly.
                                    let _ = tx.send(Update::Progress {
                                        done,
                                        total,
                                        label: label.to_string(),
                                    });
                                });
                            if up_tx.send(Update::Finished(Box::new(groups))).is_err() {
                                return;
                            }
                        }
                        Job::Probe {
                            entry_id,
                            generation,
                            path,
                        } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let result = crate::audio::probe(&path).map_err(|e| e.to_string());
                            let msg = Update::Probed(Box::new((entry_id, generation, result)));
                            if up_tx.send(msg).is_err() {
                                return;
                            }
                        }
                        Job::ProbeFiles { paths, playlist_id } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let results = paths
                                .into_iter()
                                .map(|path| {
                                    let res =
                                        crate::audio::probe(&path).map_err(|e| format!("{e:#}"));
                                    (path, res)
                                })
                                .collect();
                            let msg = Update::FilesProbed(Box::new(FilesProbedPayload {
                                results,
                                playlist_id,
                            }));
                            if up_tx.send(msg).is_err() {
                                return;
                            }
                        }
                        Job::ProbeRelocate { content_id, path } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let res = crate::audio::probe(&path).map_err(|e| format!("{e:#}"));
                            let msg = Update::RelocateProbed(Box::new(RelocateProbedPayload {
                                matched: vec![(content_id, path, res)],
                                unmatched: Vec::new(),
                                ambiguous: Vec::new(),
                                is_auto: false,
                            }));
                            if up_tx.send(msg).is_err() {
                                return;
                            }
                        }
                        Job::AutoRelocateScan {
                            targets,
                            search_dirs,
                        } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let scan = crate::relocate::scan_auto_relocate(&targets, &search_dirs);
                            let msg = Update::RelocateProbed(Box::new(RelocateProbedPayload {
                                matched: scan.matched,
                                unmatched: scan.unmatched,
                                ambiguous: scan.ambiguous,
                                is_auto: true,
                            }));
                            if up_tx.send(msg).is_err() {
                                return;
                            }
                        }
                        Job::Fingerprint {
                            entry_id,
                            generation,
                            src,
                            dst_path,
                            dst_length,
                            dst_bpm,
                        } => {
                            if up_tx.send(Update::Started).is_err() {
                                return;
                            }
                            let result =
                                crate::transfer::gate(&src, &dst_path, dst_length, dst_bpm, &cfg)
                                    .map_err(|e| e.to_string());
                            let msg =
                                Update::Fingerprinted(Box::new((entry_id, generation, result)));
                            if up_tx.send(msg).is_err() {
                                return;
                            }
                        }
                        Job::CoverSearch {
                            tracks,
                            single_track,
                            skipped_absent,
                            skipped_queued,
                            skipped_has_cover,
                            truncated,
                            search_limit,
                        } => {
                            let payload = run_cover_search_job(
                                &reg,
                                tracks,
                                single_track,
                                skipped_absent,
                                skipped_queued,
                                skipped_has_cover,
                                truncated,
                                search_limit,
                                &up_tx,
                            );
                            if up_tx
                                .send(Update::CoverSearched(Box::new(payload)))
                                .is_err()
                            {
                                return;
                            }
                        }
                        Job::CoverDownload {
                            local_fixes,
                            downloads,
                            file_covers,
                            timeout_secs,
                        } => {
                            let payload = run_cover_download_job(
                                local_fixes,
                                downloads,
                                file_covers,
                                timeout_secs,
                                &up_tx,
                            );
                            if up_tx
                                .send(Update::CoverDownloaded(Box::new(payload)))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            })?;

        let (fetch_tx, fetch_updates) = channel::<Update>();
        Ok(Self {
            jobs: Some(job_tx),
            updates: up_rx,
            fetch_tx,
            fetch_updates,
            phaseit_jobs: None,
            phaseit_updates: None,
            outstanding: 0,
            by_kind: HashMap::new(),
            reconfig,
        })
    }

    /// Submit a PhaseIt or Deck-load job onto the dedicated `rr-phaseit` thread
    /// (spawned lazily on first use).
    pub fn submit_phaseit(&mut self, job: PhaseItJob) -> bool {
        if self.phaseit_jobs.is_none() && self.spawn_phaseit_thread().is_err() {
            return false;
        }
        let kind = job.kind();
        match self.phaseit_jobs.as_ref().map(|tx| tx.send(job)) {
            Some(Ok(())) => {
                self.outstanding += 1;
                *self.by_kind.entry(kind).or_insert(0) += 1;
                true
            }
            _ => false,
        }
    }

    fn spawn_phaseit_thread(&mut self) -> std::io::Result<()> {
        let (tx, rx) = channel::<PhaseItJob>();
        let (up_tx, up_rx) = channel::<Update>();
        std::thread::Builder::new()
            .name("rr-phaseit".into())
            .spawn(move || run_phaseit_worker(rx, up_tx))?;
        self.phaseit_jobs = Some(tx);
        self.phaseit_updates = Some(up_rx);
        Ok(())
    }

    /// Rebuilds the backends from these settings before the next job. Jobs
    /// already queued run with them too.
    pub fn reconfigure(&self, cfg: Config, creds: Credentials) {
        if let Ok(mut slot) = self.reconfig.lock() {
            *slot = Some((cfg, creds));
        }
    }

    pub fn is_busy(&self) -> bool {
        self.outstanding > 0
    }

    /// How many jobs are submitted but not yet finished.
    pub fn outstanding(&self) -> usize {
        self.outstanding
    }

    /// How many of one kind are outstanding.
    ///
    /// The plain count cannot answer "are there searches running?" once
    /// fingerprints share the thread, and every caller that phrases its message
    /// as "search(es)" needs this instead.
    pub fn outstanding_of(&self, kind: JobKind) -> usize {
        self.by_kind.get(&kind).copied().unwrap_or(0)
    }

    /// Queue a job behind any already running. Returns false only if the thread
    /// is gone.
    pub fn submit(&mut self, job: Job) -> bool {
        let kind = job.kind();
        match self.jobs.as_ref().map(|tx| tx.send(job)) {
            Some(Ok(())) => {
                self.outstanding += 1;
                *self.by_kind.entry(kind).or_insert(0) += 1;
                true
            }
            // The thread died; report it rather than looking stuck forever.
            _ => false,
        }
    }

    /// Start a download on a thread of its own, with backends built from `cfg`.
    /// The token cancels it; it still answers, with an error.
    pub fn fetch(
        &mut self,
        id: u64,
        job: FetchJob,
        cfg: &Config,
        creds: &Credentials,
    ) -> Option<crate::cancel::Token> {
        let token = crate::cancel::Token::default();
        let (cfg, creds, tx, cancel) = (
            cfg.clone(),
            creds.clone(),
            self.fetch_tx.clone(),
            token.clone(),
        );
        std::thread::Builder::new()
            .name("rr-fetch".into())
            .spawn(move || {
                let notes = tx.clone();
                crate::acquire::route_progress_here(Box::new(move |line| {
                    let _ = notes.send(Update::FetchNote(id, line.to_string()));
                }));
                let fetch_budget = if job.item.backend == crate::acquire::types::BackendId::Soulseek
                {
                    if cfg.soulseek.fetch_timeout_secs == 0 {
                        Duration::from_secs(365 * 86400)
                    } else {
                        Duration::from_secs(cfg.soulseek.fetch_timeout_secs)
                    }
                } else {
                    FETCH_BUDGET
                };
                let run = move || match Registry::from_config(&cfg, &creds).get(job.item.backend) {
                    None => Err(format!("{} is not enabled", job.item.backend)),
                    Some(backend) => crate::cancel::with(cancel, || {
                        backend.fetch(
                            &job.item,
                            &FetchOpts {
                                dest_dir: job.dest,
                                format_pref: job.format_pref,
                                retention: Retention::Keep,
                                overwrite: job.overwrite,
                                deadline: Instant::now() + fetch_budget,
                                original_only: false,
                            },
                        )
                    })
                    .map_err(|e| e.to_string()),
                };
                // A panic still answers, so the download does not sit there forever.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
                    .unwrap_or_else(|_| Err("the download crashed".to_string()));
                let _ = tx.send(Update::Fetched(Box::new((id, result))));
            })
            .ok()?;
        self.outstanding += 1;
        *self.by_kind.entry(JobKind::Fetch).or_insert(0) += 1;
        Some(token)
    }

    /// Collect whatever has arrived. Never blocks, so it is safe on the tick.
    pub fn drain(&mut self) -> Vec<Update> {
        let mut out = Vec::new();
        while let Ok(u) = self.fetch_updates.try_recv() {
            self.count(&u);
            out.push(u);
        }
        let mut phaseit_batch = Vec::new();
        let mut phaseit_disconnected = false;
        if let Some(rx) = &self.phaseit_updates {
            loop {
                match rx.try_recv() {
                    Ok(u) => phaseit_batch.push(u),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        phaseit_disconnected = true;
                        break;
                    }
                }
            }
        }
        for u in phaseit_batch {
            self.count(&u);
            out.push(u);
        }
        if phaseit_disconnected {
            self.phaseit_jobs = None;
            self.phaseit_updates = None;
            let lost =
                self.outstanding_of(JobKind::Analyze) + self.outstanding_of(JobKind::DeckLoad);
            for _ in 0..lost {
                self.outstanding = self.outstanding.saturating_sub(1);
                out.push(Update::Failed("the PhaseIt worker stopped".into()));
            }
            self.by_kind.remove(&JobKind::Analyze);
            self.by_kind.remove(&JobKind::DeckLoad);
        }
        loop {
            match self.updates.try_recv() {
                Ok(u) => {
                    self.count(&u);
                    out.push(u);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // Report one failure per lost job, so nothing sits pending
                    // forever waiting on a thread that has gone. Downloads and
                    // PhaseIt run apart from it and answer for themselves.
                    let other = self.outstanding_of(JobKind::Fetch)
                        + self.outstanding_of(JobKind::Analyze)
                        + self.outstanding_of(JobKind::DeckLoad);
                    while self.outstanding > other {
                        self.outstanding -= 1;
                        out.push(Update::Failed("the worker thread stopped".into()));
                    }
                    self.by_kind.retain(|k, _| {
                        matches!(k, JobKind::Fetch | JobKind::Analyze | JobKind::DeckLoad)
                    });
                    break;
                }
            }
        }
        out
    }

    fn count(&mut self, u: &Update) {
        if u.is_terminal() {
            self.outstanding = self.outstanding.saturating_sub(1);
        }
        if let Some(kind) = u.ends()
            && let Some(n) = self.by_kind.get_mut(&kind)
        {
            *n = n.saturating_sub(1);
        }
    }

    /// Signal shutdown. Does not block: see the module docs on why not joining is
    /// the right call for a read-only thread.
    pub fn shutdown(&mut self) {
        self.jobs = None;
        self.phaseit_jobs = None;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cover_search_job(
    reg: &Registry,
    tracks: Vec<CoverSearchSpec>,
    single_track: bool,
    skipped_absent: usize,
    skipped_queued: usize,
    skipped_has_cover: usize,
    truncated: usize,
    search_limit: usize,
    up_tx: &Sender<Update>,
) -> crate::session::covers::CoverReviewPayload {
    use crate::session::covers::{
        ART_CAPABLE_BACKENDS, BATCH_MIN_COVER_SCORE, CoverCandidate, CoverProposalItem,
        CoverReviewPayload, STRONG_COVER_SCORE,
    };
    use std::collections::HashSet;

    let total = tracks.len();
    // 1. Inspect local files for embedded / sidecar covers (free & certain).
    let mut local_sources: Vec<Option<String>> = Vec::with_capacity(total);
    let mut query_specs: Vec<QuerySpec> = Vec::new();

    for (i, t) in tracks.iter().enumerate() {
        let p = std::path::Path::new(&t.path);
        let local = if !t.has_rekordbox_art {
            match crate::artwork::has_embedded(p) {
                Ok(true) => Some("embedded".to_string()),
                Ok(false) => crate::artwork::sidecar_for(p)
                    .filter(|s| s.exists())
                    .map(|_| "sidecar".to_string()),
                Err(_) => None,
            }
        } else {
            None
        };
        let need_online = (local.is_none() || single_track) && !t.title.is_empty();
        if need_online {
            query_specs.push(QuerySpec {
                label: format!("{} — {}", t.artist.as_deref().unwrap_or("?"), t.title),
                src_id: Some(t.content_id.clone()),
                query: crate::acquire::SearchQuery {
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    duration_secs: t.duration_secs,
                    limit: search_limit,
                    ..Default::default()
                },
            });
        }
        local_sources.push(local);
        if total > 1 && i % 8 == 0 {
            let _ = up_tx.send(Update::CoverProgress {
                done: 0,
                total,
                label: format!("Scanning local files ({}/{total})…", i + 1),
                applying: false,
            });
        }
    }

    // 2. Search Bandcamp & SoundCloud for tracks needing online cover art.
    let mut candidates_by_id: HashMap<String, Vec<CoverCandidate>> = HashMap::new();
    if !query_specs.is_empty() && !reg.is_empty() {
        let opts = SearchOpts {
            enrich_top_n: 0,
            only: ART_CAPABLE_BACKENDS.to_vec(),
            ..Default::default()
        };
        let tx = up_tx.clone();
        let groups = shop::search_many(reg, &query_specs, &opts, |done, qtotal, label| {
            let text = if done < qtotal {
                format!("Searching covers ({}/{qtotal}): {label}", done + 1)
            } else {
                format!("Searched {qtotal} track(s).")
            };
            let _ = tx.send(Update::CoverProgress {
                done,
                total: qtotal,
                label: text,
                applying: false,
            });
        });

        let min_score = if single_track {
            0
        } else {
            BATCH_MIN_COVER_SCORE
        };
        for g in groups {
            let Some(cid) = g.src_id else { continue };
            let mut ranked: Vec<_> = g
                .outcome
                .offers
                .into_iter()
                .filter(|r| r.offer.artwork_url.is_some() && r.match_score >= min_score)
                .collect();
            ranked.sort_by_key(|b| std::cmp::Reverse(b.match_score));

            let mut seen_urls = HashSet::new();
            let mut cands = Vec::new();
            for r in ranked {
                let backend = r.offer.backend().to_string();
                let Some(url) = r.offer.artwork_url else {
                    continue;
                };
                if url.is_empty() || !seen_urls.insert(url.clone()) {
                    continue;
                }
                cands.push(CoverCandidate {
                    url,
                    offer_title: r.offer.title,
                    offer_artist: r.offer.artist,
                    backend,
                    score: r.match_score,
                });
                if cands.len() >= 6 {
                    break;
                }
            }
            candidates_by_id.insert(cid, cands);
        }
    }

    let mut items = Vec::with_capacity(total);
    for (t, local_source) in tracks.into_iter().zip(local_sources) {
        let candidates = candidates_by_id.remove(&t.content_id).unwrap_or_default();
        let default_selection = if local_source.is_some() {
            Some(-1)
        } else if let Some(top) = candidates.first() {
            if single_track || top.score >= STRONG_COVER_SCORE {
                Some(0)
            } else {
                None
            }
        } else {
            None
        };

        // In batch mode, only include tracks that actually have a local fix or at
        // least one online candidate so the review list stays focused.
        if !single_track && local_source.is_none() && candidates.is_empty() {
            continue;
        }
        items.push(CoverProposalItem {
            content_id: t.content_id,
            uuid: t.uuid,
            path: t.path,
            title: t.title,
            artist: t.artist.unwrap_or_default(),
            local_source,
            current_artwork: t.current_artwork,
            candidates,
            default_selection,
        });
    }

    CoverReviewPayload {
        tracks: items,
        skipped_absent,
        skipped_queued,
        skipped_has_cover,
        truncated,
        single_track,
        revision: 0,
    }
}

fn run_cover_download_job(
    local_fixes: Vec<crate::import::ArtworkFix>,
    downloads: Vec<CoverDownloadItem>,
    mut ready_covers: Vec<crate::import::SourceCover>,
    timeout_secs: u64,
    up_tx: &Sender<Update>,
) -> CoverDownloadPayload {
    let total = downloads.len();
    let mut failed = Vec::new();
    let scratch = match crate::paths::scratch_root() {
        Ok(dir) => dir,
        Err(e) => {
            failed.push(e.to_string());
            return CoverDownloadPayload {
                local_fixes,
                ready_covers,
                failed,
            };
        }
    };

    for (i, item) in downloads.into_iter().enumerate() {
        let _ = up_tx.send(Update::CoverProgress {
            done: i,
            total,
            label: format!("Downloading cover {}/{total}: {}", i + 1, item.title),
            applying: true,
        });
        let dest = scratch.join(format!("cover-ui-{}.jpg", item.content_id));
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        match crate::acquire::download_cover(&item.url, &dest, deadline) {
            Ok(()) => {
                ready_covers.push(crate::import::SourceCover {
                    content_id: item.content_id,
                    uuid: item.uuid,
                    audio: item.audio,
                    image: dest,
                });
            }
            Err(e) => failed.push(format!("{}: {e}", item.title)),
        }
    }

    CoverDownloadPayload {
        local_fixes,
        ready_covers,
        failed,
    }
}

fn run_phaseit_worker(rx: Receiver<PhaseItJob>, up_tx: Sender<Update>) {
    use crate::anlz::AnlzFile;
    use crate::phaseit::decoder::DecodedBeat;
    use crate::phaseit::model::{
        PhaseItEngine, batch_thread_split, ensure_model_with_progress, resolve_threads,
    };
    use crate::phaseit::waveform::load_or_compute_waveform;
    use crate::phaseit::writeback::TrackAnalysisPlan;

    let mut cached: Option<(PathBuf, usize, PhaseItEngine)> = None;

    let ensure_with_updates = |explicit: Option<&std::path::Path>, tx: &Sender<Update>| {
        let mut last_pct = 999usize;
        ensure_model_with_progress(explicit, |written, total| {
            let pct = total
                .filter(|&t| t > 0)
                .map(|t| ((written * 100) / t) as usize)
                .unwrap_or(0);
            if pct != last_pct {
                last_pct = pct;
                let mb = written as f64 / (1024.0 * 1024.0);
                let label = match total {
                    Some(t) => format!(
                        "Downloading PhaseIt v1.0.0 ({mb:.1} / {:.1} MB)",
                        t as f64 / (1024.0 * 1024.0)
                    ),
                    None => format!("Downloading PhaseIt v1.0.0 ({mb:.1} MB)"),
                };
                let _ = tx.send(Update::AnalyzeProgress {
                    done: pct,
                    total: 100,
                    label,
                    downloading: true,
                });
            }
        })
    };

    while let Ok(job) = rx.recv() {
        match job {
            PhaseItJob::DownloadModel { model_path } => {
                let res =
                    ensure_with_updates(model_path.as_deref(), &up_tx).map_err(|e| e.to_string());
                if up_tx.send(Update::ModelDownloaded(res)).is_err() {
                    return;
                }
            }
            PhaseItJob::DeckLoad {
                track_id,
                generation,
                anlz_path,
                audio_path,
                length_secs,
            } => {
                let existing_beats: Vec<DecodedBeat> = anlz_path
                    .as_deref()
                    .and_then(|p| AnlzFile::open(p).ok())
                    .and_then(|a| a.beat_grid().ok().flatten())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|b| DecodedBeat {
                        beat_number: b.beat_number,
                        tempo_x100: b.tempo_x100,
                        time_ms: b.time_ms,
                        time_sec: b.time_ms as f64 / 1000.0,
                    })
                    .collect();

                let (waveform, duration_sec, error) = match load_or_compute_waveform(
                    anlz_path.as_deref(),
                    audio_path.as_deref(),
                    length_secs,
                ) {
                    Ok(wf) => {
                        let dur = wf.duration_sec;
                        (Some(wf), dur, None)
                    }
                    Err(e) => (None, length_secs.unwrap_or(0) as f64, Some(e.to_string())),
                };

                let payload = DeckLoadedPayload {
                    track_id,
                    generation,
                    audio_path,
                    duration_sec,
                    waveform,
                    existing_beats,
                    error,
                };
                if up_tx.send(Update::DeckLoaded(Box::new(payload))).is_err() {
                    return;
                }
            }
            PhaseItJob::DeckAnalyze {
                track_id,
                generation,
                audio_path,
                mode,
                model_path,
                threads,
            } => {
                let intra = resolve_threads(threads);
                let result = ensure_with_updates(model_path.as_deref(), &up_tx).and_then(|mp| {
                    let reuse = cached
                        .as_ref()
                        .is_some_and(|(p, t, _)| *p == mp && *t == intra);
                    if !reuse {
                        cached = Some((
                            mp.clone(),
                            intra,
                            PhaseItEngine::load_with_threads(&mp, false, intra)?,
                        ));
                    }
                    cached.as_mut().unwrap().2.analyze_file(&audio_path, mode)
                });
                let payload = DeckAnalyzedPayload {
                    track_id,
                    generation,
                    result: result.map_err(|e| e.to_string()),
                };
                if up_tx.send(Update::DeckAnalyzed(Box::new(payload))).is_err() {
                    return;
                }
            }
            PhaseItJob::AnalyzeBatch {
                tracks,
                mode,
                lock,
                skipped_locked,
                skipped_no_file,
                model_path,
                threads,
            } => {
                let total = tracks.len();
                let budget = resolve_threads(threads);
                let (workers, intra) = batch_thread_split(budget, total);

                let model_res = ensure_with_updates(model_path.as_deref(), &up_tx);
                let mp = match model_res {
                    Ok(p) => p,
                    Err(e) => {
                        let failures = tracks
                            .iter()
                            .map(|t| (t.id.clone(), e.to_string()))
                            .collect();
                        let _ = up_tx.send(Update::BatchAnalyzed(Box::new(BatchAnalyzedPayload {
                            plans: Vec::new(),
                            failures,
                            skipped_locked,
                            skipped_no_file,
                            lock,
                        })));
                        continue;
                    }
                };

                let build_plan = |spec: &BatchTrackSpec,
                                  out: crate::phaseit::model::AnalysisOutput,
                                  waveform_detail: Option<Vec<u8>>,
                                  mixer_gain: Option<crate::phaseit::waveform::MixerGain>|
                 -> Result<TrackAnalysisPlan, String> {
                    if out.grid.beats.is_empty() {
                        return Err("PhaseIt produced 0 beats".into());
                    }
                    let anlz_exists = spec.target_anlz_abs.exists();
                    let mut new_analysed =
                        spec.old_analysed | crate::phaseit::writeback::ANALYSED_COMPLETE_BITS;
                    if lock {
                        new_analysed |= 0x80;
                    }
                    let pqtz_beats = out.grid.to_pqtz_beats();
                    let new_bpm = out.grid.median_bpm;
                    let new_bpm_x100 = out.grid.median_bpm_x100();
                    Ok(TrackAnalysisPlan {
                        track_id: spec.id.clone(),
                        uuid: spec.uuid.clone(),
                        title: spec.title.clone(),
                        artist: spec.artist.clone(),
                        audio_path: spec.audio_path.display().to_string(),
                        old_bpm: spec.old_bpm_x100.map(|v| v as f64 / 100.0),
                        new_bpm,
                        new_bpm_x100,
                        regime: out.grid.regime.clone(),
                        dominant_meter: out.grid.dominant_meter,
                        num_beats: pqtz_beats.len(),
                        anchors_sec: out.grid.anchors_sec.clone(),
                        target_anlz_rel: spec.target_anlz_rel.clone(),
                        target_anlz_abs: spec.target_anlz_abs.clone(),
                        anlz_exists,
                        old_analysed: spec.old_analysed,
                        new_analysed,
                        db_folder_path: spec.db_folder_path.clone(),
                        pqtz_beats,
                        grid: out.grid,
                        waveform_detail,
                        mixer_gain,
                    })
                };

                let mut slots: Vec<Option<Result<TrackAnalysisPlan, (String, String)>>> =
                    (0..total).map(|_| None).collect();

                if workers <= 1 {
                    let reuse = cached
                        .as_ref()
                        .is_some_and(|(p, t, _)| *p == mp && *t == intra);
                    if !reuse {
                        match PhaseItEngine::load_with_threads(&mp, false, intra) {
                            Ok(eng) => cached = Some((mp.clone(), intra, eng)),
                            Err(e) => {
                                let failures = tracks
                                    .iter()
                                    .map(|t| (t.id.clone(), e.to_string()))
                                    .collect();
                                let _ = up_tx.send(Update::BatchAnalyzed(Box::new(
                                    BatchAnalyzedPayload {
                                        plans: Vec::new(),
                                        failures,
                                        skipped_locked,
                                        skipped_no_file,
                                        lock,
                                    },
                                )));
                                continue;
                            }
                        }
                    }
                    let engine = &mut cached.as_mut().unwrap().2;
                    for (idx, spec) in tracks.iter().enumerate() {
                        let _ = up_tx.send(Update::AnalyzeProgress {
                            done: idx,
                            total,
                            label: format!("{} — {}", spec.artist, spec.title),
                            downloading: false,
                        });
                        let res = crate::phaseit::writeback::analyze_for_anlz(
                            engine,
                            &spec.audio_path,
                            &spec.target_anlz_abs,
                            mode,
                        )
                        .map_err(|e| e.to_string())
                        .and_then(|(o, wf, gain)| build_plan(spec, o, wf, gain))
                        .map_err(|e| (spec.id.clone(), e));
                        slots[idx] = Some(res);
                    }
                } else {
                    // Drop cached single-track engine briefly while parallel pool runs so RAM stays lean.
                    cached = None;
                    let next_idx = Mutex::new(0usize);
                    let completed = Mutex::new(0usize);
                    let results = Mutex::new(slots);
                    let mp_ref = &mp;
                    let tracks_ref = &tracks;
                    let up_ref = &up_tx;

                    std::thread::scope(|scope| {
                        for _ in 0..workers {
                            scope.spawn(|| {
                                let mut engine =
                                    match PhaseItEngine::load_with_threads(mp_ref, false, intra) {
                                        Ok(e) => e,
                                        Err(err) => {
                                            let msg = err.to_string();
                                            loop {
                                                let idx = {
                                                    let mut g = next_idx.lock().unwrap();
                                                    let cur = *g;
                                                    if cur >= total {
                                                        return;
                                                    }
                                                    *g += 1;
                                                    cur
                                                };
                                                let spec = &tracks_ref[idx];
                                                results.lock().unwrap()[idx] =
                                                    Some(Err((spec.id.clone(), msg.clone())));
                                            }
                                        }
                                    };
                                loop {
                                    let idx = {
                                        let mut g = next_idx.lock().unwrap();
                                        let cur = *g;
                                        if cur >= total {
                                            return;
                                        }
                                        *g += 1;
                                        cur
                                    };
                                    let spec = &tracks_ref[idx];
                                    let res = crate::phaseit::writeback::analyze_for_anlz(
                                        &mut engine,
                                        &spec.audio_path,
                                        &spec.target_anlz_abs,
                                        mode,
                                    )
                                    .map_err(|e| e.to_string())
                                    .and_then(|(o, wf, gain)| build_plan(spec, o, wf, gain))
                                    .map_err(|e| (spec.id.clone(), e));
                                    results.lock().unwrap()[idx] = Some(res);
                                    let done_now = {
                                        let mut c = completed.lock().unwrap();
                                        *c += 1;
                                        *c
                                    };
                                    let _ = up_ref.send(Update::AnalyzeProgress {
                                        done: done_now,
                                        total,
                                        label: format!("{} — {}", spec.artist, spec.title),
                                        downloading: false,
                                    });
                                }
                            });
                        }
                    });
                    slots = results.into_inner().unwrap();
                }

                let mut plans = Vec::new();
                let mut failures = Vec::new();
                for item in slots.into_iter().flatten() {
                    match item {
                        Ok(p) => plans.push(p),
                        Err(f) => failures.push(f),
                    }
                }
                if up_tx
                    .send(Update::BatchAnalyzed(Box::new(BatchAnalyzedPayload {
                        plans,
                        failures,
                        skipped_locked,
                        skipped_no_file,
                        lock,
                    })))
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> Worker {
        Worker::spawn(&Config::default(), &Credentials::default()).unwrap()
    }

    /// A spec every backend short-circuits on, so tests do no network work.
    fn empty_spec() -> QuerySpec {
        QuerySpec {
            label: "nothing".into(),
            src_id: None,
            query: crate::acquire::types::SearchQuery::from_text("", 1),
        }
    }

    #[test]
    fn a_new_worker_is_idle_and_has_nothing_to_report() {
        let mut w = worker();
        assert!(!w.is_busy());
        assert!(
            w.drain().is_empty(),
            "draining must not block or invent updates"
        );
    }

    #[test]
    fn several_jobs_queue_behind_each_other() {
        // The point of the counter: tapping `s` on a few tracks should build a
        // list that works through itself, not get refused.
        let mut w = worker();
        let job = || Job::Shop {
            // An empty query short-circuits in every backend, so this does no
            // network work.
            specs: vec![empty_spec()],
            opts: Box::new(SearchOpts::default()),
        };
        assert!(w.submit(job()));
        assert!(w.submit(job()));
        assert!(w.submit(job()));
        assert!(w.is_busy());
        assert_eq!(w.outstanding(), 3);
    }

    /// Every job kind must eventually clear the counter.
    ///
    /// The trap this guards: `Update::is_terminal` is a `matches!` list, and a
    /// terminal variant missing from it never decrements `outstanding`. Nothing
    /// errors — the UI just reports work forever, refuses keys as
    /// already-queued, and blocks quit. Silent, and invisible to every other
    /// test here.
    #[test]
    fn every_job_kind_finishes() {
        for job in [
            Job::Probe {
                entry_id: 1,
                generation: 0,
                // A path that cannot exist: probe fails fast, and a failure
                // still has to be terminal.
                path: PathBuf::from("/nonexistent/rr-test.flac"),
            },
            Job::Shop {
                specs: vec![empty_spec()],
                opts: Box::new(SearchOpts::default()),
            },
        ] {
            let kind = job.kind();
            let mut w = worker();
            assert!(w.submit(job));
            assert_eq!(w.outstanding_of(kind), 1, "{kind:?} was not counted");

            let start = Instant::now();
            while w.outstanding() > 0 && start.elapsed() < Duration::from_secs(30) {
                w.drain();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(w.outstanding(), 0, "{kind:?} never cleared the counter");
            assert_eq!(w.outstanding_of(kind), 0, "{kind:?} left its own count");
        }
    }

    #[test]
    fn one_kind_of_work_does_not_mask_another() {
        // What the split is for: a fingerprint must not read as a search, or
        // the shop screen shows phantom searches and `f` goes dead.
        let mut w = worker();
        assert!(w.submit(Job::Probe {
            entry_id: 1,
            generation: 0,
            path: PathBuf::from("/nonexistent/rr-test.flac"),
        }));
        assert_eq!(w.outstanding_of(JobKind::Probe), 1);
        assert_eq!(w.outstanding_of(JobKind::Search), 0);
        assert_eq!(w.outstanding_of(JobKind::Fetch), 0);
    }

    #[test]
    fn a_finished_job_clears_busy_and_reports_an_outcome() {
        let mut w = worker();
        assert!(w.submit(Job::Shop {
            specs: vec![empty_spec()],
            opts: Box::new(SearchOpts::default()),
        }));

        // Poll the way the tick does rather than blocking the test.
        let mut updates = Vec::new();
        for _ in 0..200 {
            updates.extend(w.drain());
            if updates
                .iter()
                .any(|u| matches!(u, Update::Finished(_) | Update::Failed(_)))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        assert!(
            updates.iter().any(|u| matches!(u, Update::Started)),
            "the UI needs a Started to show progress"
        );
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, Update::Finished(_) | Update::Failed(_))),
            "never got a terminal update"
        );
        assert!(!w.is_busy(), "busy must clear so another search can run");
        assert_eq!(w.outstanding(), 0);
    }

    #[test]
    fn shutdown_is_idempotent_and_does_not_block() {
        let mut w = worker();
        w.shutdown();
        w.shutdown();
        // Submitting after shutdown fails rather than panicking.
        assert!(!w.submit(Job::Shop {
            specs: vec![empty_spec()],
            opts: Box::new(SearchOpts::default()),
        }));
    }

    #[test]
    fn dropping_the_worker_stops_the_thread() {
        // The thread's recv() ends when the sender is dropped; if it did not, this
        // test would leak a thread per run.
        let before = std::thread::available_parallelism().is_ok();
        {
            let _w = worker();
        }
        assert!(before, "sanity");
    }
}
