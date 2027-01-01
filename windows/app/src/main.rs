#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod artwork;
mod audio_deck;
mod core_worker;
mod messages;
mod os_win;
mod prefs;
mod state;
mod ui;
mod waveform;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rekord_ripper::analysis::EditableCue;
use rekord_ripper::anlz::BeatEntry;
use rekord_ripper::format::Origin;
use rekord_ripper::phaseit::grid_edit::{EditScope, GridEditOp};
use rekord_ripper::session::StatusLevel;
use rekord_ripper::session::collections::Collection;
use rekord_ripper::session::covers::STRONG_COVER_SCORE;
use windows_reactor::*;

use crate::artwork::ArtworkCache;
use crate::audio_deck::AudioDeck;
use crate::core_worker::{CoreCommand, CoreHandle};
use crate::messages::AppMessage;
use crate::state::{
    ActiveDialog, AppScope, AppState, DeckEditScope, MoveDir, SearchHint, display_title,
    slot_index_to_kind,
};
use crate::ui::{
    BG_APP, BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD, TONE_WARN,
};
use crate::waveform::renderer::WaveformRenderer;

struct RekordRipperApp {
    state: AppState,
    core: CoreHandle,
    artwork: Arc<ArtworkCache>,
    updater: os_win::Updater,
    update_tx: std::sync::mpsc::Sender<os_win::UpdateEvent>,
    update_rx: std::sync::mpsc::Receiver<os_win::UpdateEvent>,
    pending_update: Option<velopack::UpdateInfo>,

    // Audio & D3D11 Beat Grid Deck
    audio_deck: Rc<RefCell<AudioDeck>>,
    detail_ref: ElementRef<SwapChainPanel>,
    overview_ref: ElementRef<SwapChainPanel>,
    detail_renderer: Rc<RefCell<Option<Arc<WaveformRenderer>>>>,
    overview_renderer: Rc<RefCell<Option<Arc<WaveformRenderer>>>>,
    detail_binding: Option<SwapChainPanelBinding>,
    overview_binding: Option<SwapChainPanelBinding>,
    _detail_obs: ElementObservation,
    _overview_obs: ElementObservation,
    detail_width_pt: f64,
    overview_width_pt: f64,
    metronome_on: bool,
    scrub_start_x: f64,
    scrub_start_sec: f64,
    dragging_detail: bool,
    dragging_overview: bool,
    loaded_audio_path: Option<std::path::PathBuf>,
    autosave_deadline: Option<Instant>,
    _tick_timer: Option<ComponentTimer>,
}

impl RekordRipperApp {
    fn sync_poll_request(&self) {
        self.core
            .send(CoreCommand::UpdatePollRequest(self.state.poll_request()));
    }

    fn ensure_renderer(
        &mut self,
        is_overview: bool,
        binding: SwapChainPanelBinding,
        width: f64,
        height: f64,
        scale: f32,
        context: &ComponentContext<Self>,
    ) {
        let px_w = (width * scale as f64).round().max(2.0) as u32;
        let px_h = (height * scale as f64).round().max(2.0) as u32;
        let saved_binding = if is_overview {
            &mut self.overview_binding
        } else {
            &mut self.detail_binding
        };
        let needs_bind = *saved_binding != Some(binding);
        *saved_binding = Some(binding);

        let slot = if is_overview {
            &self.overview_renderer
        } else {
            &self.detail_renderer
        };

        if let Some(existing) = slot.borrow().as_ref() {
            existing.resize(px_w, px_h, scale);
            if needs_bind {
                let unknown = existing.swap_chain_as_reactor_unknown();
                let panel_ref = if is_overview {
                    &self.overview_ref
                } else {
                    &self.detail_ref
                };
                let label = if is_overview { "overview" } else { "detail" };
                let sender = context.sender();
                let _ = panel_ref.request_set_swap_chain(unknown, move |res| {
                    let _ = sender.send(AppMessage::SwapChainBound(
                        label,
                        res.map_err(|e| format!("{e:?}")),
                    ));
                });
                existing.request_render();
            }
            return;
        }

        let clock = self.audio_deck.borrow().display_clock();
        match WaveformRenderer::new(clock, is_overview, px_w, px_h, scale) {
            Ok(renderer) => {
                renderer.set_zoom(self.state.prefs.deck_points_per_sec);
                let unknown = renderer.swap_chain_as_reactor_unknown();
                let renderer = Arc::new(renderer);
                let r_for_listener = Arc::clone(&renderer);
                self.audio_deck
                    .borrow_mut()
                    .add_scrub_listener(Arc::new(move || r_for_listener.request_render()));

                let panel_ref = if is_overview {
                    &self.overview_ref
                } else {
                    &self.detail_ref
                };
                let label = if is_overview { "overview" } else { "detail" };
                let sender = context.sender();
                let _ = panel_ref.request_set_swap_chain(unknown, move |res| {
                    let _ = sender.send(AppMessage::SwapChainBound(
                        label,
                        res.map_err(|e| format!("{e:?}")),
                    ));
                });
                *slot.borrow_mut() = Some(renderer);
                self.push_deck_data_to_renderers();
            }
            Err(err) => {
                let label = if is_overview { "overview" } else { "detail" };
                let _ = context.sender().send(AppMessage::SwapChainBound(
                    label,
                    Err(format!("D3D11 init failed: {err:#}")),
                ));
            }
        }
    }

    fn detach_deck_swap_chains(&mut self) {
        let _ = self.detail_ref.request_clear_swap_chain(|_| {});
        let _ = self.overview_ref.request_clear_swap_chain(|_| {});
        self.detail_binding = None;
        self.overview_binding = None;
    }

    fn push_deck_data_to_renderers(&self) {
        let beats = self.state.deck.active_beats();
        let anchors = self.state.deck.active_anchors();
        let cues = self.state.deck.active_cue_marks();
        let zoom = self.state.prefs.deck_points_per_sec;
        let playing = self.audio_deck.borrow().is_playing();

        self.audio_deck.borrow_mut().update_beats(beats);

        if let Some(snap) = self.state.deck.snapshot.as_ref() {
            let dur = snap.duration_sec;
            if let Some(ref wf) = snap.waveform {
                if let Some(r) = self.detail_renderer.borrow().as_ref() {
                    r.set_waveform(&wf.detail, wf.fps as f64, dur);
                }
                if let Some(r) = self.overview_renderer.borrow().as_ref() {
                    r.set_waveform(&wf.overview, wf.fps as f64, dur);
                }
            }
        }

        for r in [
            self.detail_renderer.borrow().as_ref().cloned(),
            self.overview_renderer.borrow().as_ref().cloned(),
        ]
        .into_iter()
        .flatten()
        {
            r.set_beats(beats);
            r.set_anchors(anchors);
            r.set_cues(&cues);
            r.set_zoom(zoom);
            r.set_playback_state(playing);
        }
    }

    fn sync_audio_to_deck_snapshot(&mut self) {
        let desired = self
            .state
            .deck
            .snapshot
            .as_ref()
            .and_then(|s| s.audio_path.clone());
        let dur_hint = self
            .state
            .deck
            .snapshot
            .as_ref()
            .map(|s| s.duration_sec)
            .unwrap_or(0.0);
        if desired != self.loaded_audio_path {
            self.loaded_audio_path = desired.clone();
            let first_cue_sec = self
                .state
                .deck
                .working_cues
                .iter()
                .map(|c| c.in_msec as f64 / 1000.0)
                .min_by(|a, b| a.total_cmp(b))
                .unwrap_or(0.0);
            let mut deck = self.audio_deck.borrow_mut();
            deck.load(desired.as_deref(), dur_hint);
            if first_cue_sec > 0.0 {
                deck.set_cue(Some(first_cue_sec));
            }
        }
        self.push_deck_data_to_renderers();
    }

    fn sync_playback_to_renderers(&self) {
        let playing = self.audio_deck.borrow().is_playing();
        if let Some(r) = self.detail_renderer.borrow().as_ref() {
            r.set_playback_state(playing);
        }
        if let Some(r) = self.overview_renderer.borrow().as_ref() {
            r.set_playback_state(playing);
        }
    }

    fn schedule_autosave(&mut self) {
        if self.state.deck_can_write() {
            self.autosave_deadline = Some(Instant::now() + Duration::from_millis(650));
            self.state.deck.save_status = "Saving…".into();
        }
    }

    fn flush_autosave(&mut self) {
        self.autosave_deadline = None;
        if !self.state.deck_can_write() {
            return;
        }
        let Some(track_id) = self.state.deck.loaded_track_id.clone() else {
            return;
        };
        if self.state.deck.grid_dirty && !self.state.deck.working_beats.is_empty() {
            let beats: Vec<BeatEntry> = self
                .state
                .deck
                .working_beats
                .iter()
                .map(|b| BeatEntry {
                    beat_number: b.beat_number.clamp(1, 4),
                    tempo_x100: b.tempo_x100,
                    time_ms: b.time_ms,
                })
                .collect();
            self.core.send(CoreCommand::DeckSaveGrid {
                track_id: track_id.clone(),
                beats,
                lock_mode: None,
            });
            self.state.deck.grid_dirty = false;
            self.state.deck.save_status = "Saved".into();
        }
        if self.state.deck.cues_dirty {
            self.core.send(CoreCommand::DeckSaveCues {
                track_id,
                cues: self.state.deck.working_cues.clone(),
            });
            self.state.deck.cues_dirty = false;
            self.state.deck.save_status = "Saved".into();
        }
    }

    fn quantized_playhead_ms(&self) -> i64 {
        let cur = self.audio_deck.borrow().playhead_sec();
        let target_sec = if self.state.prefs.deck_quantize {
            let beats = self.state.deck.active_beats();
            beats
                .iter()
                .min_by(|a, b| {
                    (a.time_sec - cur)
                        .abs()
                        .total_cmp(&(b.time_sec - cur).abs())
                })
                .map(|b| b.time_sec)
                .unwrap_or(cur)
        } else {
            cur
        };
        (target_sec.max(0.0) * 1000.0).round() as i64
    }

    fn current_edit_scope(&self) -> EditScope {
        match self.state.deck.edit_scope {
            DeckEditScope::WholeTrack => EditScope::WholeTrack,
            DeckEditScope::FromHere => EditScope::FromPosition,
        }
    }

    fn handle_playlist_move_dir(&self, id: &str, dir: MoveDir) {
        let Some(node) = self.state.playlists.iter().find(|p| p.id == id) else {
            return;
        };
        let parent = node.parent.clone();
        let sibs = self.state.playlist_siblings(parent.as_deref());
        let Some(idx) = sibs.iter().position(|p| p.id == id) else {
            return;
        };
        let before: Option<String> = match dir {
            MoveDir::Up if idx > 0 => Some(sibs[idx - 1].id.clone()),
            MoveDir::Down if idx + 1 < sibs.len() => sibs.get(idx + 2).map(|p| p.id.clone()),
            MoveDir::Top if idx > 0 => Some(sibs[0].id.clone()),
            MoveDir::Bottom if idx + 1 < sibs.len() => None,
            _ => return,
        };
        self.core.send(CoreCommand::MovePlaylist {
            playlist: id.to_owned(),
            parent,
            before,
        });
    }

    fn handle_move_selected_tracks(&self, dir: MoveDir) {
        let Some(pid) = self.state.active_playlist_id().map(str::to_owned) else {
            return;
        };
        if !self.state.can_reorder_playlist() {
            return;
        }
        let ordered_ids: Vec<String> = self
            .state
            .sorted_rows
            .iter()
            .map(|e| self.state.rows[e.row_index].row.id.clone())
            .collect();
        let selected_positions: Vec<usize> = ordered_ids
            .iter()
            .enumerate()
            .filter(|(_, id)| self.state.selection.contains(*id))
            .map(|(i, _)| i)
            .collect();
        if selected_positions.is_empty() {
            return;
        }
        let tracks: Vec<String> = selected_positions
            .iter()
            .map(|&i| ordered_ids[i].clone())
            .collect();
        let first = selected_positions[0];
        let last = *selected_positions.last().unwrap();
        let before: Option<String> = match dir {
            MoveDir::Up if first > 0 => Some(ordered_ids[first - 1].clone()),
            MoveDir::Down if last + 1 < ordered_ids.len() => ordered_ids.get(last + 2).cloned(),
            MoveDir::Top if first > 0 => Some(ordered_ids[0].clone()),
            MoveDir::Bottom if last + 1 < ordered_ids.len() => None,
            _ => return,
        };
        self.core.send(CoreCommand::MoveInPlaylist {
            playlist: pid,
            tracks,
            before,
        });
    }
}

