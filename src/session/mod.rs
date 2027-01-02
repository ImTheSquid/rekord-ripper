//! The library session every frontend drives: the database, the background
//! worker, and the shop, download and queue state built on them.
//!
//! Frontends own what is on screen — focus, filters, selections — and pass what
//! they mean by id. A gate that guards a write lives here, so no frontend can
//! reach the write without it.

pub mod analyze;
pub mod collections;
pub mod config;
pub mod confirm;
pub mod covers;
mod delete;
pub mod diff;
pub mod filter;
pub mod pipeline;
pub mod playlist;
pub mod queue;
pub mod review;
pub mod shop;
pub mod transfer;
pub mod view;
pub mod worker;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::analysis::CopyOpts;
use crate::db::{MasterDb, SafetyOpts, rekordbox_running};
use crate::library::{TrackRow, load_rows};

use analyze::{AnalyzeState, DeckState};
pub use confirm::ConfirmKind;
use confirm::Confirmations;
use queue::QueueState;
use shop::{FetchQueue, FetchState, ShopState};

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusLevel {
    #[default]
    Info,
    Warn,
    Err,
    Ok,
}

/// The next step a message points at. Text never names a key or a button;
/// each frontend says how to take the step in its own terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoticeAction {
    OpenBuyPage {
        src_id: Option<String>,
        item: crate::acquire::ItemRef,
    },
    Research {
        src_id: String,
    },
    FillBasket,
    NextBasketBatch {
        cap: usize,
    },
    ImportDownloads,
    CheckDownloads,
    ForceEntry {
        entry_id: i64,
    },
    ForgetEntry {
        entry_id: i64,
    },
    Review(ConfirmKind),
    /// Writing was refused because rekordbox is running.
    AllowWritesWhileRunning,
    /// Reverse the playlist edit this notice reports.
    UndoPlaylistEdit {
        token: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// Increasing, so a frontend can ask for everything after the last it saw.
    pub id: u64,
    pub level: StatusLevel,
    pub text: String,
    pub action: Option<NoticeAction>,
}

/// Notices kept for a frontend that shows a history.
const NOTICE_HISTORY: usize = 50;

/// What the session last said, and what it said before that.
#[derive(Default)]
pub struct StatusLine {
    pub text: String,
    pub level: StatusLevel,
    pub action: Option<NoticeAction>,
    history: std::collections::VecDeque<Notice>,
    next_id: u64,
}

impl StatusLine {
    pub fn info(&mut self, msg: impl Into<String>) {
        self.say(StatusLevel::Info, msg.into());
    }
    pub fn ok(&mut self, msg: impl Into<String>) {
        self.say(StatusLevel::Ok, msg.into());
    }
    pub fn warn(&mut self, msg: impl Into<String>) {
        self.say(StatusLevel::Warn, msg.into());
    }
    pub fn err(&mut self, msg: impl Into<String>) {
        self.say(StatusLevel::Err, msg.into());
    }

    /// Attach the next step to what was just said.
    pub fn act(&mut self, action: NoticeAction) {
        self.action = Some(action.clone());
        if let Some(last) = self.history.back_mut() {
            last.action = Some(action);
        }
    }

    /// Reword what was just said, rather than saying it twice.
    pub fn amend(&mut self, level: StatusLevel, text: impl Into<String>) {
        self.text = text.into();
        self.level = level;
        if let Some(last) = self.history.back_mut() {
            last.text = self.text.clone();
            last.level = level;
        }
    }

    /// Everything said after notice `after`, oldest first.
    pub fn since(&self, after: u64) -> impl Iterator<Item = &Notice> {
        self.history.iter().filter(move |n| n.id > after)
    }

    fn say(&mut self, level: StatusLevel, text: String) {
        self.next_id += 1;
        self.text = text.clone();
        self.level = level;
        self.action = None;
        if self.history.len() == NOTICE_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(Notice {
            id: self.next_id,
            level,
            text,
            action: None,
        });
    }
}

pub struct Session {
    pub db: MasterDb,
    pub safety: SafetyOpts,

    pub rows: Vec<TrackRow>,
    pub(super) row_index_by_id: HashMap<String, usize>,
    pub(super) playlist_members_cache: RefCell<HashMap<String, Vec<usize>>>,
    /// Bumped whenever `rows` is replaced, so a frontend holding a copy knows
    /// to fetch it again.
    pub rows_revision: u64,
    /// Bumped whenever playlists or their tracks change and `rows` does not.
    pub playlists_revision: u64,
    pub rb_running: bool,
    rb_last_polled: Instant,

