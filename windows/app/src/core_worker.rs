//! Serial background worker owning `rekord_ripper::session::Session` and
//! `rekord_ripper_discovery::Discovery` (Windows equivalent of `CoreActor.swift`
//! without any FFI bridge).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rekord_ripper::acquire::ItemRef;
use rekord_ripper::acquire::shop::{GroupOutcome, RankedOffer};
use rekord_ripper::analysis::{CueMark, EditableCue};
use rekord_ripper::anlz::BeatEntry;
use rekord_ripper::db::SafetyOpts;
use rekord_ripper::library::TrackRow;
use rekord_ripper::pending::Entry;
use rekord_ripper::phaseit::decoder::{DecodeMode, DecodedBeat, DecodedGrid};
use rekord_ripper::phaseit::model::{ModelStatus, model_status, resolve_threads};
use rekord_ripper::phaseit::waveform::Waveform3Band;
use rekord_ripper::phaseit::writeback::TrackAnalysisPlan;
use rekord_ripper::playlists::PlaylistNode;
use rekord_ripper::session::analyze::AnalyzeState;
use rekord_ripper::session::collections::{Collection, Scope, Suggestion};
use rekord_ripper::session::covers::{CoverReviewPayload, CoverStatus};
use rekord_ripper::session::review::PlanReview;
use rekord_ripper::session::shop::{
    BackendAnswer, DownloadStage, OfferFetch, ShopState, ShopTrackState,
};
use rekord_ripper::session::view::ConfirmView;
use rekord_ripper::session::{ConfirmKind, Notice, NoticeAction, Session, StatusLevel};
use rekord_ripper::settings::{Credential, CredentialState, Field};
use rekord_ripper_discovery::Discovery;

/// Request describing what view state the UI currently needs computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollRequest {
    pub scope: Scope,
    pub query: String,
    pub default_filters: HashMap<String, String>,
    pub inspected_id: Option<String>,
}

impl Default for PollRequest {
    fn default() -> Self {
        Self {
            scope: Scope::Collection(Collection::Library),
            query: String::new(),
            default_filters: HashMap::new(),
            inspected_id: None,
        }
    }
}

/// Typed UI → Core worker commands (1:1 with `CoreSession` in `macos/bridge`).
pub enum CoreCommand {
    UpdatePollRequest(PollRequest),
    Reload,
    SetBypassRekordboxCheck(bool),
    SetCopyOpts {
        replace: bool,
        lock: bool,
    },
    SetAutoAdvance(bool),

    // Playlists & library mutations
    CreatePlaylist {
        name: String,
        parent: Option<String>,
    },
    RenamePlaylist {
        id: String,
        name: String,
    },
    DeletePlaylist(String),
    MovePlaylist {
        playlist: String,
        parent: Option<String>,
        before: Option<String>,
    },
    AddToPlaylist {
        playlist: String,
        tracks: Vec<String>,
        before: Option<String>,
    },
    RemoveFromPlaylist {
        playlist: String,
        tracks: Vec<String>,
    },
    MoveInPlaylist {
        playlist: String,
        tracks: Vec<String>,
        before: Option<String>,
    },
    DeleteTracks {
        tracks: Vec<(String, String)>,
        with_audio: bool,
    },
    BuildTransfer {
        src_id: String,
        dst_ids: Vec<String>,
    },

    // Confirmations & Notices
    AcceptConfirm(ConfirmKind),
    AcceptAnalyzeWithoutLock,
    CancelConfirm(ConfirmKind),
    PerformNotice(u64),

    // Shop, Downloads & Pending Queue
    ShopTrack(String),
    ShopBasket(HashSet<String>),
    ResearchTrack(String),
    StartFetch {
        src_id: String,
        item_ref: ItemRef,
        fallback_src: String,
    },
    CancelFetch(ItemRef),
    OpenOffer {
        src_id: String,
        item_ref: ItemRef,
    },
    QueueLocalFile {
        src_id: String,
        path: PathBuf,
    },
    ImportLocalFiles {
        paths: Vec<PathBuf>,
        playlist_id: Option<String>,
    },
    RelocateTrack {
        content_id: String,
        path: PathBuf,
    },
    AutoRelocate {
        track_ids: Vec<String>,
        search_dirs: Vec<PathBuf>,
    },
    StartImport,
    StartApply,
    RetryEntry(i64),
    ForgetEntry(i64),
    StartForce(i64),
    StartClearQueue,