impl Component for RekordRipperApp {
    type Input = ();
    type Message = AppMessage;

    fn create(_input: &(), context: &ComponentContext<Self>) -> Self {
        let state = AppState::new();
        let core = CoreHandle::spawn(|| {});
        core.send(CoreCommand::SetCopyOpts {
            replace: state.prefs.replace_cues,
            lock: state.prefs.lock_after_copy,
        });
        core.send(CoreCommand::SetAutoAdvance(state.prefs.auto_advance));
        core.send(CoreCommand::UpdatePollRequest(state.poll_request()));

        let audio_deck = Rc::new(RefCell::new(AudioDeck::new()));
        audio_deck
            .borrow_mut()
            .set_metronome_volume(state.prefs.metronome_volume);

        let detail_ref = ElementRef::<SwapChainPanel>::new();
        let overview_ref = ElementRef::<SwapChainPanel>::new();

        let s1 = context.sender();
        let detail_obs = detail_ref.observe_surface_metrics(move |ev| {
            if let SwapChainPanelEvent::Metrics {
                binding,
                width,
                height,
                scale_x,
                ..
            } = ev
            {
                let _ = s1.send(AppMessage::DetailMetrics {
                    binding,
                    width,
                    height,
                    scale: scale_x,
                });
            }
        });

        let s2 = context.sender();
        let overview_obs = overview_ref.observe_surface_metrics(move |ev| {
            if let SwapChainPanelEvent::Metrics {
                binding,
                width,
                height,
                scale_x,
                ..
            } = ev
            {
                let _ = s2.send(AppMessage::OverviewMetrics {
                    binding,
                    width,
                    height,
                    scale: scale_x,
                });
            }
        });

        let timer = context.set_timeout(Duration::from_millis(66), AppMessage::Tick);
        let updater = os_win::Updater::new();
        let (update_tx, update_rx) = std::sync::mpsc::channel();
        if state.prefs.auto_check_updates {
            updater.start_check(false, update_tx.clone());
        }

        Self {
            state,
            core,
            artwork: ArtworkCache::new(),
            updater,
            update_tx,
            update_rx,
            pending_update: None,
            audio_deck,
            detail_ref,
            overview_ref,
            detail_renderer: Rc::new(RefCell::new(None)),
            overview_renderer: Rc::new(RefCell::new(None)),
            detail_binding: None,
            overview_binding: None,
            _detail_obs: detail_obs,
            _overview_obs: overview_obs,
            detail_width_pt: 800.0,
            overview_width_pt: 800.0,
            metronome_on: false,
            scrub_start_x: 0.0,
            scrub_start_sec: 0.0,
            dragging_detail: false,
            dragging_overview: false,
            loaded_audio_path: None,
            autosave_deadline: None,
            _tick_timer: Some(timer),
        }
    }