    pub copy_opts: CopyOpts,
    pub status: StatusLine,
    /// `None` when the worker thread could not be started; searching is then
    /// simply unavailable rather than the session failing to open.
    pub worker: Option<worker::Worker>,
    pub shop: ShopState,
    pub fetch: FetchState,
    /// Further downloads stack up behind the running one the way searches do.
    pub fetch_queue: FetchQueue,
    /// Offers whose file has landed, so a row keeps saying so after the queue
    /// drains. Failures are absent on purpose — see [`Session::offer_fetch`].
    fetched: HashSet<crate::acquire::ItemRef>,
    /// Source track ids submitted to the worker but not yet answered, so
    /// searching the same track twice does not search it twice.
    shop_queued: Vec<String>,
    pub cfg: crate::config::Config,
    creds: crate::config::Credentials,
    /// Bumped whenever `cfg` or `creds` is replaced.
    pub config_revision: u64,
    config_watch: config::ConfigWatch,
    pub unresolved_errors: bool,
    /// The download queue, and the store behind it.
    ///
    /// `None` means the queue is unavailable, not that the session failed to
    /// open — the same treatment `worker` gets. Held open rather than reopened
    /// per action: `open()` re-runs the schema setup and has nowhere to report
    /// a failure from inside an input handler.
    pub queue: QueueState,
    pub store: Option<crate::pending::PendingStore>,

    /// Confirmations waiting on a yes, each with the batch it would write.
    pub confirmations: Confirmations,
    /// Move downloads through import and the fingerprint gate unasked.
    auto_advance: bool,
    /// Destination ids `copy --auto` would fill, as of the current `rows`.
    suggested: HashSet<String>,
    /// Taken before the session's first playlist edit.
    edit_backup: Option<std::path::PathBuf>,
    undo: playlist::UndoStack,
    /// PhaseIt batch analysis status and interactive Beat Grid Deck state.
    pub analyze: AnalyzeState,
    pub deck: DeckState,
    /// Interactive cover-art search & visual review state.
    pub covers: covers::CoverState,
}

fn suggested_destinations(db: &MasterDb) -> anyhow::Result<HashSet<String>> {
    let filter = crate::analysis::AutoFilter {
        duration_tol_secs: collections::DURATION_TOL_SECS,
        include_cued: false,
        limit: None,
    };
    let matches = crate::analysis::find_auto_matches(db, filter)?;
    Ok(matches.into_iter().map(|m| m.dst_id).collect())
}

impl Session {
    /// The rekordbox-running gate before a write, refused in words that suit
    /// any frontend: the CLI's own message names a flag.
    pub(super) fn preflight(&mut self) -> bool {
        if crate::db::safety_preflight(self.safety).is_ok() {
            return true;
        }
        self.rb_running = true;
        self.status
            .err("Rekordbox is running. Close it before writing to master.db.");
        self.status.act(NoticeAction::AllowWritesWhileRunning);
        false
    }

    /// Opens the session on rekordbox's own `master.db`.
    pub fn open(safety: SafetyOpts) -> anyhow::Result<Self> {
        Self::new(MasterDb::open()?, safety)
    }

    pub fn new(db: MasterDb, safety: SafetyOpts) -> anyhow::Result<Self> {
        let cfg_path = crate::paths::config_path(None)?;
        let creds_path = crate::paths::credentials_path()?;
        let cfg = crate::config::Config::load(&cfg_path).unwrap_or_default();
        let creds = crate::config::Credentials::load(&creds_path).unwrap_or_default();
        let config_watch = config::ConfigWatch::new(cfg_path, Some(creds_path));
        // A worker that will not start costs us searching, not the whole session.
        let worker = worker::Worker::spawn(&cfg, &creds).ok();

        let rows = load_rows(&db)?;
        let row_index_by_id: HashMap<String, usize> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
        let suggested = suggested_destinations(&db)?;
        let mut session = Session {
            db,
            safety,
            rows,
            row_index_by_id,
            playlist_members_cache: RefCell::new(HashMap::new()),
            rows_revision: 0,
            playlists_revision: 0,
            rb_running: rekordbox_running(),
            rb_last_polled: Instant::now(),
            copy_opts: CopyOpts::default(),
            status: StatusLine::default(),
            worker,
            shop: ShopState::Idle,
            fetch: FetchState::Idle,
            fetch_queue: FetchQueue::default(),
            fetched: HashSet::new(),
            shop_queued: Vec::new(),
            cfg,
            creds,
            config_revision: 0,
            config_watch,
            unresolved_errors: false,
            queue: QueueState::default(),
            store: crate::pending::PendingStore::open().ok(),
            confirmations: Confirmations::default(),
            auto_advance: false,
            suggested,
            edit_backup: None,
            undo: playlist::UndoStack::default(),
            analyze: AnalyzeState::default(),
            deck: DeckState::default(),
            covers: covers::CoverState::default(),
        };
        session
            .status
            .info(format!("Loaded {} tracks.", session.rows.len()));
        Ok(session)
    }