    // PhaseIt & Beat Grid Deck
    StartAnalyzeTracks {
        ids: Vec<String>,
        mode: Option<DecodeMode>,
        lock_mode: Option<bool>,
        include_locked: Option<bool>,
    },
    DownloadPhaseItModel,
    DeckLoad(String),
    DeckAnalyze {
        track_id: String,
        mode: DecodeMode,
    },
    DeckSaveGrid {
        track_id: String,
        beats: Vec<BeatEntry>,
        lock_mode: Option<bool>,
    },
    DeckSaveCues {
        track_id: String,
        cues: Vec<EditableCue>,
    },
    SetTracksLocked {
        ids: Vec<String>,
        locked: bool,
    },

    // Cover Art
    StartCoverSearch {
        ids: Vec<String>,
        include_existing: bool,
    },
    ApplyCoverSelections(String),
    CancelCoverReview,
    CopyCoverArt {
        src_id: String,
        dst_ids: Vec<String>,
    },

    // Settings & Credentials
    SetSetting {
        key: String,
        value: String,
    },
    SetCredential {
        key: String,
        value: String,
    },

    // Discovery
    DiscoveryCommand(String),

    // Shutdown
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct ResolvedTrackRow {
    pub row: TrackRow,
    pub artwork_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TrackInspection {
    pub track_id: String,
    pub cue_marks: Vec<CueMark>,
    pub suggestions: Vec<Suggestion>,
    pub answers: Vec<BackendAnswer>,
}

#[derive(Debug, Clone)]
pub struct OfferSnapshot {
    pub src_id: String,
    #[allow(dead_code)]
    pub group_label: String,
    pub offer: RankedOffer,
    pub fetch: OfferFetch,
}

#[derive(Debug, Clone)]
pub struct DownloadSnapshot {
    pub what: String,
    pub item_ref: ItemRef,
    pub stage: DownloadStage,
    pub note: String,
}

#[derive(Debug, Clone, Default)]
pub struct ShopProgress {
    pub busy: bool,
    #[allow(dead_code)]
    pub failed: Option<String>,
    pub text: String,
    pub done: usize,
    pub total: usize,
    #[allow(dead_code)]
    pub outstanding: usize,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyzeProgress {
    pub kind: AnalyzeProgressKind,
    pub text: String,
    pub done: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnalyzeProgressKind {
    #[default]
    Idle,
    Downloading,
    Running,
    Failed,
}

#[derive(Debug, Clone)]
pub struct AnalyzeReviewSnapshot {
    pub plan: TrackAnalysisPlan,
    pub will_lock: bool,
}

pub struct ConfirmSnapshot {
    pub kind: ConfirmKind,
    pub view: ConfirmView,
    pub plans: Vec<PlanReview>,
    pub analyze_reviews: Vec<AnalyzeReviewSnapshot>,
}

#[derive(Clone)]
pub struct DeckSnapshot {
    #[allow(dead_code)]
    pub revision: u64,
    pub track_id: Option<String>,
    pub audio_path: Option<PathBuf>,
    pub duration_sec: f64,
    pub waveform: Option<Waveform3Band>,
    pub existing_beats: Vec<DecodedBeat>,
    pub existing_cues: Vec<EditableCue>,
    pub staged_grid: Option<DecodedGrid>,
    pub loading: bool,
    pub phaseit_busy: bool,
    pub error: Option<String>,
}

/// Incremental UI snapshot published whenever data changes.
pub struct UiSnapshot {
    pub open_error: Option<String>,
    pub status_text: String,
    pub status_level: StatusLevel,
    pub rekordbox_running: bool,
    pub bypass_rekordbox_check: bool,
    pub copy_replace: bool,
    pub copy_lock: bool,
    pub unresolved_errors: bool,
    pub work_in_flight: String,

    pub rows: Option<Vec<ResolvedTrackRow>>,
    pub playlists: Option<Vec<PlaylistNode>>,
    pub collections: Option<Vec<(Collection, usize)>>,
    pub visible_indices: Option<Vec<usize>>,
    pub inspection: Option<Option<TrackInspection>>,
    pub notices: Vec<Notice>,
    pub confirmations: Vec<ConfirmSnapshot>,
    pub open_confirm_request: Option<ConfirmKind>,
    pub queue_entries: Vec<Entry>,
    pub queue_entry_labels: HashMap<i64, String>,
    pub shop_progress: ShopProgress,
    pub offers: Vec<OfferSnapshot>,
    pub shop_track_states: HashMap<String, i64>,
    pub downloads: Vec<DownloadSnapshot>,
    pub analyze_progress: AnalyzeProgress,
    pub cover_status: CoverStatus,
    pub cover_review: Option<Option<CoverReviewPayload>>,
    pub settings: Option<Vec<(&'static Field, String)>>,
    pub credentials: Option<Vec<(&'static Credential, CredentialState)>>,
    pub phaseit_model: Option<(ModelStatus, usize, usize)>,
    pub deck: Option<DeckSnapshot>,
    pub discovery_json: Option<String>,
    pub config_path: Option<PathBuf>,
    pub setting_error: Option<String>,
}

pub struct CoreHandle {
    tx: Sender<CoreCommand>,
    rx: Receiver<UiSnapshot>,
    _thread: JoinHandle<()>,
}

impl CoreHandle {
    pub fn spawn(on_snapshot: impl Fn() + Send + 'static) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CoreCommand>();
        let (snap_tx, snap_rx) = mpsc::channel::<UiSnapshot>();
        let thread = thread::Builder::new()
            .name("rekord-ripper-core".into())
            .spawn(move || worker_main(cmd_rx, snap_tx, on_snapshot))
            .expect("spawn core worker thread");
        Self {
            tx: cmd_tx,
            rx: snap_rx,
            _thread: thread,
        }
    }

    pub fn send(&self, cmd: CoreCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn drain_snapshots(&self) -> Vec<UiSnapshot> {
        let mut out = Vec::new();
        while let Ok(s) = self.rx.try_recv() {
            out.push(s);
        }
        out
    }
}

fn worker_main(
    cmd_rx: Receiver<CoreCommand>,
    snap_tx: Sender<UiSnapshot>,
    on_snapshot: impl Fn() + Send + 'static,
) {
    let discovery = Discovery::start();
    let mut session = match Session::open(SafetyOpts::default()) {
        Ok(s) => s,
        Err(err) => {
            let _ = snap_tx.send(UiSnapshot {
                open_error: Some(format!("{err:#}")),
                status_text: String::new(),
                status_level: StatusLevel::Err,
                rekordbox_running: false,
                bypass_rekordbox_check: false,
                copy_replace: false,
                copy_lock: false,
                unresolved_errors: true,
                work_in_flight: String::new(),
                rows: None,
                playlists: None,
                collections: None,
                visible_indices: None,
                inspection: None,
                notices: Vec::new(),
                confirmations: Vec::new(),
                open_confirm_request: None,
                queue_entries: Vec::new(),
                queue_entry_labels: HashMap::new(),
                shop_progress: ShopProgress::default(),
                offers: Vec::new(),
                shop_track_states: HashMap::new(),
                downloads: Vec::new(),
                analyze_progress: AnalyzeProgress::default(),
                cover_status: CoverStatus::idle(),
                cover_review: None,
                settings: None,
                credentials: None,
                phaseit_model: None,
                deck: None,
                discovery_json: Some(discovery.snapshot()),
                config_path: rekord_ripper::paths::config_path(None).ok(),
                setting_error: None,
            });
            on_snapshot();
            discovery.stop();
            return;
        }
    };

    let mut req = PollRequest::default();
    let mut last_rows_rev = u64::MAX;
    let mut last_playlists_rev = u64::MAX;
    let mut last_config_rev = u64::MAX;
    let mut last_deck_rev = u64::MAX;
    let mut last_cover_rev = u64::MAX;
    let mut last_lib_rev = rekord_ripper_discovery::library_revision();
    let mut last_notice_id = 0u64;
    let mut last_visible_key: Option<(u64, u64, Scope, String, String)> = None;
    let mut last_inspected: Option<(u64, Option<String>)> = None;
    let mut last_discovery_json = String::new();
    let mut last_disc_poll = std::time::Instant::now() - Duration::from_secs(1);
    let mut setting_error: Option<String> = None;
    let mut open_confirm_request: Option<ConfirmKind> = None;
    let mut last_status_sig = String::new();

    loop {
        let mut should_quit = false;
        let mut got_mutating_cmd = false;
        let mut got_discovery_cmd = false;
        let mut pure_poll_update = false;

        match cmd_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(first) => {
                let mut batch = vec![first];
                while let Ok(more) = cmd_rx.try_recv() {
                    batch.push(more);
                }
                let only_poll_req = batch
                    .iter()
                    .all(|c| matches!(c, CoreCommand::UpdatePollRequest(_)));
                pure_poll_update = only_poll_req;
                let _gate = if only_poll_req {
                    None
                } else {
                    Some(rekord_ripper_discovery::library_gate())
                };
                for cmd in batch {
                    match cmd {
                        CoreCommand::Shutdown => {
                            should_quit = true;
                        }
                        CoreCommand::UpdatePollRequest(next) => {
                            req = next;
                        }
                        CoreCommand::Reload => {
                            got_mutating_cmd = true;
                            match session.reload_rows() {
                                Ok(()) => session
                                    .status
                                    .ok(format!("Reloaded {} rows.", session.rows.len())),
                                Err(e) => session.status.err(format!("reload failed: {e}")),
                            }
                            session.reload_queue();
                        }
                        CoreCommand::SetBypassRekordboxCheck(on) => {
                            session.safety.bypass_rekordbox_check = on;
                        }
                        CoreCommand::SetCopyOpts { replace, lock } => {
                            session.copy_opts.replace = replace;
                            session.copy_opts.lock = lock;
                        }
                        CoreCommand::SetAutoAdvance(on) => {
                            session.set_auto_advance(on);
                        }
                        CoreCommand::CreatePlaylist { name, parent } => {
                            let _ = session.create_playlist(&name, parent);
                        }
                        CoreCommand::RenamePlaylist { id, name } => {
                            let _ = session.rename_playlist(&id, &name);
                        }
                        CoreCommand::DeletePlaylist(id) => {
                            let _ = session.delete_playlist(&id);
                        }
                        CoreCommand::MovePlaylist {
                            playlist,
                            parent,
                            before,
                        } => {
                            let _ = session.move_playlist(&playlist, parent, before);
                        }
                        CoreCommand::AddToPlaylist {
                            playlist,
                            tracks,
                            before,
                        } => {
                            let _ = session.add_to_playlist(&playlist, tracks, before);
                        }
                        CoreCommand::RemoveFromPlaylist { playlist, tracks } => {
                            let _ = session.remove_from_playlist(&playlist, tracks);
                        }
                        CoreCommand::MoveInPlaylist {
                            playlist,
                            tracks,
                            before,
                        } => {
                            let _ = session.move_in_playlist(&playlist, tracks, before);
                        }
                        CoreCommand::DeleteTracks { tracks, with_audio } => {
                            let refs: Vec<(&str, &str)> = tracks
                                .iter()
                                .map(|(id, uuid)| (id.as_str(), uuid.as_str()))
                                .collect();
                            let eligible = session.delete_tracks(&refs, with_audio);
                            if with_audio && !eligible.is_empty() {
                                let mut moved = 0u32;
                                let mut failed = 0u32;
                                let mut first_err = String::new();
                                for p in eligible {
                                    match crate::os_win::move_to_recycle_bin(std::path::Path::new(
                                        &p,
                                    )) {
                                        Ok(()) => moved += 1,
                                        Err(e) => {
                                            failed += 1;
                                            if first_err.is_empty() {
                                                first_err = format!("{e:#}");
                                            }
                                        }
                                    }
                                }
                                if failed > 0 {
                                    session.status.warn(format!(
                                        "Moved {moved} file(s) to Recycle Bin; {failed} failed ({first_err})."
                                    ));
                                } else {
                                    session
                                        .status
                                        .ok(format!("Moved {moved} audio file(s) to Recycle Bin."));
                                }
                            }
                        }
                        CoreCommand::BuildTransfer { src_id, dst_ids } => {
                            session.build_pending(&src_id, dst_ids);
                        }
                        CoreCommand::AcceptConfirm(kind) => {
                            let _ = session.accept(kind);
                        }
                        CoreCommand::AcceptAnalyzeWithoutLock => {
                            let _ = session.accept_analyze_without_lock();
                        }
                        CoreCommand::CancelConfirm(kind) => {
                            session.cancel(kind);
                        }
                        CoreCommand::PerformNotice(id) => {
                            let action = session
                                .status
                                .since(0)
                                .find(|n| n.id == id)
                                .and_then(|n| n.action.clone());
                            if let Some(action) = action {
                                match action {
                                    NoticeAction::OpenBuyPage { src_id, item } => {
                                        let offer = session
                                            .shop
                                            .find(src_id.as_deref(), &item)
                                            .map(|(_, r)| r.offer.clone());
                                        match offer {
                                            Some(o) => session.open_offer(&o),
                                            None => session.status.warn("Offer no longer listed."),
                                        }
                                    }
                                    NoticeAction::Research { src_id } => {
                                        let _ = session.research(Some(&src_id));
                                    }
                                    NoticeAction::ImportDownloads => session.start_import(),
                                    NoticeAction::CheckDownloads => session.start_apply(),
                                    NoticeAction::ForceEntry { entry_id } => {
                                        session.start_force(entry_id);
                                    }
                                    NoticeAction::ForgetEntry { entry_id } => {
                                        session.forget_entry(entry_id);
                                    }
                                    NoticeAction::Review(kind) => {
                                        open_confirm_request = Some(kind);
                                    }
                                    NoticeAction::UndoPlaylistEdit { token } => {
                                        let _ = session.undo_playlist_edit(token);
                                    }
                                    NoticeAction::FillBasket
                                    | NoticeAction::NextBasketBatch { .. }
                                    | NoticeAction::AllowWritesWhileRunning => {}
                                }
                            }
                        }
                        CoreCommand::ShopTrack(id) => {
                            let _ = session.shop_track(&id);
                        }
                        CoreCommand::ShopBasket(ids) => {
                            let _ = session.shop_basket(&ids);
                        }
                        CoreCommand::ResearchTrack(id) => {
                            let _ = session.research(Some(&id));
                        }
                        CoreCommand::StartFetch {
                            src_id,
                            item_ref,
                            fallback_src,
                        } => {
                            let fb = (!fallback_src.is_empty()).then_some(fallback_src);
                            let _ = session.start_fetch(Some(&src_id), &item_ref, fb);
                        }
                        CoreCommand::CancelFetch(item_ref) => {
                            let _ = session.cancel_fetch(&item_ref);
                        }
                        CoreCommand::OpenOffer { src_id, item_ref } => {
                            if let Some((_, ranked)) = session
                                .shop
                                .find(Some(&src_id), &item_ref)
                                .map(|(g, o)| (g, o.clone()))
                            {
                                session.open_offer(&ranked.offer);
                            }
                        }
                        CoreCommand::QueueLocalFile { src_id, path } => {
                            let _ = session.queue_file(&src_id, &path);
                        }
                        CoreCommand::ImportLocalFiles { paths, playlist_id } => {
                            session.import_local_files(paths, playlist_id);
                        }
                        CoreCommand::RelocateTrack { content_id, path } => {
                            session.relocate_track(content_id, path);
                        }
                        CoreCommand::AutoRelocate {
                            track_ids,
                            search_dirs,
                        } => {
                            session.auto_relocate(track_ids, search_dirs);
                        }
                        CoreCommand::StartImport => session.start_import(),
                        CoreCommand::StartApply => session.start_apply(),
                        CoreCommand::RetryEntry(id) => session.retry_entry(id),
                        CoreCommand::ForgetEntry(id) => session.forget_entry(id),
                        CoreCommand::StartForce(id) => session.start_force(id),
                        CoreCommand::StartClearQueue => session.start_clear_queue(),
                        CoreCommand::StartAnalyzeTracks {
                            ids,
                            mode,
                            lock_mode,
                            include_locked,
                        } => {
                            let m = mode.unwrap_or_else(|| session.configured_phaseit_mode());
                            let _ =
                                session.start_analyze_tracks(&ids, m, lock_mode, include_locked);
                        }
                        CoreCommand::DownloadPhaseItModel => {
                            let _ = session.download_phaseit_model();
                        }
                        CoreCommand::DeckLoad(track_id) => {
                            session.deck_load(&track_id);
                        }
                        CoreCommand::DeckAnalyze { track_id, mode } => {
                            let _ = session.deck_analyze(&track_id, mode);
                        }
                        CoreCommand::DeckSaveGrid {
                            track_id,
                            beats,
                            lock_mode,
                        } => {
                            let _ = session.deck_save_grid(&track_id, &beats, lock_mode);
                        }
                        CoreCommand::DeckSaveCues { track_id, cues } => {
                            let _ = session.deck_save_cues(&track_id, &cues);
                        }
                        CoreCommand::SetTracksLocked { ids, locked } => {
                            let _ = session.set_tracks_locked(&ids, locked);
                        }
                        CoreCommand::StartCoverSearch {
                            ids,
                            include_existing,
                        } => {
                            let _ = session.start_cover_search(&ids, include_existing);
                        }
                        CoreCommand::ApplyCoverSelections(json) => {
                            let _ = session.apply_cover_selections(&json);
                        }
                        CoreCommand::CancelCoverReview => {
                            session.cancel_cover_review();
                        }
                        CoreCommand::CopyCoverArt { src_id, dst_ids } => {
                            let _ = session.copy_cover_art(&src_id, &dst_ids);
                        }
                        CoreCommand::SetSetting { key, value } => {
                            setting_error = session
                                .set_setting(&key, &value)
                                .err()
                                .map(|e| format!("{e:#}"));
                        }
                        CoreCommand::SetCredential { key, value } => {
                            setting_error = session
                                .set_credential(&key, &value)
                                .err()
                                .map(|e| format!("{e:#}"));
                        }
                        CoreCommand::DiscoveryCommand(json) => {
                            got_discovery_cmd = true;
                            let _ = discovery.command(&json);
                        }
                    }
                    if !only_poll_req && !got_discovery_cmd {
                        got_mutating_cmd = true;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if should_quit {
            break;
        }

        if !pure_poll_update {
            let _gate = rekord_ripper_discovery::library_gate();
            let lib_rev = rekord_ripper_discovery::library_revision();
            if lib_rev != last_lib_rev {
                let _ = session.reload_rows();
                last_lib_rev = lib_rev;
            }
            session.poll_if_due();
            session.pump_worker();
        }

        let rows_changed = session.rows_revision != last_rows_rev;
        let playlists_changed = session.playlists_revision != last_playlists_rev || rows_changed;
        let config_changed = session.config_revision != last_config_rev;
        let deck_changed = session.deck.revision != last_deck_rev;
        let cover_rev_changed = session.covers.review_revision != last_cover_rev;

        let default_filter = match &req.scope {
            Scope::Collection(c) => req
                .default_filters
                .get(&format!("{c:?}"))
                .cloned()
                .unwrap_or_default(),
            Scope::Playlist(_) => String::new(),
        };
        let vis_key = (
            session.rows_revision,
            session.playlists_revision,
            req.scope.clone(),
            req.query.clone(),
            default_filter.clone(),
        );
        let visible_changed = last_visible_key.as_ref() != Some(&vis_key);
        let insp_key = (session.rows_revision, req.inspected_id.clone());
        let inspection_changed = last_inspected.as_ref() != Some(&insp_key);

        let (disc_json, disc_changed) = if got_discovery_cmd
            || (!pure_poll_update && last_disc_poll.elapsed() >= Duration::from_millis(200))
        {
            last_disc_poll = std::time::Instant::now();
            let dj = discovery.snapshot();
            let changed = dj != last_discovery_json;
            (Some(dj), changed)
        } else {
            (None, false)
        };

        let notices: Vec<Notice> = session.status.since(last_notice_id).cloned().collect();
        if let Some(last) = notices.last() {
            last_notice_id = last.id;
        }

        let shop_progress = match &session.shop {
            ShopState::Idle => ShopProgress {
                outstanding: session.shop_outstanding(),
                ..Default::default()
            },
            ShopState::Searching {
                what, done, total, ..
            } => ShopProgress {
                busy: true,
                failed: None,
                text: what.clone(),
                done: *done,
                total: *total,
                outstanding: session.shop_outstanding(),
            },
            ShopState::Results { .. } => ShopProgress {
                outstanding: session.shop_outstanding(),
                ..Default::default()
            },
            ShopState::Failed(why) => ShopProgress {
                busy: false,
                failed: Some(why.clone()),
                text: why.clone(),
                done: 0,
                total: 0,
                outstanding: session.shop_outstanding(),
            },
        };

        let analyze_progress = match &session.analyze {
            AnalyzeState::Idle => AnalyzeProgress::default(),
            AnalyzeState::Downloading { pct, text } => AnalyzeProgress {
                kind: AnalyzeProgressKind::Downloading,
                text: text.clone(),
                done: *pct as usize,
                total: 100,
            },
            AnalyzeState::Running { done, total, text } => AnalyzeProgress {
                kind: AnalyzeProgressKind::Running,
                text: text.clone(),
                done: *done,
                total: *total,
            },
            AnalyzeState::Failed(why) => AnalyzeProgress {
                kind: AnalyzeProgressKind::Failed,
                text: why.clone(),
                done: 0,
                total: 0,
            },
        };

        let status_sig = format!(
            "{}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            session.status.text,
            session.status.level,
            session.rb_running,
            session.confirmations.kinds().count(),
            session.queue.entries.len(),
            session.fetch_queue.rows().count(),
            shop_progress.busy,
            shop_progress.done,
            analyze_progress.done,
            session.covers.status.done,
            session.covers.status.kind,
        );
        let status_changed = status_sig != last_status_sig;

        let need_emit = got_mutating_cmd
            || got_discovery_cmd
            || rows_changed
            || playlists_changed
            || config_changed
            || deck_changed
            || cover_rev_changed
            || visible_changed
            || inspection_changed
            || disc_changed
            || status_changed
            || open_confirm_request.is_some()
            || !notices.is_empty();

        if !need_emit {
            continue;
        }
        last_status_sig = status_sig;

        let rows = if rows_changed {
            last_rows_rev = session.rows_revision;
            Some(
                session
                    .rows
                    .iter()
                    .map(|r| ResolvedTrackRow {
                        artwork_path: r
                            .artwork
                            .as_deref()
                            .map(|p| session.db.resolve_analysis_path(p)),
                        row: r.clone(),
                    })
                    .collect(),
            )
        } else {
            None
        };
        let playlists = if playlists_changed {
            last_playlists_rev = session.playlists_revision;
            rekord_ripper::playlists::tree(&session.db).ok()
        } else {
            None
        };
        let collections = if playlists_changed {
            Some(session.collection_counts())
        } else {
            None
        };
        let visible_indices = if visible_changed {
            last_visible_key = Some(vis_key);
            Some(session.scoped_visible_filtered(&req.scope, &req.query, &default_filter))
        } else {
            None
        };
        let inspection = if inspection_changed || got_mutating_cmd {
            last_inspected = Some(insp_key);
            Some(req.inspected_id.as_deref().map(|id| TrackInspection {
                track_id: id.to_owned(),
                cue_marks: rekord_ripper::analysis::cue_marks(&session.db, id).unwrap_or_default(),
                suggestions: session.suggestions(id),
                answers: session.shop_answers(id),
            }))
        } else {
            None
        };
        let (settings, credentials, phaseit_model) = if config_changed {
            last_config_rev = session.config_revision;
            let s = session.settings().collect();
            let c = session.credentials().collect();
            let explicit = (!session.cfg.phaseit.model_path.trim().is_empty())
                .then(|| PathBuf::from(session.cfg.phaseit.model_path.trim()));
            let ms = model_status(explicit.as_deref()).ok().map(|m| {
                let avail = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4);
                (m, avail, resolve_threads(0))
            });
            (Some(s), Some(c), ms)
        } else {
            (None, None, None)
        };
        let deck = if deck_changed {
            last_deck_rev = session.deck.revision;
            let d = &session.deck;
            Some(DeckSnapshot {
                revision: d.revision,
                track_id: d.track_id.clone(),
                audio_path: d.audio_path.clone(),
                duration_sec: d.duration_sec,
                waveform: d.waveform.clone(),
                existing_beats: d.existing_beats.clone(),
                existing_cues: d.existing_cues.clone(),
                staged_grid: d.staged_grid.clone(),
                loading: d.loading,
                phaseit_busy: d.phaseit_busy,
                error: d.error.clone(),
            })
        } else {
            None
        };

        let cover_review = if cover_rev_changed {
            last_cover_rev = session.covers.review_revision;
            Some(session.covers.review.clone())
        } else {
            None
        };

        let analyze_reviews: Vec<AnalyzeReviewSnapshot> = session
            .confirmations
            .analyze()
            .map(|batch| {
                batch
                    .plans
                    .iter()
                    .cloned()
                    .map(|plan| AnalyzeReviewSnapshot {
                        plan,
                        will_lock: batch.lock,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let confirmations: Vec<ConfirmSnapshot> = session
            .confirmations
            .kinds()
            .filter_map(|k| {
                let view = session.confirm_view_for(k)?;
                let plans = session.plan_reviews(k);
                let reviews = if k == ConfirmKind::Analyze {
                    analyze_reviews.clone()
                } else {
                    Vec::new()
                };
                Some(ConfirmSnapshot {
                    kind: k,
                    view,
                    plans,
                    analyze_reviews: reviews,
                })
            })
            .collect();

        let offers: Vec<OfferSnapshot> = session
            .shop
            .flattened()
            .map(|(g, r): (&GroupOutcome, &RankedOffer)| OfferSnapshot {
                src_id: g.src_id.clone().unwrap_or_default(),
                group_label: g.label.clone(),
                offer: r.clone(),
                fetch: session.offer_fetch(&r.offer.item_ref),
            })
            .collect();

        let mut shop_track_states = HashMap::new();
        for row in &session.rows {
            match session.shop_track_state(&row.id) {
                ShopTrackState::Untouched => {}
                ShopTrackState::Queued => {
                    shop_track_states.insert(row.id.clone(), -1);
                }
                ShopTrackState::Done(n) => {
                    shop_track_states.insert(row.id.clone(), n as i64);
                }
            }
        }

        let downloads: Vec<DownloadSnapshot> = session
            .fetch_queue
            .rows()
            .map(|r| DownloadSnapshot {
                what: r.what.to_owned(),
                item_ref: r.item.clone(),
                stage: r.stage,
                note: r.note.unwrap_or("").to_owned(),
            })
            .collect();

        let work_in_flight = session
            .work_in_flight()
            .into_iter()
            .map(|(k, n)| format!("{n} {}(s) still running", k.label()))
            .collect::<Vec<_>>()
            .join(", ");

        let discovery_out = if disc_changed && let Some(dj) = disc_json {
            last_discovery_json = dj.clone();
            Some(dj)
        } else {
            None
        };

        let _ = snap_tx.send(UiSnapshot {
            open_error: None,
            status_text: session.status.text.clone(),
            status_level: session.status.level,
            rekordbox_running: session.rb_running,
            bypass_rekordbox_check: session.safety.bypass_rekordbox_check,
            copy_replace: session.copy_opts.replace,
            copy_lock: session.copy_opts.lock,
            unresolved_errors: session.unresolved_errors,
            work_in_flight,
            rows,
            playlists,
            collections,
            visible_indices,
            inspection,
            notices,
            confirmations,
            open_confirm_request: open_confirm_request.take(),
            queue_entry_labels: session
                .queue
                .entries
                .iter()
                .map(|e| {
                    (
                        e.id,
                        rekord_ripper::session::view::entry_state(&session, e).0,
                    )
                })
                .collect(),
            queue_entries: session.queue.entries.clone(),
            shop_progress,
            offers,
            shop_track_states,
            downloads,
            analyze_progress,
            cover_status: session.covers.status.clone(),
            cover_review,
            settings,
            credentials,
            phaseit_model,
            deck,
            discovery_json: discovery_out,
            config_path: Some(session.config_path().to_path_buf()),
            setting_error: setting_error.take(),
        });
        on_snapshot();
    }

    discovery.stop();
}