    fn update(&mut self, message: AppMessage, context: &ComponentContext<Self>) {
        match message {
            AppMessage::DrainCore | AppMessage::ArtworkReady => {
                let mut deck_changed = false;
                for snap in self.core.drain_snapshots() {
                    if self.state.apply_snapshot(snap) {
                        deck_changed = true;
                    }
                }
                if deck_changed {
                    self.sync_audio_to_deck_snapshot();
                }
            }
            AppMessage::Tick => {
                // Drain any pending core worker snapshots at ~15 Hz alongside playhead updates.
                let mut deck_changed = false;
                for snap in self.core.drain_snapshots() {
                    if self.state.apply_snapshot(snap) {
                        deck_changed = true;
                    }
                }
                if deck_changed {
                    self.sync_audio_to_deck_snapshot();
                }

                if let Some(deadline) = self.autosave_deadline
                    && Instant::now() >= deadline
                {
                    self.flush_autosave();
                }

                if let Some(deadline) = self.state.toast_deadline
                    && Instant::now() >= deadline
                {
                    self.state.toast_notice = None;
                    self.state.toast_deadline = None;
                }

                while let Ok(ev) = self.update_rx.try_recv() {
                    match ev {
                        os_win::UpdateEvent::UpToDate { interactive } => {
                            self.state.update_busy = false;
                            let msg = format!(
                                "Rekord Ripper v{} is up to date.",
                                self.updater.current_version()
                            );
                            self.state.update_status = Some(msg.clone());
                            if interactive {
                                self.state.status_text = msg;
                                self.state.status_level = StatusLevel::Ok;
                            }
                        }
                        os_win::UpdateEvent::Available {
                            version,
                            notes,
                            info,
                        } => {
                            self.state.update_busy = false;
                            let msg = format!("Rekord Ripper v{version} is available.");
                            self.state.update_status = Some(msg.clone());
                            self.state.status_text = msg;
                            self.state.status_level = StatusLevel::Ok;
                            self.pending_update = Some(*info);
                            self.state.settings_open = false;
                            self.state.active_dialog =
                                Some(ActiveDialog::UpdateAvailable { version, notes });
                        }
                        os_win::UpdateEvent::DownloadProgress { version, percent } => {
                            self.state.update_busy = true;
                            let msg = format!("Downloading Rekord Ripper v{version}… {percent}%");
                            self.state.update_status = Some(msg.clone());
                            self.state.status_text = msg;
                            self.state.status_level = StatusLevel::Info;
                        }
                        os_win::UpdateEvent::Restarting { version } => {
                            self.state.update_busy = true;
                            let msg = format!("Installing v{version} and restarting…");
                            self.state.update_status = Some(msg.clone());
                            self.state.status_text = msg;
                            self.state.status_level = StatusLevel::Ok;
                        }
                        os_win::UpdateEvent::Unavailable {
                            reason,
                            interactive,
                        } => {
                            self.state.update_busy = false;
                            if interactive {
                                self.state.update_status = Some(reason.clone());
                                self.state.status_text = reason;
                                self.state.status_level = StatusLevel::Info;
                            }
                        }
                        os_win::UpdateEvent::Error {
                            detail,
                            interactive,
                        } => {
                            self.state.update_busy = false;
                            if interactive {
                                let msg = format!("Update check failed: {detail}");
                                self.state.update_status = Some(msg.clone());
                                self.state.status_text = msg;
                                self.state.status_level = StatusLevel::Err;
                            }
                        }
                    }
                }

                let ph = self.audio_deck.borrow().playhead_sec();
                let dur = self
                    .state
                    .deck
                    .snapshot
                    .as_ref()
                    .map(|s| s.duration_sec)
                    .filter(|&d| d > 0.0)
                    .unwrap_or_else(|| self.audio_deck.borrow().duration_sec());
                self.state.playhead_label = format!(
                    "{}:{:05.2} / {}:{:02}",
                    (ph / 60.0) as u32,
                    ph % 60.0,
                    (dur / 60.0) as u32,
                    (dur % 60.0) as u32
                );
                self._tick_timer =
                    Some(context.set_timeout(Duration::from_millis(66), AppMessage::Tick));
            }
            AppMessage::Reload => {
                self.artwork.invalidate_all();
                self.core.send(CoreCommand::Reload);
            }
            AppMessage::RequestQuit => {
                if !self.state.work_in_flight.is_empty() {
                    self.state.active_dialog = Some(ActiveDialog::QuitWarning {
                        detail: format!(
                            "Background work in progress: {}. Quit anyway?",
                            self.state.work_in_flight
                        ),
                    });
                } else {
                    self.flush_autosave();
                    self.core.send(CoreCommand::Shutdown);
                    let _ = context.close_window();
                }
            }
            AppMessage::ConfirmQuit => {
                self.flush_autosave();
                self.core.send(CoreCommand::Shutdown);
                let _ = context.close_window();
            }

            // Navigation & Search
            AppMessage::SelectScope(scope) => {
                let leaving_deck =
                    self.state.scope != AppScope::Discovery && scope == AppScope::Discovery;
                if leaving_deck {
                    self.detach_deck_swap_chains();
                }
                self.state.scope = scope;
                self.state.selection.clear();
                self.state.primary_selection = None;
                self.sync_poll_request();
            }
            AppMessage::ToggleFolder(id) => {
                if !self.state.collapsed_folders.remove(&id) {
                    self.state.collapsed_folders.insert(id);
                }
            }
            AppMessage::QueryChanged(q) => {
                if self.state.scope == AppScope::Discovery {
                    self.state.discovery_query = q;
                } else {
                    self.state.query = q;
                    self.sync_poll_request();
                }
            }
            AppMessage::ToggleDeck => {
                self.state.deck_shown = !self.state.deck_shown;
                self.state.prefs.deck_shown = self.state.deck_shown;
                self.state.prefs.save();
                if !self.state.deck_shown {
                    self.detach_deck_swap_chains();
                } else if self.state.deck.loaded_track_id.is_none()
                    && let Some(id) = self.state.primary_selection.clone()
                {
                    self.core.send(CoreCommand::DeckLoad(id));
                }
            }
            AppMessage::ToggleInspector => {
                self.state.inspector_shown = !self.state.inspector_shown;
                self.state.prefs.inspector_shown = self.state.inspector_shown;
                self.state.prefs.save();
            }
            AppMessage::ToggleActivity => {
                self.state.activity_shown = !self.state.activity_shown;
            }
            AppMessage::ToggleSyncHistory => {
                self.state.activity_sync_history_expanded =
                    !self.state.activity_sync_history_expanded;
            }
            AppMessage::DismissDiscoveryError(id) => {
                self.state.dismissed_discovery_error_id = Some(id);
            }
            AppMessage::OpenSettings => {
                self.state.settings_open = !self.state.settings_open;
                if !self.state.settings_open {
                    let source_changed = self.state.setting_drafts.keys().any(|k| {
                        k.starts_with("soulseek.")
                            || k.starts_with("bandcamp.")
                            || k.starts_with("soundcloud.")
                    }) || !self.state.credential_drafts.is_empty();
                    self.state.setting_drafts.clear();
                    self.state.credential_drafts.clear();
                    if source_changed && self.state.discovery.configured {
                        self.core.send(CoreCommand::DiscoveryCommand(
                            r#"{"action":"refresh_all_offers"}"#.into(),
                        ));
                    }
                    if self.state.discovery_settings_dirty && !self.state.discovery.live {
                        let d = &self.state.discovery_settings_draft;
                        let cmd = serde_json::json!({
                            "action": "save_settings",
                            "profile": d.soundcloud.as_deref().unwrap_or(""),
                            "soundcloud_playlist": d.soundcloud_playlist.as_deref().unwrap_or(""),
                            "link_inbox": d.link_inbox.as_deref().unwrap_or(""),
                            "singles": d.singles,
                            "albums": d.albums,
                            "downloads": d.downloads,
                            "playlist": d.playlist_prefix.as_deref().unwrap_or("").trim(),
                        })
                        .to_string();
                        self.core.send(CoreCommand::DiscoveryCommand(cmd));
                    }
                }
            }
            AppMessage::CheckForUpdates => {
                if !self.state.update_busy {
                    self.state.update_busy = true;
                    let msg = "Checking for updates…".to_owned();
                    self.state.update_status = Some(msg.clone());
                    self.state.status_text = msg;
                    self.state.status_level = StatusLevel::Info;
                    self.updater.start_check(true, self.update_tx.clone());
                }
            }
            AppMessage::OpenAcknowledgments => {
                self.state.settings_open = false;
                self.state.active_dialog = Some(ActiveDialog::Acknowledgments);
            }
            AppMessage::ShowSearchHelp => {
                self.state.active_dialog = Some(ActiveDialog::SearchHelp);
            }
            AppMessage::ShowAbout => {
                self.state.settings_open = false;
                self.state.active_dialog = Some(ActiveDialog::About);
            }

            // Table & Selection
            AppMessage::SortBy(col) => {
                self.state.toggle_sort(&col);
            }
            AppMessage::SelectTrack { id, ctrl, shift } => {
                if shift
                    && let Some(ref anchor) = self.state.primary_selection
                    && let (Some(a), Some(b)) = (
                        self.state
                            .sorted_rows
                            .iter()
                            .position(|e| self.state.rows[e.row_index].row.id == *anchor),
                        self.state
                            .sorted_rows
                            .iter()
                            .position(|e| self.state.rows[e.row_index].row.id == id),
                    )
                {
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    for entry in &self.state.sorted_rows[lo..=hi] {
                        self.state
                            .selection
                            .insert(self.state.rows[entry.row_index].row.id.clone());
                    }
                } else if ctrl {
                    if !self.state.selection.remove(&id) {
                        self.state.selection.insert(id.clone());
                    }
                    self.state.primary_selection = Some(id);
                } else {
                    self.state.selection.clear();
                    self.state.selection.insert(id.clone());
                    self.state.primary_selection = Some(id.clone());
                    if self.state.deck_shown {
                        self.flush_autosave();
                        self.core.send(CoreCommand::DeckLoad(id));
                    }
                }
                self.sync_poll_request();
            }
            AppMessage::SelectAllVisible => {
                if self.state.scope == AppScope::Discovery {
                    let keys: Vec<String> = ui::discovery::visible_discovery_rows(&self.state)
                        .into_iter()
                        .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
                        .collect();
                    self.state.discovery_selected_keys.clear();
                    for k in &keys {
                        self.state.discovery_selected_keys.insert(k.clone());
                    }
                    if self
                        .state
                        .discovery_selected_key
                        .as_ref()
                        .is_none_or(|p| !self.state.discovery_selected_keys.contains(p))
                    {
                        self.state.discovery_selected_key = keys.first().cloned();
                    }
                } else if !self.state.sorted_rows.is_empty() {
                    self.state.selection.clear();
                    for entry in self.state.sorted_rows.iter() {
                        self.state
                            .selection
                            .insert(self.state.rows[entry.row_index].row.id.clone());
                    }
                    if self
                        .state
                        .primary_selection
                        .as_ref()
                        .is_none_or(|p| !self.state.selection.contains(p))
                    {
                        self.state.primary_selection = Some(
                            self.state.rows[self.state.sorted_rows[0].row_index]
                                .row
                                .id
                                .clone(),
                        );
                    }
                    self.sync_poll_request();
                }
            }
            AppMessage::OpenTrackInDeck(id) => {
                self.flush_autosave();
                self.state.deck_shown = true;
                self.state.prefs.deck_shown = true;
                self.state.prefs.save();
                self.core.send(CoreCommand::DeckLoad(id));
            }
            AppMessage::DropFilesOnTrack { src_id, paths } => {
                for p in paths {
                    self.core.send(CoreCommand::QueueLocalFile {
                        src_id: src_id.clone(),
                        path: p,
                    });
                }
            }
            AppMessage::DropTracksOnTrack { src_id, dst_ids } => {
                self.core
                    .send(CoreCommand::BuildTransfer { src_id, dst_ids });
            }
            AppMessage::DropTracksOnPlaylist {
                playlist_id,
                track_ids,
            } => {
                self.core.send(CoreCommand::AddToPlaylist {
                    playlist: playlist_id,
                    tracks: track_ids,
                    before: None,
                });
            }

            // Playlist & Track mutations
            AppMessage::PromptNewPlaylist {
                parent_id,
                parent_name,
            } => {
                self.state.active_dialog = Some(ActiveDialog::NewPlaylist {
                    parent_id,
                    parent_name,
                    name: String::new(),
                });
            }
            AppMessage::PromptRenamePlaylist {
                id,
                current_name,
                is_folder,
            } => {
                self.state.active_dialog = Some(ActiveDialog::RenamePlaylist {
                    id,
                    original_name: current_name.clone(),
                    name: current_name,
                    is_folder,
                });
            }
            AppMessage::PromptDeletePlaylist { id, name } => {
                self.state.active_dialog = Some(ActiveDialog::DeletePlaylist { id, name });
            }
            AppMessage::MovePlaylistDir { id, dir } => {
                self.handle_playlist_move_dir(&id, dir);
            }
            AppMessage::MovePlaylistTo { id, parent } => {
                self.core.send(CoreCommand::MovePlaylist {
                    playlist: id,
                    parent,
                    before: None,
                });
            }
            AppMessage::MoveSelectedTracks(dir) => {
                self.handle_move_selected_tracks(dir);
            }
            AppMessage::RemoveSelectedFromPlaylist => {
                if let Some(pid) = self.state.active_playlist_id().map(str::to_owned) {
                    let tracks: Vec<String> = self.state.selection.iter().cloned().collect();
                    if !tracks.is_empty() {
                        self.core.send(CoreCommand::RemoveFromPlaylist {
                            playlist: pid,
                            tracks,
                        });
                    }
                }
            }
            AppMessage::PromptDeleteSelectedTracks => {
                let tracks = self.state.selected_tracks();
                if let Some(first) = tracks.first() {
                    let any_local_present = tracks
                        .iter()
                        .any(|t| t.row.origin == Origin::Local && t.row.present == Some(true));
                    self.state.active_dialog = Some(ActiveDialog::DeleteTracks {
                        ids: tracks.iter().map(|t| t.row.id.clone()).collect(),
                        count: tracks.len(),
                        first_title: display_title(&first.row).to_owned(),
                        any_local_present,
                        with_audio: false,
                    });
                }
            }
            AppMessage::PromptDefaultFilter(col) => {
                let saved = self
                    .state
                    .prefs
                    .collection_default_filters
                    .get(&format!("{col:?}"))
                    .cloned()
                    .unwrap_or_default();
                self.state.active_dialog = Some(ActiveDialog::DefaultFilter {
                    collection: col,
                    title: col.title().to_owned(),
                    value: saved,
                });
            }
            AppMessage::SetCopyOpts { replace, lock } => {
                self.state.prefs.replace_cues = replace;
                self.state.prefs.lock_after_copy = lock;
                self.state.prefs.save();
                self.core.send(CoreCommand::SetCopyOpts { replace, lock });
            }
            AppMessage::PromptBypassRekordbox => {
                self.state.active_dialog = Some(ActiveDialog::BypassRekordbox);
            }
            AppMessage::SetBypassRekordbox(on) => {
                self.core.send(CoreCommand::SetBypassRekordboxCheck(on));
            }

            // Shop, Downloads & Pending Queue
            AppMessage::BuildTransfer { src_id, dst_ids } => {
                self.core
                    .send(CoreCommand::BuildTransfer { src_id, dst_ids });
            }
            AppMessage::ShopSelected => {
                if self.state.selection.len() == 1 {
                    if let Some(id) = self.state.selection.iter().next().cloned() {
                        self.core.send(CoreCommand::ShopTrack(id));
                    }
                } else if !self.state.selection.is_empty() {
                    self.core
                        .send(CoreCommand::ShopBasket(self.state.selection.clone()));
                }
            }
            AppMessage::ShopTrack(id) => self.core.send(CoreCommand::ShopTrack(id)),
            AppMessage::ResearchTrack(id) => self.core.send(CoreCommand::ResearchTrack(id)),
            AppMessage::StartFetch {
                src_id,
                item_ref,
                fallback_src,
            } => self.core.send(CoreCommand::StartFetch {
                src_id,
                item_ref,
                fallback_src,
            }),
            AppMessage::CancelFetch(item_ref) => self.core.send(CoreCommand::CancelFetch(item_ref)),
            AppMessage::OpenOffer { src_id, item_ref } => {
                self.core.send(CoreCommand::OpenOffer { src_id, item_ref });
            }
            AppMessage::PickLocalFileForTrack(src_id) => {
                if let Ok(Some(path)) = os_win::pick_file(
                    None,
                    "Queue Local Audio File",
                    &[(
                        "Audio Files",
                        "*.flac;*.wav;*.aiff;*.aif;*.mp3;*.m4a;*.alac",
                    )],
                ) {
                    self.core.send(CoreCommand::QueueLocalFile { src_id, path });
                }
            }
            AppMessage::PromptImportLocalFiles { playlist_id } => {
                let target_playlist = playlist_id.or_else(|| {
                    self.state.active_playlist_id().and_then(|pid| {
                        self.state
                            .playlists
                            .iter()
                            .find(|p| p.id == pid && !p.folder && !p.smart)
                            .map(|p| p.id.clone())
                    })
                });
                let title = match target_playlist.as_deref().and_then(|pid| {
                    self.state
                        .playlists
                        .iter()
                        .find(|p| p.id == pid)
                        .map(|p| p.name.as_str())
                }) {
                    Some(name) => format!("Import Local Audio Files into \"{name}\""),
                    None => "Import Local Audio Files".to_string(),
                };
                if let Ok(paths) = os_win::pick_files(
                    None,
                    &title,
                    &[(
                        "Audio Files",
                        "*.flac;*.wav;*.aiff;*.aif;*.mp3;*.m4a;*.alac",
                    )],
                ) && !paths.is_empty()
                {
                    self.core.send(CoreCommand::ImportLocalFiles {
                        paths,
                        playlist_id: target_playlist,
                    });
                }
            }
            AppMessage::PromptRelocateTrack(content_id) => {
                let title = self
                    .state
                    .track_by_id(&content_id)
                    .map(|t| format!("Relocate \"{}\"", state::display_title(&t.row)))
                    .unwrap_or_else(|| "Relocate Audio File".to_string());
                if let Ok(Some(path)) = os_win::pick_file(
                    None,
                    &title,
                    &[(
                        "Audio Files",
                        "*.flac;*.wav;*.aiff;*.aif;*.mp3;*.m4a;*.alac",
                    )],
                ) {
                    self.core
                        .send(CoreCommand::RelocateTrack { content_id, path });
                }
            }
            AppMessage::PromptAutoRelocate(track_ids) => {
                let title = if track_ids.is_empty() {
                    "Choose Folder to Auto Relocate Missing Files".to_string()
                } else {
                    format!(
                        "Choose Folder to Auto Relocate {} Track(s)",
                        track_ids.len()
                    )
                };
                if let Ok(Some(dir)) = os_win::pick_folder(None, &title) {
                    self.core.send(CoreCommand::AutoRelocate {
                        track_ids,
                        search_dirs: vec![dir],
                    });
                }
            }
            AppMessage::StartImport => self.core.send(CoreCommand::StartImport),
            AppMessage::StartApply => self.core.send(CoreCommand::StartApply),
            AppMessage::RetryEntry(id) => self.core.send(CoreCommand::RetryEntry(id)),
            AppMessage::ForgetEntry(id) => self.core.send(CoreCommand::ForgetEntry(id)),
            AppMessage::StartForce(id) => self.core.send(CoreCommand::StartForce(id)),
            AppMessage::StartClearQueue => self.core.send(CoreCommand::StartClearQueue),

            // Confirmations & Notices
            AppMessage::PresentConfirm(kind) => {
                self.state.presented_confirm = Some(kind);
                self.state.activity_shown = false;
            }
            AppMessage::DismissConfirm => {
                self.state.presented_confirm = None;
            }
            AppMessage::AcceptConfirm(kind) => {
                self.state.presented_confirm = None;
                self.core.send(CoreCommand::AcceptConfirm(kind));
            }
            AppMessage::AcceptAnalyzeWithoutLock => {
                self.state.presented_confirm = None;
                self.core.send(CoreCommand::AcceptAnalyzeWithoutLock);
            }
            AppMessage::CancelConfirm(kind) => {
                self.state.presented_confirm = None;
                self.core.send(CoreCommand::CancelConfirm(kind));
            }
            AppMessage::PerformNotice(id) => {
                if let Some(n) = self.state.notices.iter().find(|n| n.id == id)
                    && matches!(
                        n.action,
                        Some(rekord_ripper::session::NoticeAction::AllowWritesWhileRunning)
                    )
                {
                    self.state.active_dialog = Some(ActiveDialog::BypassRekordbox);
                } else {
                    self.core.send(CoreCommand::PerformNotice(id));
                }
            }
            AppMessage::CopyText(txt) => {
                let _ = os_win::set_clipboard_text(&txt);
            }
            AppMessage::DismissToast => {
                self.state.toast_notice = None;
                self.state.toast_deadline = None;
            }

            // PhaseIt & Locks
            AppMessage::AnalyzeSelected(mode) => {
                let ids: Vec<String> = self.state.selection.iter().cloned().collect();
                if !ids.is_empty() {
                    self.core.send(CoreCommand::StartAnalyzeTracks {
                        ids,
                        mode,
                        lock_mode: None,
                        include_locked: None,
                    });
                }
            }
            AppMessage::SetSelectedLocked(locked) => {
                let ids: Vec<String> = self.state.selection.iter().cloned().collect();
                if !ids.is_empty() {
                    self.core.send(CoreCommand::SetTracksLocked { ids, locked });
                }
            }
            AppMessage::DownloadPhaseItModel => {
                self.core.send(CoreCommand::DownloadPhaseItModel);
            }
            AppMessage::RevealPath(path) => {
                let _ = os_win::reveal_in_explorer(&path);
            }

            // Beat Grid Deck (M4)
            AppMessage::DetailMetrics {
                binding,
                width,
                height,
                scale,
            } => {
                self.detail_width_pt = width.max(1.0);
                self.ensure_renderer(false, binding, width, height, scale, context);
            }
            AppMessage::OverviewMetrics {
                binding,
                width,
                height,
                scale,
            } => {
                self.overview_width_pt = width.max(1.0);
                self.ensure_renderer(true, binding, width, height, scale, context);
            }
            AppMessage::SwapChainBound(label, Err(e)) => {
                if label == "overview" {
                    self.overview_binding = None;
                } else {
                    self.detail_binding = None;
                }
                self.state.status_text = format!("Waveform D3D11 error: {e}");
                self.state.status_level = StatusLevel::Err;
            }
            AppMessage::SwapChainBound(_, Ok(())) => {
                self.push_deck_data_to_renderers();
            }
            AppMessage::DeckTogglePlay => {
                self.audio_deck.borrow_mut().toggle_play();
                self.sync_playback_to_renderers();
            }
            AppMessage::DeckCueDown => {
                self.audio_deck.borrow_mut().cue_press_down();
                self.sync_playback_to_renderers();
            }
            AppMessage::DeckCueUp => {
                self.audio_deck.borrow_mut().cue_press_up();
                self.sync_playback_to_renderers();
            }
            AppMessage::DeckToggleMetronome => {
                self.metronome_on = !self.metronome_on;
                self.audio_deck
                    .borrow_mut()
                    .set_metronome_enabled(self.metronome_on);
            }
            AppMessage::DeckMetronomeVolume(v) => {
                self.state.prefs.metronome_volume = v;
                self.audio_deck.borrow_mut().set_metronome_volume(v);
                self.state.prefs.save();
            }
            AppMessage::DeckZoomIn => {
                self.state.prefs.deck_points_per_sec =
                    (self.state.prefs.deck_points_per_sec * 1.35).min(400.0);
                self.state.prefs.save();
                self.push_deck_data_to_renderers();
            }
            AppMessage::DeckZoomOut => {
                self.state.prefs.deck_points_per_sec =
                    (self.state.prefs.deck_points_per_sec / 1.35).max(25.0);
                self.state.prefs.save();
                self.push_deck_data_to_renderers();
            }
            AppMessage::DeckScrubDetailStart(x) => {
                self.dragging_detail = true;
                self.scrub_start_x = x;
                let cur = self.audio_deck.borrow().playhead_sec();
                self.scrub_start_sec = cur;
                self.audio_deck.borrow_mut().begin_scrub(cur);
            }
            AppMessage::DeckScrubDetailMove(x) => {
                if self.dragging_detail {
                    let dur = self
                        .state
                        .deck
                        .snapshot
                        .as_ref()
                        .map(|s| s.duration_sec)
                        .unwrap_or(180.0);
                    let dx = x - self.scrub_start_x;
                    let target = (self.scrub_start_sec
                        - dx / self.state.prefs.deck_points_per_sec.max(1.0))
                    .clamp(0.0, dur.max(1.0));
                    self.audio_deck.borrow_mut().update_scrub(target);
                }
            }
            AppMessage::DeckScrubOverviewStart(x) => {
                self.dragging_overview = true;
                let dur = self
                    .state
                    .deck
                    .snapshot
                    .as_ref()
                    .map(|s| s.duration_sec)
                    .unwrap_or(180.0);
                let frac = (x / self.overview_width_pt.max(1.0)).clamp(0.0, 1.0);
                let target = frac * dur;
                self.audio_deck.borrow_mut().begin_scrub(target);
                self.audio_deck.borrow_mut().update_scrub(target);
            }
            AppMessage::DeckScrubOverviewMove(x) => {
                if self.dragging_overview {
                    let dur = self
                        .state
                        .deck
                        .snapshot
                        .as_ref()
                        .map(|s| s.duration_sec)
                        .unwrap_or(180.0);
                    let frac = (x / self.overview_width_pt.max(1.0)).clamp(0.0, 1.0);
                    self.audio_deck.borrow_mut().update_scrub(frac * dur);
                }
            }
            AppMessage::DeckScrubEnd => {
                if self.dragging_detail || self.dragging_overview {
                    self.dragging_detail = false;
                    self.dragging_overview = false;
                    self.audio_deck.borrow_mut().end_scrub();
                    self.sync_playback_to_renderers();
                }
            }
            AppMessage::DeckSetCompareMode(m) => {
                self.state.deck.compare_mode = m;
                self.push_deck_data_to_renderers();
            }
            AppMessage::DeckSetEditScope(sc) => {
                self.state.deck.edit_scope = sc;
            }
            AppMessage::DeckSetPhaseItMode(m) => {
                self.state.deck.phaseit_mode = m;
            }
            AppMessage::DeckAnalyzeNow => {
                if let Some(tid) = self.state.deck.loaded_track_id.clone() {
                    self.core.send(CoreCommand::DeckAnalyze {
                        track_id: tid,
                        mode: self.state.deck.phaseit_mode,
                    });
                }
            }
            AppMessage::DeckToggleQuantize => {
                self.state.prefs.deck_quantize = !self.state.prefs.deck_quantize;
                self.state.prefs.save();
            }
            AppMessage::DeckPressHotCue(slot) => {
                let kind = slot_index_to_kind(slot);
                if let Some(existing) = self.state.deck.working_cues.iter().find(|c| c.kind == kind)
                {
                    let sec = existing.in_msec as f64 / 1000.0;
                    self.audio_deck.borrow_mut().jump_and_play(sec);
                    self.sync_playback_to_renderers();
                } else if self.state.deck_can_write() {
                    let ms = self.quantized_playhead_ms();
                    self.state.deck.push_undo();
                    self.state.deck.working_cues.push(EditableCue {
                        kind,
                        in_msec: ms,
                        out_msec: None,
                        color: None,
                        comment: None,
                    });
                    self.state
                        .deck
                        .working_cues
                        .sort_by_key(|c| (c.in_msec, c.kind));
                    self.state.deck.cues_dirty = true;
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckDeleteHotCue(slot) => {
                if !self.state.deck_can_write() {
                    return;
                }
                let kind = slot_index_to_kind(slot);
                if self.state.deck.working_cues.iter().any(|c| c.kind == kind) {
                    self.state.deck.push_undo();
                    self.state.deck.working_cues.retain(|c| c.kind != kind);
                    self.state.deck.cues_dirty = true;
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckAddMemoryCue => {
                if !self.state.deck_can_write() {
                    return;
                }
                let ms = self.quantized_playhead_ms();
                if !self
                    .state
                    .deck
                    .working_cues
                    .iter()
                    .any(|c| c.kind == 0 && (c.in_msec - ms).abs() < 40)
                {
                    self.state.deck.push_undo();
                    self.state.deck.working_cues.push(EditableCue {
                        kind: 0,
                        in_msec: ms,
                        out_msec: None,
                        color: None,
                        comment: None,
                    });
                    self.state
                        .deck
                        .working_cues
                        .sort_by_key(|c| (c.in_msec, c.kind));
                    self.state.deck.cues_dirty = true;
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckDeleteCueNearPlayhead => {
                if !self.state.deck_can_write() {
                    return;
                }
                let ph_ms = (self.audio_deck.borrow().playhead_sec() * 1000.0).round() as i64;
                if let Some((idx, _)) = self
                    .state
                    .deck
                    .working_cues
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| (c.in_msec - ph_ms).abs() <= 500)
                    .min_by_key(|(_, c)| (c.in_msec - ph_ms).abs())
                {
                    self.state.deck.push_undo();
                    self.state.deck.working_cues.remove(idx);
                    self.state.deck.cues_dirty = true;
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckDeleteCueAt(kind, ms) => {
                if !self.state.deck_can_write() {
                    return;
                }
                if let Some(idx) = self
                    .state
                    .deck
                    .working_cues
                    .iter()
                    .position(|c| c.kind == kind && c.in_msec == ms)
                {
                    self.state.deck.push_undo();
                    self.state.deck.working_cues.remove(idx);
                    self.state.deck.cues_dirty = true;
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckJumpToCue {
                track_id,
                sec,
                play,
            } => {
                if self.state.deck.loaded_track_id.as_deref() != Some(track_id.as_str()) {
                    self.state.deck_shown = true;
                    self.core.send(CoreCommand::DeckLoad(track_id));
                }
                if play {
                    self.audio_deck.borrow_mut().jump_and_play(sec);
                } else {
                    self.audio_deck.borrow_mut().seek(sec);
                }
                self.sync_playback_to_renderers();
            }
            AppMessage::DeckPrevCue => {
                let ph_ms = (self.audio_deck.borrow().playhead_sec() * 1000.0).round() as i64;
                if let Some(c) = self
                    .state
                    .deck
                    .working_cues
                    .iter()
                    .filter(|c| c.in_msec < ph_ms - 150)
                    .max_by_key(|c| c.in_msec)
                {
                    self.audio_deck.borrow_mut().seek(c.in_msec as f64 / 1000.0);
                }
            }
            AppMessage::DeckNextCue => {
                let ph_ms = (self.audio_deck.borrow().playhead_sec() * 1000.0).round() as i64;
                if let Some(c) = self
                    .state
                    .deck
                    .working_cues
                    .iter()
                    .filter(|c| c.in_msec > ph_ms + 150)
                    .min_by_key(|c| c.in_msec)
                {
                    self.audio_deck.borrow_mut().seek(c.in_msec as f64 / 1000.0);
                    self.sync_playback_to_renderers();
                }
            }
            AppMessage::DeckJumpBeats(delta) => {
                let (cur_sec, dur_sec, is_playing) = {
                    let deck = self.audio_deck.borrow();
                    (deck.playhead_sec(), deck.duration_sec(), deck.is_playing())
                };
                let beats = self.state.deck.active_beats();
                let fallback_bpm = self
                    .state
                    .deck_track()
                    .and_then(|t| t.row.bpm)
                    .map(|b| b as f64 / 100.0);
                let snap = !is_playing && self.state.prefs.deck_quantize;
                let target = rekord_ripper::phaseit::grid_edit::compute_beat_jump_sec(
                    beats,
                    cur_sec,
                    dur_sec,
                    fallback_bpm,
                    delta,
                    snap,
                );
                self.audio_deck.borrow_mut().seek(target);
                self.sync_playback_to_renderers();
            }
            AppMessage::DeckSetBar1 => {
                let ph_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                let meter = self.state.deck.dominant_meter();
                let scope = self.current_edit_scope();
                if self.state.deck.apply_grid_op(GridEditOp::SetFirstBeatHere {
                    playhead_ms: ph_ms,
                    meter,
                    scope,
                }) {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckNudgeMs(delta_ms) => {
                let ph_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                let scope = self.current_edit_scope();
                if self.state.deck.apply_grid_op(GridEditOp::ShiftMs {
                    delta_ms,
                    playhead_ms: ph_ms,
                    scope,
                }) {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckShiftBeats(direction) => {
                let ph_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                let scope = self.current_edit_scope();
                if self.state.deck.apply_grid_op(GridEditOp::ShiftBeat {
                    direction,
                    playhead_ms: ph_ms,
                    scope,
                }) {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckNudgeBpm(delta) => {
                let cur = self.state.deck.current_bpm();
                if cur > 0.0 {
                    let next = (cur + delta).clamp(40.0, 260.0);
                    let pivot_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                    let scope = self.current_edit_scope();
                    if self.state.deck.apply_grid_op(GridEditOp::AdjustBpm {
                        target_bpm: next,
                        pivot_ms,
                        scope,
                    }) {
                        self.push_deck_data_to_renderers();
                        self.schedule_autosave();
                    }
                }
            }
            AppMessage::DeckBpmTextChanged(s) => {
                self.state.deck.bpm_input = s;
            }
            AppMessage::DeckApplyBpmInput => {
                if let Ok(bpm) = self.state.deck.bpm_input.trim().parse::<f64>()
                    && (40.0..=260.0).contains(&bpm)
                {
                    let pivot_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                    let scope = self.current_edit_scope();
                    if self.state.deck.apply_grid_op(GridEditOp::AdjustBpm {
                        target_bpm: bpm,
                        pivot_ms,
                        scope,
                    }) {
                        self.push_deck_data_to_renderers();
                        self.schedule_autosave();
                    }
                }
            }
            AppMessage::DeckHalfBpm => {
                let pivot_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                let scope = self.current_edit_scope();
                if self.state.deck.apply_grid_op(GridEditOp::ScaleTempo {
                    factor: 0.5,
                    pivot_ms,
                    scope,
                }) {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckDoubleBpm => {
                let pivot_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                let scope = self.current_edit_scope();
                if self.state.deck.apply_grid_op(GridEditOp::ScaleTempo {
                    factor: 2.0,
                    pivot_ms,
                    scope,
                }) {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckAddAnchor | AppMessage::DeckRemoveAnchor => {
                let ph_ms = self.audio_deck.borrow().playhead_sec() * 1000.0;
                if self
                    .state
                    .deck
                    .apply_grid_op(GridEditOp::ToggleAnchor { playhead_ms: ph_ms })
                {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckUndo => {
                if self.state.deck.undo() {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckRedo => {
                if self.state.deck.redo() {
                    self.push_deck_data_to_renderers();
                    self.schedule_autosave();
                }
            }
            AppMessage::DeckFlushAutosave => {
                self.flush_autosave();
            }

            // Cover Art
            AppMessage::FetchCoversSelected { include_existing } => {
                let ids: Vec<String> = self.state.selection.iter().cloned().collect();
                if !ids.is_empty() {
                    self.core.send(CoreCommand::StartCoverSearch {
                        ids,
                        include_existing,
                    });
                }
            }
            AppMessage::FetchMissingCovers => {
                let ids: Vec<String> = self
                    .state
                    .rows
                    .iter()
                    .filter(|r| r.artwork_path.is_none() && r.row.origin != Origin::Stream)
                    .map(|r| r.row.id.clone())
                    .collect();
                if !ids.is_empty() {
                    self.core.send(CoreCommand::StartCoverSearch {
                        ids,
                        include_existing: false,
                    });
                }
            }
            AppMessage::CopyCoverArtSource(id) => {
                self.state.copied_artwork_track_id = Some(id);
            }
            AppMessage::PasteCoverArt => {
                if let Some(src_id) = self.state.copied_artwork_track_id.clone() {
                    let dst_ids: Vec<String> = self
                        .state
                        .selection
                        .iter()
                        .filter(|id| **id != src_id)
                        .cloned()
                        .collect();
                    if !dst_ids.is_empty() {
                        self.core
                            .send(CoreCommand::CopyCoverArt { src_id, dst_ids });
                    }
                }
            }
            AppMessage::OpenCoverReview => {
                self.state.cover_review_presented = true;
                self.state.activity_shown = false;
            }
            AppMessage::CloseCoverReview => {
                self.state.cover_review_presented = false;
            }
            AppMessage::CoverSelectCandidate { content_id, choice } => {
                self.state.cover_custom_files.remove(&content_id);
                if let Some(c) = choice {
                    self.state.cover_selections.insert(content_id, c);
                } else {
                    self.state.cover_selections.remove(&content_id);
                }
            }
            AppMessage::CoverPickLocalFile(content_id) => {
                if let Ok(Some(path)) = os_win::pick_file(
                    None,
                    "Choose Cover Art Image",
                    &[("Images", "*.jpg;*.jpeg;*.png;*.webp")],
                ) {
                    self.state.cover_selections.remove(&content_id);
                    self.state
                        .cover_custom_files
                        .insert(content_id, path.to_string_lossy().into_owned());
                }
            }
            AppMessage::CoverSelectStrong => {
                if let Some(ref rev) = self.state.cover_review {
                    self.state.cover_selections.clear();
                    self.state.cover_custom_files.clear();
                    for t in &rev.tracks {
                        if t.local_source.is_some() {
                            self.state.cover_selections.insert(t.content_id.clone(), -1);
                        } else if let Some((i, _)) = t
                            .candidates
                            .iter()
                            .enumerate()
                            .find(|(_, c)| c.score >= STRONG_COVER_SCORE)
                        {
                            self.state
                                .cover_selections
                                .insert(t.content_id.clone(), i as i32);
                        }
                    }
                }
            }
            AppMessage::CoverSelectAll => {
                if let Some(ref rev) = self.state.cover_review {
                    self.state.cover_selections.clear();
                    self.state.cover_custom_files.clear();
                    for t in &rev.tracks {
                        if t.local_source.is_some() {
                            self.state.cover_selections.insert(t.content_id.clone(), -1);
                        } else if !t.candidates.is_empty() {
                            self.state.cover_selections.insert(t.content_id.clone(), 0);
                        }
                    }
                }
            }
            AppMessage::CoverClearAll => {
                self.state.cover_selections.clear();
                self.state.cover_custom_files.clear();
            }
            AppMessage::CoverApply => {
                if let Some(ref rev) = self.state.cover_review {
                    let mut arr = Vec::new();
                    for t in &rev.tracks {
                        if let Some(file) = self.state.cover_custom_files.get(&t.content_id) {
                            arr.push(serde_json::json!({
                                "content_id": t.content_id,
                                "kind": "file",
                                "value": file,
                            }));
                        } else if let Some(&idx) = self.state.cover_selections.get(&t.content_id) {
                            if idx == -1 {
                                arr.push(serde_json::json!({
                                    "content_id": t.content_id,
                                    "kind": "local",
                                }));
                            } else if let Some(cand) = t.candidates.get(idx as usize) {
                                arr.push(serde_json::json!({
                                    "content_id": t.content_id,
                                    "kind": "url",
                                    "value": cand.url,
                                }));
                            }
                        }
                    }
                    let json = serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into());
                    self.state.cover_review_presented = false;
                    self.core.send(CoreCommand::ApplyCoverSelections(json));
                }
            }
            AppMessage::CoverCancel => {
                self.state.cover_review_presented = false;
                self.core.send(CoreCommand::CancelCoverReview);
            }

            // Settings
            AppMessage::SetSettingsTab(idx) => {
                self.state.settings_tab = idx;
            }
            AppMessage::SetAutoAdvance(on) => {
                self.state.prefs.auto_advance = on;
                self.state.prefs.save();
                self.core.send(CoreCommand::SetAutoAdvance(on));
            }
            AppMessage::SetAutoCheckUpdates(on) => {
                self.state.prefs.auto_check_updates = on;
                self.state.prefs.save();
            }
            AppMessage::SetSetting { key, value } => {
                self.state.setting_drafts.insert(key.clone(), value.clone());
                self.core.send(CoreCommand::SetSetting { key, value });
            }
            AppMessage::SetCredential { key, value } => {
                self.state
                    .credential_drafts
                    .insert(key.clone(), value.clone());
                self.core.send(CoreCommand::SetCredential { key, value });
            }
            AppMessage::UpdateDiscoverySetting { field, value } => {
                let d = &mut self.state.discovery_settings_draft;
                let opt = (!value.trim().is_empty()).then_some(value.clone());
                match field {
                    "soundcloud" => d.soundcloud = opt,
                    "soundcloud_playlist" => d.soundcloud_playlist = opt,
                    "link_inbox" => d.link_inbox = opt,
                    "downloads" => d.downloads = value,
                    "singles" => d.singles = value,
                    "albums" => d.albums = value,
                    "playlist_prefix" => d.playlist_prefix = opt,
                    _ => {}
                }
                self.state.discovery_settings_dirty = true;
            }
            AppMessage::SaveDiscoverySettings => {
                let d = &self.state.discovery_settings_draft;
                let cmd = serde_json::json!({
                    "action": "save_settings",
                    "profile": d.soundcloud.as_deref().unwrap_or(""),
                    "soundcloud_playlist": d.soundcloud_playlist.as_deref().unwrap_or(""),
                    "link_inbox": d.link_inbox.as_deref().unwrap_or(""),
                    "singles": d.singles,
                    "albums": d.albums,
                    "downloads": d.downloads,
                    "playlist": d.playlist_prefix.as_deref().unwrap_or("").trim(),
                })
                .to_string();
                self.core.send(CoreCommand::DiscoveryCommand(cmd));
            }

            // Discovery
            AppMessage::DiscoveryTabSelected(tab) => {
                self.state.discovery_tab = tab;
                self.state.discovery_selected_key = None;
                self.state.discovery_selected_keys.clear();
            }
            AppMessage::DiscoverySortChanged(sort) => {
                self.state.discovery_sort = sort;
            }
            AppMessage::DiscoveryBatchSortChanged(sort) => {
                self.state.discovery_batch_sort = sort;
            }
            AppMessage::DiscoveryQueryChanged(q) => {
                self.state.discovery_query = q;
            }
            AppMessage::DiscoverySelectRow { key, ctrl, shift } => {
                if shift && let Some(ref anchor) = self.state.discovery_selected_key {
                    let ordered: Vec<String> = ui::discovery::visible_discovery_rows(&self.state)
                        .into_iter()
                        .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
                        .collect();
                    if let (Some(a), Some(b)) = (
                        ordered.iter().position(|k| k == anchor),
                        ordered.iter().position(|k| k == &key),
                    ) {
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        if !ctrl {
                            self.state.discovery_selected_keys.clear();
                        }
                        for k in &ordered[lo..=hi] {
                            self.state.discovery_selected_keys.insert(k.clone());
                        }
                    } else {
                        self.state.discovery_selected_keys.insert(key.clone());
                        self.state.discovery_selected_key = Some(key.clone());
                    }
                } else if ctrl {
                    if !self.state.discovery_selected_keys.remove(&key) {
                        self.state.discovery_selected_keys.insert(key.clone());
                    }
                    self.state.discovery_selected_key = Some(key.clone());
                } else {
                    self.state.discovery_selected_keys.clear();
                    self.state.discovery_selected_keys.insert(key.clone());
                    self.state.discovery_selected_key = Some(key.clone());
                }
                if self.state.discovery_selected_keys.len() == 1
                    && let Some(only_key) = self.state.discovery_selected_keys.iter().next()
                    && let Some(row) =
                        self.state.discovery.rows.iter().find(|r| {
                            r.get("key").and_then(|v| v.as_str()) == Some(only_key.as_str())
                        })
                    && let Some(id) = row.get("id").and_then(|v| v.as_i64())
                {
                    let cmd = serde_json::json!({ "action": "inspect", "id": id }).to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryCommand(json) => {
                self.core.send(CoreCommand::DiscoveryCommand(json));
            }
            AppMessage::DiscoveryBatchCommands { cmds, remove_keys } => {
                if !remove_keys.is_empty() {
                    let removing: std::collections::HashSet<String> =
                        remove_keys.into_iter().collect();
                    let ordered: Vec<String> = ui::discovery::visible_discovery_rows(&self.state)
                        .into_iter()
                        .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
                        .collect();
                    let affected = self
                        .state
                        .discovery_selected_keys
                        .iter()
                        .any(|k| removing.contains(k));
                    if affected {
                        let surviving: std::collections::HashSet<String> = self
                            .state
                            .discovery_selected_keys
                            .iter()
                            .filter(|k| !removing.contains(*k))
                            .cloned()
                            .collect();
                        if !surviving.is_empty() {
                            self.state.discovery_selected_keys = surviving;
                            if self
                                .state
                                .discovery_selected_key
                                .as_ref()
                                .is_none_or(|k| !self.state.discovery_selected_keys.contains(k))
                            {
                                self.state.discovery_selected_key = ordered
                                    .iter()
                                    .find(|k| self.state.discovery_selected_keys.contains(*k))
                                    .cloned();
                            }
                        } else {
                            let first_idx = ordered
                                .iter()
                                .position(|k| {
                                    self.state.discovery_selected_keys.contains(k)
                                        && removing.contains(k)
                                })
                                .unwrap_or(0);
                            let next = ordered[first_idx..]
                                .iter()
                                .find(|k| !removing.contains(*k))
                                .or_else(|| {
                                    ordered[..first_idx]
                                        .iter()
                                        .rev()
                                        .find(|k| !removing.contains(*k))
                                })
                                .cloned();
                            self.state.discovery_selected_keys.clear();
                            if let Some(nk) = next {
                                self.state.discovery_selected_keys.insert(nk.clone());
                                self.state.discovery_selected_key = Some(nk);
                            } else {
                                self.state.discovery_selected_key = None;
                            }
                        }
                    }
                }
                for cmd in cmds {
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryToggleLive => {
                if self.state.discovery.live {
                    self.core.send(CoreCommand::DiscoveryCommand(
                        r#"{"action":"set_live","enabled":false}"#.into(),
                    ));
                } else {
                    self.state.active_dialog = Some(ActiveDialog::LiveModeConfirm);
                }
            }
            AppMessage::DiscoveryOpenAddLinks => {
                self.state.active_dialog = Some(ActiveDialog::AddMusicLinks {
                    text: String::new(),
                });
            }
            AppMessage::DiscoveryOpenSettings => {
                self.state.settings_tab = 5; // Discovery tab
                self.state.settings_open = true;
            }
            AppMessage::DiscoveryOpenCartReview => {
                self.state.active_dialog = Some(ActiveDialog::DiscoveryCartReview);
            }
            AppMessage::DiscoveryOpenEditTitle { id, title } => {
                self.state.active_dialog = Some(ActiveDialog::EditDiscoveryTitle { id, title });
            }
            AppMessage::DiscoveryOpenSoulseekSearch { id, title } => {
                self.state.active_dialog = Some(ActiveDialog::SearchSoulseek {
                    id,
                    query: title.clone(),
                    title,
                });
            }
            AppMessage::DiscoveryOpenMatchLocal {
                id,
                title,
                current_path,
            } => {
                let cmd = serde_json::json!({
                    "action": "search_local",
                    "id": id,
                    "query": "",
                })
                .to_string();
                self.core.send(CoreCommand::DiscoveryCommand(cmd));
                self.state.active_dialog = Some(ActiveDialog::MatchLocalTrack {
                    id,
                    title,
                    current_path,
                    query: String::new(),
                    selected_path: None,
                });
            }
            AppMessage::DiscoveryPickLocalFile { id } => {
                let filters = [
                    (
                        "Audio files",
                        "*.wav;*.flac;*.mp3;*.aiff;*.aif;*.m4a;*.aac;*.ogg;*.opus",
                    ),
                    ("All files", "*.*"),
                ];
                if let Ok(Some(path)) = os_win::pick_file(None, "Choose Audio File", &filters) {
                    let cmd = serde_json::json!({
                        "action": "match",
                        "id": id,
                        "path": path.to_string_lossy(),
                    })
                    .to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryOpenBandcampAmount { id, title } => {
                self.state.active_dialog = Some(ActiveDialog::SetBandcampAmount {
                    id,
                    title,
                    amount: String::new(),
                });
            }
            AppMessage::DiscoveryReviewBatch(ids) => {
                if !ids.is_empty() {
                    let token = next_batch_token();
                    self.state.discovery_batch_token = token.clone();
                    self.state.discovery_batch_last_plan = None;
                    self.state.discovery_batch_expanded_id =
                        if ids.len() == 1 { Some(ids[0]) } else { None };
                    self.state.discovery_batch_ids = Some(ids.clone());
                    let cmd = serde_json::json!({
                        "action": "batch",
                        "ids": ids,
                        "token": token,
                    })
                    .to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                    if let Some(id) = self.state.discovery_batch_expanded_id {
                        let icmd = serde_json::json!({ "action": "inspect", "id": id }).to_string();
                        self.core.send(CoreCommand::DiscoveryCommand(icmd));
                    }
                }
            }
            AppMessage::DiscoveryBatchEdit(edit) => {
                if let Some(ids) = self.state.discovery_batch_ids.clone() {
                    let token = next_batch_token();
                    self.state.discovery_batch_token = token.clone();
                    let cmd = serde_json::json!({
                        "action": "batch",
                        "ids": ids,
                        "token": token,
                        "edit": edit,
                    })
                    .to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryBatchRefresh => {
                if let Some(ids) = self.state.discovery_batch_ids.clone() {
                    let token = next_batch_token();
                    self.state.discovery_batch_token = token.clone();
                    let cmd = serde_json::json!({
                        "action": "batch",
                        "ids": ids,
                        "token": token,
                    })
                    .to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryBatchToggleOffers(id) => {
                if self.state.discovery_batch_expanded_id == Some(id) {
                    self.state.discovery_batch_expanded_id = None;
                } else {
                    self.state.discovery_batch_expanded_id = Some(id);
                    let cmd = serde_json::json!({ "action": "inspect", "id": id }).to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DiscoveryBatchApprove => {
                let token = self.state.discovery_batch_token.clone();
                if !token.is_empty() {
                    let cmd =
                        serde_json::json!({ "action": "approve", "token": token }).to_string();
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
                self.state.discovery_batch_ids = None;
                self.state.discovery_batch_last_plan = None;
                self.state.discovery_batch_expanded_id = None;
            }
            AppMessage::DiscoveryBatchClose => {
                self.state.discovery_batch_ids = None;
                self.state.discovery_batch_last_plan = None;
                self.state.discovery_batch_expanded_id = None;
            }
            AppMessage::DiscoverySelectOfferDirect { id, option } => {
                let token = next_batch_token();
                self.state.discovery_batch_token = token.clone();
                self.state.discovery_batch_ids = Some(vec![id]);
                self.state.discovery_batch_expanded_id = Some(id);
                let cmd = serde_json::json!({
                    "action": "batch",
                    "ids": [id],
                    "token": token,
                    "edit": {
                        "kind": "offer",
                        "target": id,
                        "option": option,
                    },
                })
                .to_string();
                self.core.send(CoreCommand::DiscoveryCommand(cmd));
            }

            // Dialog mutations & submissions
            AppMessage::DialogTextChanged(txt) => {
                let mut local_search_cmd: Option<String> = None;
                if let Some(ref mut d) = self.state.active_dialog {
                    match d {
                        ActiveDialog::NewPlaylist { name, .. } => *name = txt,
                        ActiveDialog::RenamePlaylist { name, .. } => *name = txt,
                        ActiveDialog::DefaultFilter { value, .. } => *value = txt,
                        ActiveDialog::AddMusicLinks { text } => *text = txt,
                        ActiveDialog::EditDiscoveryTitle { title, .. } => *title = txt,
                        ActiveDialog::SearchSoulseek { query, .. } => *query = txt,
                        ActiveDialog::SetBandcampAmount { amount, .. } => *amount = txt,
                        ActiveDialog::MatchLocalTrack { id, query, .. } => {
                            *query = txt.clone();
                            local_search_cmd = Some(
                                serde_json::json!({
                                    "action": "search_local",
                                    "id": *id,
                                    "query": txt,
                                })
                                .to_string(),
                            );
                        }
                        _ => {}
                    }
                }
                if let Some(cmd) = local_search_cmd {
                    self.core.send(CoreCommand::DiscoveryCommand(cmd));
                }
            }
            AppMessage::DialogBoolChanged(val) => {
                if let Some(ActiveDialog::DeleteTracks { with_audio, .. }) =
                    self.state.active_dialog.as_mut()
                {
                    *with_audio = val;
                }
            }
            AppMessage::DialogSelectOption(opt) => {
                if let Some(ActiveDialog::MatchLocalTrack { selected_path, .. }) =
                    self.state.active_dialog.as_mut()
                {
                    *selected_path = Some(opt);
                }
            }
            AppMessage::DialogPickLocalFile => {
                let filters = [
                    (
                        "Audio files",
                        "*.wav;*.flac;*.mp3;*.aiff;*.aif;*.m4a;*.aac;*.ogg;*.opus",
                    ),
                    ("All files", "*.*"),
                ];
                if let Ok(Some(path)) = os_win::pick_file(None, "Choose Audio File", &filters)
                    && let Some(ActiveDialog::MatchLocalTrack {
                        query,
                        selected_path,
                        ..
                    }) = self.state.active_dialog.as_mut()
                {
                    let p = path.to_string_lossy().into_owned();
                    *query = p.clone();
                    *selected_path = Some(p);
                }
            }
            AppMessage::DialogPrimary => {
                let Some(dialog) = self.state.active_dialog.take() else {
                    return;
                };
                match dialog {
                    ActiveDialog::NewPlaylist {
                        parent_id, name, ..
                    } => {
                        let clean = name.trim();
                        if !clean.is_empty() {
                            self.core.send(CoreCommand::CreatePlaylist {
                                name: clean.to_owned(),
                                parent: parent_id,
                            });
                        }
                    }
                    ActiveDialog::RenamePlaylist { id, name, .. } => {
                        let clean = name.trim();
                        if !clean.is_empty() {
                            self.core.send(CoreCommand::RenamePlaylist {
                                id,
                                name: clean.to_owned(),
                            });
                        }
                    }
                    ActiveDialog::DeletePlaylist { id, .. } => {
                        self.core.send(CoreCommand::DeletePlaylist(id));
                    }
                    ActiveDialog::DefaultFilter {
                        collection, value, ..
                    } => {
                        let key = format!("{collection:?}");
                        let clean = value.trim().to_owned();
                        if clean.is_empty() {
                            self.state.prefs.collection_default_filters.remove(&key);
                        } else {
                            self.state
                                .prefs
                                .collection_default_filters
                                .insert(key, clean);
                        }
                        self.state.prefs.save();
                        self.sync_poll_request();
                    }
                    ActiveDialog::DeleteTracks {
                        ids, with_audio, ..
                    } => {
                        let pairs: Vec<(String, String)> = ids
                            .into_iter()
                            .filter_map(|id| {
                                let t = self.state.track_by_id(&id)?;
                                Some((t.row.id.clone(), t.row.uuid.clone()))
                            })
                            .collect();
                        if !pairs.is_empty() {
                            self.core.send(CoreCommand::DeleteTracks {
                                tracks: pairs,
                                with_audio,
                            });
                            self.state.selection.clear();
                        }
                    }
                    ActiveDialog::BypassRekordbox => {
                        self.core.send(CoreCommand::SetBypassRekordboxCheck(true));
                    }
                    ActiveDialog::QuitWarning { .. } => {
                        self.flush_autosave();
                        self.core.send(CoreCommand::Shutdown);
                        let _ = context.close_window();
                    }
                    ActiveDialog::AddMusicLinks { text } => {
                        let clean = text.trim();
                        if !clean.is_empty() {
                            let cmd = serde_json::json!({
                                "action": "add",
                                "links": clean,
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                    }
                    ActiveDialog::LiveModeConfirm => {
                        self.core.send(CoreCommand::DiscoveryCommand(
                            r#"{"action":"set_live","enabled":true}"#.into(),
                        ));
                    }
                    ActiveDialog::EditDiscoveryTitle { id, title } => {
                        let clean = title.trim();
                        if !clean.is_empty() {
                            let cmd = serde_json::json!({
                                "action": "edit",
                                "id": id,
                                "title": clean,
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                    }
                    ActiveDialog::SearchSoulseek { id, query, .. } => {
                        let clean = query.trim();
                        if !clean.is_empty() {
                            let cmd = serde_json::json!({
                                "action": "search_soulseek",
                                "id": id,
                                "query": clean,
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                    }
                    ActiveDialog::SetBandcampAmount { id, amount, .. } => {
                        if let Some(ids) = self.state.discovery_batch_ids.clone() {
                            let token = next_batch_token();
                            self.state.discovery_batch_token = token.clone();
                            let cmd = serde_json::json!({
                                "action": "batch",
                                "ids": ids,
                                "token": token,
                                "edit": {
                                    "kind": "amount",
                                    "target": id,
                                    "amount": amount.trim(),
                                },
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                    }
                    ActiveDialog::MatchLocalTrack {
                        id,
                        query,
                        selected_path,
                        ..
                    } => {
                        let chosen = selected_path.or_else(|| {
                            let q = query.trim().trim_matches('"').trim_matches('\'').trim();
                            (!q.is_empty()).then(|| q.to_owned())
                        });
                        if let Some(path) = chosen {
                            let cmd = serde_json::json!({
                                "action": "match",
                                "id": id,
                                "path": path,
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                        self.core.send(CoreCommand::DiscoveryCommand(
                            r#"{"action":"search_local"}"#.into(),
                        ));
                    }
                    ActiveDialog::DiscoveryCartReview => {
                        let items: Vec<serde_json::Value> = self
                            .state
                            .discovery
                            .jobs
                            .iter()
                            .filter_map(|j| j.get("cart_item").filter(|v| !v.is_null()).cloned())
                            .collect();
                        if !items.is_empty() {
                            let cmd = serde_json::json!({
                                "action": "add_to_cart",
                                "items": items,
                            })
                            .to_string();
                            self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        }
                    }
                    ActiveDialog::About => {
                        self.state.active_dialog = Some(ActiveDialog::Acknowledgments);
                    }
                    ActiveDialog::UpdateAvailable { version, .. } => {
                        self.flush_autosave();
                        if let Some(info) = self.pending_update.take() {
                            self.state.update_busy = true;
                            let msg = format!("Downloading Rekord Ripper v{version}…");
                            self.state.update_status = Some(msg.clone());
                            self.state.status_text = msg;
                            self.state.status_level = StatusLevel::Info;
                            self.updater
                                .start_download_and_apply(info, self.update_tx.clone());
                        }
                    }
                    ActiveDialog::SearchHelp | ActiveDialog::Acknowledgments => {}
                }
            }
            AppMessage::DialogSecondary => {
                let Some(dialog) = self.state.active_dialog.take() else {
                    return;
                };
                match dialog {
                    ActiveDialog::DefaultFilter { value, .. } => {
                        let clean = value.trim().to_owned();
                        for col in Collection::ALL {
                            let key = format!("{col:?}");
                            if clean.is_empty() {
                                self.state.prefs.collection_default_filters.remove(&key);
                            } else {
                                self.state
                                    .prefs
                                    .collection_default_filters
                                    .insert(key, clean.clone());
                            }
                        }
                        self.state.prefs.save();
                        self.sync_poll_request();
                    }
                    ActiveDialog::MatchLocalTrack { id, .. } => {
                        let cmd = serde_json::json!({
                            "action": "match",
                            "id": id,
                            "path": "",
                        })
                        .to_string();
                        self.core.send(CoreCommand::DiscoveryCommand(cmd));
                        self.core.send(CoreCommand::DiscoveryCommand(
                            r#"{"action":"search_local"}"#.into(),
                        ));
                    }
                    ActiveDialog::UpdateAvailable { .. } => {
                        let _ = os_win::open_with_default_app(os_win::Updater::RELEASES_URL);
                    }
                    _ => {}
                }
            }
            AppMessage::DialogClose => {
                if matches!(
                    self.state.active_dialog,
                    Some(ActiveDialog::MatchLocalTrack { .. })
                ) {
                    self.core.send(CoreCommand::DiscoveryCommand(
                        r#"{"action":"search_local"}"#.into(),
                    ));
                }
                self.state.active_dialog = None;
            }
            AppMessage::SetTextInputFocused(focused) => {
                self.state.text_input_focused = focused;
            }
        }
    }

    fn view(&self, _input: &(), context: &mut ViewContext<Self>) -> View {
        context.window_visuals(
            WindowVisuals::default()
                .theme(WindowTheme::Dark)
                .client_size(1380.0, 820.0)
                .constraints(WindowConstraints {
                    min_width: Some(860.0),
                    min_height: Some(520.0),
                    max_width: None,
                    max_height: None,
                }),
        );

        let sender = context.sender();

        if let Some(ref open_err) = self.state.open_error {
            let err_view = Border::new()
                .background(Brush::Solid(BG_APP))
                .padding(Thickness::uniform(32.0))
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(12.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center)
                        .children((
                            TextBlock::new()
                                .text("Couldn't Open Rekordbox Library")
                                .font_size(20.0),
                            TextBlock::new()
                                .text(open_err.as_str())
                                .foreground(Brush::Solid(TONE_BAD))
                                .text_wrapping(TextWrapping::Wrap)
                                .is_text_selection_enabled(true)
                                .max_width(560.0),
                        )),
                );
            return context.window_frame("Rekord Ripper", err_view);
        }

        // Top MenuBar + Action Toolbar
        let menu_bar = ui::menu::build_menu_bar(&self.state, sender.clone());
        let toolbar = self.build_toolbar(sender.clone());

        // Left Sidebar
        let sidebar = ui::sidebar::build_sidebar(&self.state, sender.clone());

        // Center workspace (Rekordbox banner + optional Deck + Table/Discovery + Toast)
        let mut center_rows: Vec<View> = Vec::new();
        if self.state.rekordbox_running {
            let s_by = sender.clone();
            let banner_txt = if self.state.bypass_rekordbox_check {
                "Rekordbox is running — write lock bypassed for this session."
            } else {
                "Rekordbox is running — close Rekordbox before writing changes to master.db."
            };
            let mut b_children: Vec<View> = vec![
                TextBlock::new()
                    .text(banner_txt)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TONE_WARN))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0)
                    .into(),
            ];
            if !self.state.bypass_rekordbox_check {
                b_children.push(
                    Button::new()
                        .content("Allow Writes…")
                        .padding(Thickness::xy(8.0, 2.0))
                        .grid_column(1)
                        .on_click(move || {
                            let _ = s_by.send(AppMessage::PromptBypassRekordbox);
                        })
                        .into(),
                );
            }
            center_rows.push(
                Border::new()
                    .padding(Thickness::xy(10.0, 6.0))
                    .background(Brush::Solid(Color::argb(42, 245, 174, 66)))
                    .border_brush(Brush::Solid(BORDER_SUBTLE))
                    .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
                    .content(
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .children(b_children),
                    )
                    .into(),
            );
        }

        let main_surface: View = if self.state.scope == AppScope::Discovery {
            ui::discovery::build_discovery_view(&self.state, sender.clone())
        } else {
            let mut stack_rows = Vec::new();
            let mut row_defs = Vec::new();
            if self.state.deck_shown {
                let deck_v = ui::deck::build_deck(
                    &self.state,
                    &self.artwork,
                    &self.detail_ref,
                    &self.overview_ref,
                    self.audio_deck.borrow().is_playing(),
                    self.metronome_on,
                    sender.clone(),
                );
                row_defs.push(GridLength::Auto);
                stack_rows.push(Border::new().grid_row(0).content(deck_v).into());
            }
            let tbl_row = row_defs.len() as i32;
            row_defs.push(GridLength::Star(1.0));
            let tbl = ui::table::build_library_table(&self.state, &self.artwork, sender.clone());
            stack_rows.push(Border::new().grid_row(tbl_row).content(tbl).into());

            Grid::new().rows(row_defs).children(stack_rows).into()
        };

        let center_grid = Grid::new()
            .rows([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
            .children((
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .children(center_rows)
                    .grid_row(0),
                Border::new().grid_row(1).content(main_surface),
                Border::new()
                    .grid_row(2)
                    .content(self.build_toast_bar(sender.clone())),
            ));

        // Right pane: Activity drawer takes precedence if open, else Inspector (Library or Discovery)
        let right_pane: Option<View> = if self.state.activity_shown {
            Some(ui::activity::build_activity_panel(
                &self.state,
                sender.clone(),
            ))
        } else if self.state.inspector_shown {
            if self.state.scope == AppScope::Discovery {
                Some(ui::discovery::build_discovery_inspector(
                    &self.state,
                    sender.clone(),
                ))
            } else {
                Some(ui::inspector::build_inspector(
                    &self.state,
                    &self.artwork,
                    sender.clone(),
                ))
            }
        } else {
            None
        };

        let workspace: View = if let Some(right) = right_pane {
            Grid::new()
                .columns([
                    GridLength::Pixel(230.0),
                    GridLength::Star(1.0),
                    GridLength::Pixel(360.0),
                ])
                .children((
                    Border::new().grid_column(0).content(sidebar),
                    Border::new().grid_column(1).content(center_grid),
                    Border::new().grid_column(2).content(right),
                ))
                .into()
        } else {
            Grid::new()
                .columns([GridLength::Pixel(230.0), GridLength::Star(1.0)])
                .children((
                    Border::new().grid_column(0).content(sidebar),
                    Border::new().grid_column(1).content(center_grid),
                ))
                .into()
        };

        // Keyboard shortcuts (Menu + Beat Grid Deck)
        let s_kd = sender.clone();
        let s_ku = sender.clone();
        let deck_active = self.state.deck_shown
            && self
                .state
                .deck
                .snapshot
                .as_ref()
                .and_then(|s| s.audio_path.as_ref())
                .is_some();
        let text_focused = self.state.text_input_focused
            || self.state.settings_open
            || self.state.active_dialog.is_some();

        let root_shell = Border::new()
            .background(Brush::Solid(BG_APP))
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .on_preview_key_down(RoutedCallback::new(move |ev: KeyEventInfo| {
                if ev.status.was_down {
                    return false;
                }
                let ctrl = ev.modifiers.contains(InputModifiers::CONTROL);
                let alt = ev.modifiers.contains(InputModifiers::ALT);
                let shift = ev.modifiers.contains(InputModifiers::SHIFT);

                // Global Ctrl/Alt app shortcuts
                if ctrl && !alt && !shift {
                    match ev.key {
                        VirtualKey::N => {
                            let _ = s_kd.send(AppMessage::PromptNewPlaylist {
                                parent_id: None,
                                parent_name: None,
                            });
                            return true;
                        }
                        VirtualKey::O => {
                            let _ =
                                s_kd.send(AppMessage::PromptImportLocalFiles { playlist_id: None });
                            return true;
                        }
                        VirtualKey::E => {
                            let _ = s_kd.send(AppMessage::ToggleDeck);
                            return true;
                        }
                        VirtualKey::R => {
                            let _ = s_kd.send(AppMessage::Reload);
                            return true;
                        }
                        VirtualKey(0x30) => {
                            let _ = s_kd.send(AppMessage::ToggleActivity);
                            return true;
                        }
                        VirtualKey(0xBC) => {
                            let _ = s_kd.send(AppMessage::OpenSettings);
                            return true;
                        }
                        VirtualKey::A if !text_focused => {
                            let _ = s_kd.send(AppMessage::SelectAllVisible);
                            return true;
                        }
                        VirtualKey::Z if deck_active && !text_focused => {
                            let _ = s_kd.send(AppMessage::DeckUndo);
                            return true;
                        }
                        _ => {}
                    }
                }
                if ctrl && shift && !alt {
                    match ev.key {
                        VirtualKey::F => {
                            let _ = s_kd.send(AppMessage::ShopSelected);
                            return true;
                        }
                        VirtualKey::A => {
                            let _ = s_kd.send(AppMessage::AnalyzeSelected(None));
                            return true;
                        }
                        VirtualKey::Z if deck_active && !text_focused => {
                            let _ = s_kd.send(AppMessage::DeckRedo);
                            return true;
                        }
                        _ => {}
                    }
                }
                if ctrl && alt {
                    match ev.key {
                        VirtualKey::I if !shift => {
                            let _ = s_kd.send(AppMessage::ToggleInspector);
                            return true;
                        }
                        VirtualKey::UP => {
                            let _ = s_kd.send(AppMessage::MoveSelectedTracks(if shift {
                                MoveDir::Top
                            } else {
                                MoveDir::Up
                            }));
                            return true;
                        }
                        VirtualKey::DOWN => {
                            let _ = s_kd.send(AppMessage::MoveSelectedTracks(if shift {
                                MoveDir::Bottom
                            } else {
                                MoveDir::Down
                            }));
                            return true;
                        }
                        _ => {}
                    }
                }
                if ev.key == VirtualKey(0x70) && !ctrl && !alt && !shift {
                    let _ = s_kd.send(AppMessage::ShowSearchHelp);
                    return true;
                }

                // Deck shortcuts (only when no text input has focus and audio is loaded)
                if deck_active && !text_focused && !ctrl && !alt {
                    if !shift {
                        match ev.key {
                            VirtualKey::SPACE => {
                                let _ = s_kd.send(AppMessage::DeckTogglePlay);
                                return true;
                            }
                            VirtualKey::C => {
                                let _ = s_kd.send(AppMessage::DeckCueDown);
                                return true;
                            }
                            VirtualKey::M => {
                                let _ = s_kd.send(AppMessage::DeckAddMemoryCue);
                                return true;
                            }
                            VirtualKey::Q => {
                                let _ = s_kd.send(AppMessage::DeckToggleQuantize);
                                return true;
                            }
                            VirtualKey::LEFT => {
                                let _ = s_kd.send(AppMessage::DeckJumpBeats(-1));
                                return true;
                            }
                            VirtualKey::RIGHT => {
                                let _ = s_kd.send(AppMessage::DeckJumpBeats(1));
                                return true;
                            }
                            VirtualKey(code) if (0x31..=0x38).contains(&code) => {
                                let _ =
                                    s_kd.send(AppMessage::DeckPressHotCue((code - 0x30) as usize));
                                return true;
                            }
                            _ => {}
                        }
                    } else {
                        match ev.key {
                            VirtualKey::LEFT => {
                                let _ = s_kd.send(AppMessage::DeckJumpBeats(-8));
                                return true;
                            }
                            VirtualKey::RIGHT => {
                                let _ = s_kd.send(AppMessage::DeckJumpBeats(8));
                                return true;
                            }
                            _ => {}
                        }
                    }
                }
                false
            }))
            .on_key_up(RoutedCallback::new(move |ev: KeyEventInfo| {
                if deck_active && ev.key == VirtualKey::C {
                    let _ = s_ku.send(AppMessage::DeckCueUp);
                    return true;
                }
                false
            }))
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Auto, GridLength::Star(1.0)])
                    .children((
                        Border::new()
                            .background(Brush::Solid(BG_SURFACE))
                            .grid_row(0)
                            .content(menu_bar),
                        Border::new().grid_row(1).content(toolbar),
                        Border::new().grid_row(2).content(workspace),
                    )),
            );

        // Attach whichever modal ContentDialog is active (priority: Prompt > CoverReview > ReviewSheet > Settings)
        let active_modal: Option<ContentDialog> =
            if let Some(cd) = ui::dialogs::build_active_dialog(&self.state, sender.clone()) {
                Some(cd)
            } else if self.state.cover_review_presented
                && let Some(ref rev) = self.state.cover_review
            {
                Some(ui::cover_review::build_cover_review_dialog(
                    &self.state,
                    &self.artwork,
                    rev,
                    sender.clone(),
                ))
            } else if let Some(kind) = self.state.presented_confirm
                && let Some(c) = self.state.confirmations.iter().find(|c| c.kind == kind)
            {
                Some(ui::review_sheet::build_review_dialog(
                    &self.state,
                    c,
                    sender.clone(),
                ))
            } else if self.state.settings_open {
                Some(ui::settings::build_settings_dialog(
                    &self.state,
                    sender.clone(),
                ))
            } else {
                None
            };

        let final_content: View = if let Some(modal) = active_modal {
            root_shell.content_dialog(modal)
        } else {
            root_shell.into()
        };

        let title = format!("Rekord Ripper — {}", self.state.scope_title());
        context.window_frame(title, final_content)
    }
}

impl RekordRipperApp {
    fn build_toolbar(&self, sender: LocalSender<AppMessage>) -> View {
        let mut left_items: Vec<View> = vec![
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .children((
                    TextBlock::new()
                        .text(self.state.scope_title())
                        .font_size(14.0),
                    TextBlock::new()
                        .text(self.state.scope_subtitle())
                        .font_size(11.0)
                        .foreground(Brush::Solid(TEXT_MUTED)),
                ))
                .into(),
        ];

        if let AppScope::Collection(col) = self.state.scope {
            let s_df = sender.clone();
            let has_df = !self.state.active_default_filter().is_empty();
            left_items.push(
                Button::new()
                    .content(if has_df {
                        "Filter ●"
                    } else {
                        "Default Filter"
                    })
                    .on_click(move || {
                        let _ = s_df.send(AppMessage::PromptDefaultFilter(col));
                    })
                    .tooltip("Set Default Filter for this collection")
                    .into(),
            );
        }

        if self.state.scope != AppScope::Discovery {
            let s_deck = sender.clone();
            let s_del = sender.clone();
            let can_del = !self.state.selection.is_empty();
            left_items.push(
                ToggleButton::new()
                    .content("Beat Grid Deck")
                    .is_checked(Some(self.state.deck_shown))
                    .on_is_checked_changed(move |_| {
                        let _ = s_deck.send(AppMessage::ToggleDeck);
                    })
                    .tooltip("Show/Hide Beat Grid Deck (Ctrl+E)"),
            );
            left_items.push(
                Button::new()
                    .content("Delete")
                    .is_enabled(can_del)
                    .on_click(move || {
                        let _ = s_del.send(AppMessage::PromptDeleteSelectedTracks);
                    })
                    .tooltip("Delete Selected Tracks from Library"),
            );
        }

        // Search AutoSuggestBox with SearchHint completions
        let cur_query = if self.state.scope == AppScope::Discovery {
            &self.state.discovery_query
        } else {
            &self.state.query
        };
        let hints: Vec<String> = if self.state.scope == AppScope::Discovery {
            Vec::new()
        } else {
            SearchHint::completing(cur_query)
                .into_iter()
                .map(|h| h.query)
                .collect()
        };
        let s_q1 = sender.clone();
        let s_q2 = sender.clone();
        let s_qf_in = sender.clone();
        let s_qf_out = sender.clone();
        let search_box = Border::new()
            .on_got_focus(move |_: FocusEventInfo| {
                let _ = s_qf_in.send(AppMessage::SetTextInputFocused(true));
            })
            .on_lost_focus(move |_: FocusEventInfo| {
                let _ = s_qf_out.send(AppMessage::SetTextInputFocused(false));
            })
            .content(
                AutoSuggestBox::new()
                    .width(260.0)
                    .placeholder_text("Search (e.g. is:lossless bpm:120-130)")
                    .text(cur_query.as_str())
                    .items_source(hints)
                    .on_text_changed(move |t: std::rc::Rc<str>| {
                        let _ = s_q1.send(AppMessage::QueryChanged(t.to_string()));
                    })
                    .on_suggestion_chosen(move |t: std::rc::Rc<str>| {
                        let _ = s_q2.send(AppMessage::QueryChanged(t.to_string()));
                    }),
            );

        // Right toolbar controls: Activity button (busy + attention badge), Settings, Inspector toggle
        let s_act = sender.clone();
        let s_set = sender.clone();
        let s_ins = sender;
        let act_label = if self.state.has_attention() {
            "Activity ●"
        } else if self.state.is_busy() {
            "Activity ⟳"
        } else {
            "Activity"
        };

        let right_items = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(6.0)
            .children((
                search_box,
                ToggleButton::new()
                    .content(act_label)
                    .is_checked(Some(self.state.activity_shown))
                    .on_is_checked_changed(move |_| {
                        let _ = s_act.send(AppMessage::ToggleActivity);
                    })
                    .tooltip("Activity (Ctrl+0)"),
                Button::new()
                    .content("Settings")
                    .on_click(move || {
                        let _ = s_set.send(AppMessage::OpenSettings);
                    })
                    .tooltip("Settings (Ctrl+,)"),
                ToggleButton::new()
                    .content("Inspector")
                    .is_checked(Some(self.state.inspector_shown))
                    .on_is_checked_changed(move |_| {
                        let _ = s_ins.send(AppMessage::ToggleInspector);
                    })
                    .tooltip("Toggle Inspector (Ctrl+Alt+I)"),
            ));

        Border::new()
            .padding(Thickness::xy(10.0, 6.0))
            .background(Brush::Solid(BG_SURFACE))
            .border_brush(Brush::Solid(BORDER_SUBTLE))
            .border_thickness(Thickness::new(0.0, 1.0, 0.0, 1.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(10.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0)
                            .children(left_items),
                        Border::new()
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1)
                            .content(right_items),
                    )),
            )
            .into()
    }

    fn build_toast_bar(&self, sender: LocalSender<AppMessage>) -> View {
        let Some(ref notice) = self.state.toast_notice else {
            return Border::new()
                .padding(Thickness::xy(10.0, 4.0))
                .background(Brush::Solid(BG_SURFACE))
                .border_brush(Brush::Solid(BORDER_SUBTLE))
                .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
                .content(
                    TextBlock::new()
                        .text(&self.state.status_text)
                        .font_size(11.5)
                        .foreground(Brush::Solid(TEXT_MUTED)),
                )
                .into();
        };

        let col = match notice.level {
            StatusLevel::Ok => TONE_GOOD,
            StatusLevel::Warn => TONE_WARN,
            StatusLevel::Err => TONE_BAD,
            StatusLevel::Info => TEXT_MUTED,
        };
        let mut right: Vec<View> = Vec::new();
        if let Some(step) = ui::activity::notice_step_label(notice.action.as_ref()) {
            let nid = notice.id;
            let s_act = sender.clone();
            right.push(
                Button::new()
                    .content(step)
                    .padding(Thickness::xy(8.0, 2.0))
                    .on_click(move || {
                        let _ = s_act.send(AppMessage::PerformNotice(nid));
                    })
                    .into(),
            );
        }
        let s_dis = sender;
        right.push(
            Button::new()
                .content("✕")
                .padding(Thickness::xy(6.0, 2.0))
                .on_click(move || {
                    let _ = s_dis.send(AppMessage::DismissToast);
                })
                .into(),
        );

        Border::new()
            .padding(Thickness::xy(10.0, 5.0))
            .background(Brush::Solid(BG_ELEVATED))
            .border_brush(Brush::Solid(BORDER_SUBTLE))
            .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text(&notice.text)
                            .font_size(12.0)
                            .foreground(Brush::Solid(col))
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .grid_column(1)
                            .children(right),
                    )),
            )
            .into()
    }
}

#[cfg(test)]
pub(crate) fn generate_demo_waveform() -> (
    Vec<u8>,
    f64,
    f64,
    Vec<rekord_ripper::phaseit::decoder::DecodedBeat>,
    Vec<f64>,
    Vec<rekord_ripper::analysis::CueMark>,
) {
    let duration_sec = 180.0;
    let fps = 150.0;
    let total_cols = (duration_sec * fps) as usize;
    let bpm = 128.0;
    let beat_period = 60.0 / bpm;

    let mut rgb = Vec::with_capacity(total_cols * 3);
    for c in 0..total_cols {
        let t = c as f64 / fps;
        let beat_phase = (t / beat_period).fract();
        let bar_phase = (t / (beat_period * 4.0)).fract();
        let kick = ((-beat_phase * 14.0).exp() * 235.0) as u8;
        let mid = ((0.35 + 0.45 * (t * 2.1).sin().abs())
            * if (bar_phase - 0.5).abs() < 0.08 {
                1.0
            } else {
                0.6
            }
            * 220.0) as u8;
        let hi = if (beat_phase - 0.5).abs() < 0.09 {
            210
        } else {
            ((t * 17.0).sin().abs() * 75.0) as u8
        };
        rgb.push(kick);
        rgb.push(mid);
        rgb.push(hi);
    }

    let mut beats = Vec::new();
    let mut i = 0usize;
    while (i as f64) * beat_period < duration_sec {
        let time_sec = (i as f64) * beat_period;
        beats.push(rekord_ripper::phaseit::decoder::DecodedBeat {
            time_sec,
            time_ms: (time_sec * 1000.0).round() as u32,
            beat_number: ((i % 4) + 1) as u16,
            tempo_x100: (bpm * 100.0).round() as u16,
        });
        i += 1;
    }

    let anchors = vec![0.0, 64.0 * beat_period, 128.0 * beat_period];
    let cues = vec![
        rekord_ripper::analysis::CueMark {
            kind: 1,
            ms: 0,
            end_ms: None,
        },
        rekord_ripper::analysis::CueMark {
            kind: 2,
            ms: (16.0 * beat_period * 1000.0) as i64,
            end_ms: None,
        },
        rekord_ripper::analysis::CueMark {
            kind: 3,
            ms: (32.0 * beat_period * 1000.0) as i64,
            end_ms: Some((40.0 * beat_period * 1000.0) as i64),
        },
        rekord_ripper::analysis::CueMark {
            kind: 0,
            ms: (64.0 * beat_period * 1000.0) as i64,
            end_ms: None,
        },
    ];
    (rgb, fps, duration_sec, beats, anchors, cues)
}

fn next_batch_token() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("win-batch-{n}")
}

fn main() -> windows_core::Result<()> {
    os_win::Updater::init_velopack_hooks();
    App::run_component::<RekordRipperApp>(())
}