    /// Rebuild `row_index_by_id` and invalidate cached playlist row indices.
    /// Must be called after any mutation that adds, removes, or reorders `self.rows`.
    pub(super) fn rebuild_row_indices(&mut self) {
        self.row_index_by_id = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.clone(), i))
            .collect();
        self.playlist_members_cache.borrow_mut().clear();
    }

    pub fn reload_rows(&mut self) -> anyhow::Result<()> {
        self.rows = load_rows(&self.db)?;
        self.rebuild_row_indices();
        self.suggested = suggested_destinations(&self.db)?;
        self.rows_revision += 1;
        Ok(())
    }

    /// Snapshot `master.db` once per session, lazily right before the first
    /// write. Sessions that make no changes create no backup at all; sessions
    /// with any number of edits share this single pre-session snapshot.
    pub(super) fn ensure_session_backup(&mut self) -> anyhow::Result<std::path::PathBuf> {
        if let Some(path) = &self.edit_backup {
            return Ok(path.clone());
        }
        let path = self.db.backup()?;
        self.edit_backup = Some(path.clone());
        Ok(path)
    }

    pub fn row(&self, id: &str) -> Option<&TrackRow> {
        self.rows.iter().find(|r| r.id == id)
    }

    /// Checks on rekordbox and the config files, each at most once a second.
    pub fn poll_if_due(&mut self) {
        self.poll_config();
        if self.rb_last_polled.elapsed() >= std::time::Duration::from_secs(1) {
            self.rb_running = rekordbox_running();
            self.rb_last_polled = Instant::now();
        }
    }

    /// The newest open confirmation, which a modal frontend shows.
    pub fn confirm(&self) -> Option<ConfirmKind> {
        self.confirmations.newest()
    }

    /// Close one confirmation without writing anything.
    pub fn cancel(&mut self, kind: ConfirmKind) {
        if let Some(confirm::Batch::ImportRows(batch)) = self.confirmations.take(kind) {
            self.decline_import(batch);
        }
    }

    /// Say yes to one confirmation. True when its writes were attempted, rather
    /// than refused or not open.
    pub fn accept(&mut self, kind: ConfirmKind) -> bool {
        if !self.confirmations.is_open(kind) {
            return false;
        }
        match kind {
            ConfirmKind::Transfer => self.apply_pending(),
            ConfirmKind::ImportRows => self.apply_import_batch(),
            ConfirmKind::ForceApply => self.apply_force_batch(),
            ConfirmKind::ClearQueue => self.clear_queue(),
            ConfirmKind::Analyze => self.apply_analyze_batch_with_lock(None),
            ConfirmKind::Relocate => self.apply_relocate_batch(),
        }
    }

    /// Accept an open `ConfirmKind::Analyze` confirmation, writing beat grids
    /// without setting the Rekordbox Analysis Lock bit (`0x80`).
    pub fn accept_analyze_without_lock(&mut self) -> bool {
        if !self.confirmations.is_open(ConfirmKind::Analyze) {
            return false;
        }
        self.apply_analyze_batch_with_lock(Some(false))
    }

    /// Drain the worker. Called every tick; never blocks.
    pub fn pump_worker(&mut self) {
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        for update in worker.drain() {
            match update {
                worker::Update::Started => {}
                worker::Update::Progress {
                    done: d,
                    total: t,
                    label,
                } => {
                    if let ShopState::Searching {
                        done, total, what, ..
                    } = &mut self.shop
                    {
                        *done = d;
                        *total = t;
                        // A bulk search gets real progress instead of a spinner
                        // that says nothing about how far along it is.
                        if t > 1 && !label.is_empty() {
                            *what = format!("{label}  ({}/{t})", d + 1);
                        }
                    }
                }
                // A warning raised during a search has no row of its own.
                worker::Update::Note(_) => {}
                worker::Update::FetchNote(id, line) => self.on_fetch_note(id, line),
                worker::Update::Finished(new_groups) => self.on_searched(*new_groups),
                worker::Update::Fetched(r) => {
                    let (id, result) = *r;
                    self.on_fetched(id, result);
                }
                worker::Update::Probed(r) => {
                    let (entry_id, generation, result) = *r;
                    self.on_probed(entry_id, generation, result);
                }
                worker::Update::FilesProbed(payload) => self.on_files_probed(*payload),
                worker::Update::RelocateProbed(payload) => self.on_relocate_probed(*payload),
                worker::Update::Fingerprinted(r) => {
                    let (entry_id, generation, result) = *r;
                    self.on_fingerprinted(entry_id, generation, result);
                }
                worker::Update::AnalyzeProgress {
                    done,
                    total,
                    label,
                    downloading,
                } => self.on_analyze_progress(done, total, label, downloading),
                worker::Update::ModelDownloaded(res) => self.on_model_downloaded(res),
                worker::Update::DeckLoaded(payload) => self.on_deck_loaded(*payload),
                worker::Update::DeckAnalyzed(payload) => self.on_deck_analyzed(*payload),
                worker::Update::BatchAnalyzed(payload) => self.on_batch_analyzed(*payload),
                worker::Update::CoverProgress {
                    done,
                    total,
                    label,
                    applying,
                } => self.on_cover_progress(done, total, label, applying),
                worker::Update::CoverSearched(payload) => self.on_cover_searched(*payload),
                worker::Update::CoverDownloaded(payload) => self.on_cover_downloaded(*payload),
                worker::Update::Failed(why) => {
                    self.status.err(format!("worker failed: {why}"));
                    // A dead thread answers nothing. Without this every queued
                    // row keeps its "working" tag forever and every action is
                    // refused as already-in-flight.
                    self.queue.abandon_in_flight(&why);
                    // Downloads run on threads of their own and carry on.
                    self.shop = ShopState::Failed(why);
                }
            }
        }
        self.advance();
    }

    /// Searches outstanding — not every job. Frontends phrase this count as
    /// "search(es)", so counting fingerprints here would make them lie.
    pub fn shop_outstanding(&self) -> usize {
        self.outstanding_of(worker::JobKind::Search)
    }

    pub fn outstanding_of(&self, kind: worker::JobKind) -> usize {
        self.worker
            .as_ref()
            .map(|w| w.outstanding_of(kind))
            .unwrap_or(0)
    }

    /// Everything in flight, for a quit guard.
    pub fn work_in_flight(&self) -> Vec<(worker::JobKind, usize)> {
        use worker::JobKind::*;
        [Search, Fetch, Probe, Fingerprint, Analyze, Cover]
            .into_iter()
            .map(|k| (k, self.outstanding_of(k)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    /// When the work currently in flight started, for the spinner.
    pub fn shop_since(&self) -> Option<Instant> {
        match (&self.shop, &self.fetch) {
            (_, FetchState::Running { since, .. }) => Some(*since),
            (ShopState::Searching { since, .. }, _) => Some(*since),
            _ => None,
        }
    }

    pub fn shop_busy(&self) -> bool {
        self.worker.as_ref().map(|w| w.is_busy()).unwrap_or(false)
    }
}

#[cfg(test)]
pub(super) fn test_session_with_playlist_rows() -> Session {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE agentRegistry (registry_id TEXT PRIMARY KEY, int_1 INTEGER, updated_at TEXT);
         INSERT INTO agentRegistry VALUES ('localUpdateCount', 10, '');
         CREATE TABLE djmdArtist (ID TEXT PRIMARY KEY, Name TEXT);
         CREATE TABLE djmdKey (ID TEXT PRIMARY KEY, ScaleName TEXT);
         CREATE TABLE djmdCue (ID TEXT PRIMARY KEY, ContentID TEXT, rb_local_deleted INTEGER);
         CREATE TABLE djmdContent (
             ID TEXT PRIMARY KEY, UUID TEXT, Title TEXT, Subtitle TEXT, ArtistID TEXT,
             BPM INTEGER, Length INTEGER, Analysed INTEGER, FileType INTEGER, KeyID TEXT,
             ImagePath TEXT, FolderPath TEXT, OrgFolderPath TEXT, ServiceID INTEGER,
             rb_local_deleted INTEGER, rb_local_synced INTEGER, rb_local_usn INTEGER, updated_at TEXT
         );
         CREATE TABLE djmdPlaylist (
             ID TEXT PRIMARY KEY, Name TEXT, ParentID TEXT, Attribute INTEGER,
             SmartList TEXT, Seq INTEGER, rb_local_deleted INTEGER
         );
         CREATE TABLE djmdSongPlaylist (
             ID TEXT PRIMARY KEY, PlaylistID TEXT, ContentID TEXT, TrackNo INTEGER,
             rb_data_status INTEGER, rb_local_deleted INTEGER, rb_local_synced INTEGER,
             rb_local_usn INTEGER, updated_at TEXT
         );
         INSERT INTO djmdPlaylist VALUES ('pl-1', 'MASTER 2', 'root', 0, NULL, 1, 0);
         INSERT INTO djmdContent VALUES
             ('t1', 'u1', 'Keep', '', NULL, 12000, 180, 0, 5, NULL, NULL, '/a.flac', '/a.flac', 0, 0, 1, 1, ''),
             ('t2', 'u2', 'Deleted', '', NULL, 12000, 180, 0, 5, NULL, NULL, '/b.flac', '/b.flac', 0, 0, 1, 2, ''),
             ('t3', 'u3', 'TEK.FLUID', '', NULL, 9400, 176, 0, 5, NULL, NULL, '/c.flac', '/c.flac', 0, 0, 1, 3, '');
         INSERT INTO djmdSongPlaylist VALUES
             ('e1', 'pl-1', 't1', 1, 256, 0, 1, 1, ''),
             ('e2', 'pl-1', 't2', 2, 256, 0, 1, 2, '');",
    )
    .unwrap();
    let db = MasterDb {
        conn,
        app_dir: std::path::PathBuf::from("."),
    };
    let rows = load_rows(&db).unwrap();
    let row_index_by_id = rows
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.clone(), i))
        .collect();
    let cfg = crate::config::Config::default();
    let creds = crate::config::Credentials::default();
    Session {
        db,
        safety: SafetyOpts {
            bypass_rekordbox_check: true,
        },
        rows,
        row_index_by_id,
        playlist_members_cache: RefCell::new(HashMap::new()),
        rows_revision: 0,
        playlists_revision: 0,
        rb_running: false,
        rb_last_polled: Instant::now(),
        copy_opts: CopyOpts::default(),
        status: StatusLine::default(),
        worker: None,
        shop: ShopState::Idle,
        fetch: FetchState::Idle,
        fetch_queue: FetchQueue::default(),
        fetched: HashSet::new(),
        shop_queued: Vec::new(),
        config_watch: config::ConfigWatch::new(std::path::PathBuf::from("."), None),
        cfg,
        creds,
        config_revision: 0,
        unresolved_errors: false,
        queue: QueueState::default(),
        store: None,
        confirmations: Confirmations::default(),
        auto_advance: false,
        suggested: HashSet::new(),
        edit_backup: Some(std::path::PathBuf::from("/tmp/test-backup.bak")),
        undo: playlist::UndoStack::default(),
        analyze: AnalyzeState::default(),
        deck: DeckState::default(),
        covers: covers::CoverState::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_message_is_kept_with_its_action() {
        let mut s = StatusLine::default();
        s.info("searching");
        s.warn("you don't own this yet.");
        s.act(NoticeAction::FillBasket);
        let all: Vec<&Notice> = s.since(0).collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].action, None);
        assert_eq!(all[1].action, Some(NoticeAction::FillBasket));
        assert_eq!(s.action, Some(NoticeAction::FillBasket));
        // A new message does not inherit the last one's step.
        s.ok("done");
        assert_eq!(s.action, None);
    }

    #[test]
    fn amending_rewords_the_last_message_rather_than_repeating_it() {
        let mut s = StatusLine::default();
        s.info("downloaded 1 file(s)");
        s.amend(StatusLevel::Info, "downloaded 1 file(s) 2 still queued.");
        let all: Vec<&Notice> = s.since(0).collect();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].text, s.text);
    }

    #[test]
    fn history_is_capped_and_readable_from_any_point() {
        let mut s = StatusLine::default();
        for i in 0..NOTICE_HISTORY + 10 {
            s.info(format!("{i}"));
        }
        assert_eq!(s.since(0).count(), NOTICE_HISTORY);
        let last = s.since(0).last().unwrap().id;
        assert_eq!(s.since(last).count(), 0);
        assert_eq!(s.since(last - 3).count(), 3);
    }
}
