//! Unified UI state model for Rekord Ripper on Windows (Rust equivalent of
//! `SessionModel.swift`, `Models.swift`, and `DiscoveryModel`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use rekord_ripper::analysis::{CueMark, EditableCue};
use rekord_ripper::format::{Origin, file_type_name};
use rekord_ripper::pending::Entry;
use rekord_ripper::phaseit::decoder::{DecodeMode, DecodedBeat};
use rekord_ripper::phaseit::grid_edit::{GridEditOp, apply_edit};
use rekord_ripper::phaseit::model::ModelStatus;
use rekord_ripper::playlists::PlaylistNode;
use rekord_ripper::session::collections::{Collection, Scope};
use rekord_ripper::session::covers::{CoverReviewPayload, CoverStatus};
use rekord_ripper::session::{ConfirmKind, Notice, StatusLevel};
use rekord_ripper::settings::{Credential, CredentialState, Field};
use serde::Deserialize;

use crate::core_worker::{
    AnalyzeProgress, ConfirmSnapshot, DeckSnapshot, DownloadSnapshot, OfferSnapshot, PollRequest,
    ResolvedTrackRow, ShopProgress, TrackInspection, UiSnapshot,
};
use crate::prefs::{SavedSort, UiPrefs};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppScope {
    Collection(Collection),
    Playlist(String),
    Discovery,
}

impl AppScope {
    pub fn pref_key(&self) -> String {
        match self {
            Self::Collection(c) => format!("col:{c:?}"),
            Self::Playlist(id) => format!("pl:{id}"),
            Self::Discovery => "discovery".into(),
        }
    }

    pub fn to_core_scope(&self) -> Scope {
        match self {
            Self::Collection(c) => Scope::Collection(*c),
            Self::Playlist(id) => Scope::Playlist(id.clone()),
            Self::Discovery => Scope::Collection(Collection::Library),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHint {
    pub term: String,
    pub query: String,
}

impl SearchHint {
    const TERMS: &'static [&'static str] = &[
        "is:lossless",
        "is:lossy",
        "is:stream",
        "is:cloud",
        "is:local",
        "is:missing",
        "is:locked",
        "has:cues",
        "type:flac",
        "type:mp3",
        "bpm:120-130",
        "len:>6m",
        "p:",
    ];

    pub fn completing(query: &str) -> Vec<Self> {
        let word = query.rsplit(' ').next().unwrap_or("");
        let (sign, bare) = if let Some(rest) = word.strip_prefix('-') {
            ("-", rest)
        } else {
            ("", word)
        };
        if bare.is_empty() {
            return Vec::new();
        }
        let head = &query[..query.len() - word.len()];
        let lower = bare.to_lowercase();
        Self::TERMS
            .iter()
            .filter(|t| t.starts_with(&lower) && **t != lower)
            .map(|t| {
                let suffix = if t.ends_with(':') { "" } else { " " };
                Self {
                    term: format!("{sign}{t}"),
                    query: format!("{head}{sign}{t}{suffix}"),
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDir {
    Up,
    Down,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckCompareMode {
    Original,
    Edited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckEditScope {
    WholeTrack,
    FromHere,
}

#[derive(Debug, Clone)]
pub struct DeckUndoEntry {
    pub beats: Vec<DecodedBeat>,
    pub anchors: Vec<f64>,
    pub cues: Vec<EditableCue>,
}

#[derive(Default)]
pub struct DeckState {
    pub snapshot: Option<DeckSnapshot>,
    pub loaded_track_id: Option<String>,
    pub baseline_beats: Vec<DecodedBeat>,
    pub baseline_anchors: Vec<f64>,
    pub working_beats: Vec<DecodedBeat>,
    pub working_anchors: Vec<f64>,
    pub working_cues: Vec<EditableCue>,
    pub compare_mode: DeckCompareMode,
    pub edit_scope: DeckEditScope,
    pub phaseit_mode: DecodeMode,
    pub bpm_input: String,
    pub grid_dirty: bool,
    pub cues_dirty: bool,
    pub undo_stacks: HashMap<String, Vec<DeckUndoEntry>>,
    pub redo_stacks: HashMap<String, Vec<DeckUndoEntry>>,
    pub save_status: String,
}

impl Default for DeckCompareMode {
    fn default() -> Self {
        Self::Edited
    }
}

impl Default for DeckEditScope {
    fn default() -> Self {
        Self::WholeTrack
    }
}

impl DeckState {
    pub fn ingest_snapshot(&mut self, snap: DeckSnapshot) {
        let track_changed = self.loaded_track_id != snap.track_id;
        let has_staged = snap.staged_grid.is_some();

        if track_changed {
            self.loaded_track_id = snap.track_id.clone();
            self.baseline_beats = snap.existing_beats.clone();
            self.baseline_anchors = derive_anchors(&snap.existing_beats);
            self.working_beats = snap.existing_beats.clone();
            self.working_anchors = self.baseline_anchors.clone();
            self.working_cues = snap.existing_cues.clone();
            self.compare_mode = DeckCompareMode::Edited;
            self.grid_dirty = false;
            self.cues_dirty = false;
            self.save_status.clear();
            self.sync_bpm_input();
        } else if let Some(ref staged) = snap.staged_grid {
            let prev_staged = self
                .snapshot
                .as_ref()
                .and_then(|s| s.staged_grid.as_ref())
                .map(|g| g.beats.len());
            if prev_staged != Some(staged.beats.len()) || !self.grid_dirty {
                self.push_undo();
                self.working_beats = staged.beats.clone();
                self.working_anchors = staged.anchors_sec.clone();
                self.compare_mode = DeckCompareMode::Edited;
                self.grid_dirty = true;
                self.sync_bpm_input();
            }
        } else if !self.grid_dirty
            && !snap.existing_beats.is_empty()
            && self.working_beats.is_empty()
        {
            self.baseline_beats = snap.existing_beats.clone();
            self.baseline_anchors = derive_anchors(&snap.existing_beats);
            self.working_beats = snap.existing_beats.clone();
            self.working_anchors = self.baseline_anchors.clone();
            self.sync_bpm_input();
        }

        if !track_changed
            && !self.cues_dirty
            && !snap.existing_cues.is_empty()
            && self.working_cues.is_empty()
        {
            self.working_cues = snap.existing_cues.clone();
        }

        if !has_staged
            && !self.grid_dirty
            && !self.cues_dirty
            && !snap.loading
            && !snap.phaseit_busy
        {
            self.save_status.clear();
        }
        self.snapshot = Some(snap);
    }

    pub fn active_beats(&self) -> &[DecodedBeat] {
        match self.compare_mode {
            DeckCompareMode::Original if self.has_comparison() => &self.baseline_beats,
            _ => &self.working_beats,
        }
    }

    pub fn active_anchors(&self) -> &[f64] {
        match self.compare_mode {
            DeckCompareMode::Original if self.has_comparison() => &self.baseline_anchors,
            _ => &self.working_anchors,
        }
    }

    pub fn active_cue_marks(&self) -> Vec<CueMark> {
        self.working_cues
            .iter()
            .map(|c| CueMark {
                kind: c.kind,
                ms: c.in_msec,
                end_ms: c.out_msec,
            })
            .collect()
    }

    pub fn has_phaseit_result(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.staged_grid.is_some())
    }

    pub fn has_comparison(&self) -> bool {
        self.has_phaseit_result() || self.grid_dirty
    }

    pub fn regime_label(&self) -> &'static str {
        if let Some(ref g) = self.snapshot.as_ref().and_then(|s| s.staged_grid.as_ref()) {
            match g.regime.as_str() {
                "constant" => "Constant",
                "piecewise" => "Piecewise",
                "elastic" => "Elastic",
                _ => "Constant",
            }
        } else if self.working_anchors.len() > 1 {
            "Elastic"
        } else if !self.working_beats.is_empty() {
            "Constant"
        } else {
            ""
        }
    }

    pub fn dominant_meter(&self) -> u16 {
        self.snapshot
            .as_ref()
            .and_then(|s| s.staged_grid.as_ref())
            .map(|g| g.dominant_meter)
            .unwrap_or(4)
    }

    pub fn current_bpm(&self) -> f64 {
        self.working_beats
            .first()
            .map(|b| b.tempo_x100 as f64 / 100.0)
            .unwrap_or(0.0)
    }

    pub fn sync_bpm_input(&mut self) {
        let bpm = self.current_bpm();
        self.bpm_input = if bpm > 0.0 {
            format!("{bpm:.2}")
        } else {
            String::new()
        };
    }

    pub fn can_undo(&self) -> bool {
        self.loaded_track_id
            .as_ref()
            .and_then(|id| self.undo_stacks.get(id))
            .is_some_and(|s| !s.is_empty())
    }

    pub fn can_redo(&self) -> bool {
        self.loaded_track_id
            .as_ref()
            .and_then(|id| self.redo_stacks.get(id))
            .is_some_and(|s| !s.is_empty())
    }

    pub fn push_undo(&mut self) {
        let Some(id) = self.loaded_track_id.clone() else {
            return;
        };
        let entry = DeckUndoEntry {
            beats: self.working_beats.clone(),
            anchors: self.working_anchors.clone(),
            cues: self.working_cues.clone(),
        };
        let stack = self.undo_stacks.entry(id.clone()).or_default();
        stack.push(entry);
        if stack.len() > 64 {
            stack.remove(0);
        }
        self.redo_stacks.remove(&id);
    }

    pub fn undo(&mut self) -> bool {
        let Some(id) = self.loaded_track_id.clone() else {
            return false;
        };
        let Some(prev) = self.undo_stacks.get_mut(&id).and_then(|s| s.pop()) else {
            return false;
        };
        let cur = DeckUndoEntry {
            beats: std::mem::replace(&mut self.working_beats, prev.beats),
            anchors: std::mem::replace(&mut self.working_anchors, prev.anchors),
            cues: std::mem::replace(&mut self.working_cues, prev.cues),
        };
        self.redo_stacks.entry(id).or_default().push(cur);
        self.grid_dirty = true;
        self.cues_dirty = true;
        self.sync_bpm_input();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(id) = self.loaded_track_id.clone() else {
            return false;
        };
        let Some(next) = self.redo_stacks.get_mut(&id).and_then(|s| s.pop()) else {
            return false;
        };
        let cur = DeckUndoEntry {
            beats: std::mem::replace(&mut self.working_beats, next.beats),
            anchors: std::mem::replace(&mut self.working_anchors, next.anchors),
            cues: std::mem::replace(&mut self.working_cues, next.cues),
        };
        self.undo_stacks.entry(id).or_default().push(cur);
        self.grid_dirty = true;
        self.cues_dirty = true;
        self.sync_bpm_input();
        true
    }

    pub fn apply_grid_op(&mut self, op: GridEditOp) -> bool {
        if self.working_beats.is_empty() {
            return false;
        }
        self.push_undo();
        let (beats, anchors) = apply_edit(&self.working_beats, &self.working_anchors, op);
        self.working_beats = beats;
        self.working_anchors = anchors;
        self.compare_mode = DeckCompareMode::Edited;
        self.grid_dirty = true;
        self.save_status = "Saving…".into();
        self.sync_bpm_input();
        true
    }
}

fn derive_anchors(beats: &[DecodedBeat]) -> Vec<f64> {
    let mut anchors = Vec::new();
    let mut prev_tempo: Option<u16> = None;
    for b in beats {
        if prev_tempo.is_none_or(|t| t != b.tempo_x100) {
            anchors.push(b.time_sec);
            prev_tempo = Some(b.tempo_x100);
        }
    }
    anchors
}

/// Modal dialogs rendered via WinUI 3 `ContentDialog`.
#[derive(Debug, Clone)]
pub enum ActiveDialog {
    NewPlaylist {
        parent_id: Option<String>,
        parent_name: Option<String>,
        name: String,
    },
    RenamePlaylist {
        id: String,
        original_name: String,
        name: String,
        is_folder: bool,
    },
    DeletePlaylist {
        id: String,
        name: String,
    },
    DefaultFilter {
        collection: Collection,
        title: String,
        value: String,
    },
    DeleteTracks {
        ids: Vec<String>,
        count: usize,
        first_title: String,
        any_local_present: bool,
        with_audio: bool,
    },
    BypassRekordbox,
    SearchHelp,
    Acknowledgments,
    About,
    UpdateAvailable {
        version: String,
        notes: String,
    },
    QuitWarning {
        detail: String,
    },
    AddMusicLinks {
        text: String,
    },
    LiveModeConfirm,
    EditDiscoveryTitle {
        id: i64,
        title: String,
    },
    SearchSoulseek {
        id: i64,
        title: String,
        query: String,
    },
    SetBandcampAmount {
        id: i64,
        title: String,
        amount: String,
    },
    MatchLocalTrack {
        id: i64,
        title: String,
        current_path: Option<String>,
        query: String,
        selected_path: Option<String>,
    },
    DiscoveryCartReview,
}

/// Editable Discovery settings mirrored from `Discovery::snapshot()["settings"]`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DiscoverySettingsData {
    pub soundcloud: Option<String>,
    pub soundcloud_playlist: Option<String>,
    pub link_inbox: Option<String>,
    pub singles: String,
    pub albums: String,
    pub downloads: String,
    pub playlist_prefix: Option<String>,
}

/// Discovery snapshot parsed directly from `Discovery::snapshot()` JSON.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DiscoverySnapshot {
    pub configured: bool,
    pub live: bool,
    pub paused: bool,
    pub syncing: bool,
    pub searching_soulseek_id: Option<i64>,
    pub status: String,
    pub downloads: String,
    pub library_status: String,
    pub library_error: Option<String>,
    pub sync_issues: Vec<String>,
    pub settings_error: String,
    pub settings: DiscoverySettingsData,
    pub soundcloud_playlist_title: Option<String>,
    pub cart_status: String,
    pub cart_busy: bool,
    pub cart_completed: u64,
    pub error: Option<DiscoveryError>,
    pub rows: Vec<serde_json::Value>,
    pub jobs: Vec<serde_json::Value>,
    pub offers: Vec<serde_json::Value>,
    pub inspected: Option<i64>,
    pub archives: Vec<serde_json::Value>,
    pub local_search: Option<serde_json::Value>,
    pub job: Option<serde_json::Value>,
    pub plan: Option<serde_json::Value>,
    pub review_error: Option<serde_json::Value>,
    pub batch: Option<serde_json::Value>,
    pub cart_review: Option<serde_json::Value>,
}

impl DiscoverySnapshot {
    pub fn soundcloud_playlist_label(&self) -> Option<String> {
        if let Some(title) = self
            .soundcloud_playlist_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(title.to_owned());
        }
        let raw = self.settings.soundcloud_playlist.as_deref()?;
        let after_sets = raw.split("/sets/").nth(1)?;
        let slug = after_sets
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .replace('-', " ");
        let trimmed = slug.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub fn sync_source_label(&self) -> String {
        let has_likes = self
            .settings
            .soundcloud
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        match (has_likes, self.soundcloud_playlist_label()) {
            (true, Some(playlist)) => format!("SoundCloud Likes & “{playlist}”"),
            (false, Some(playlist)) => format!("SoundCloud “{playlist}”"),
            (true, None) => "SoundCloud Likes".into(),
            (false, None) => "Discovery sources".into(),
        }
    }

    pub fn loading_row_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.get("loading").and_then(|v| v.as_bool()) == Some(true))
            .count()
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DiscoveryError {
    pub id: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryTab {
    Wanted,
    Downloaded,
    Filed,
    Excluded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoverySort {
    #[default]
    Default,
    AwaitingSource,
    Title,
    Status,
}

impl DiscoverySort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::AwaitingSource => "Awaiting Source",
            Self::Title => "Title (A–Z)",
            Self::Status => "Status",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiscoveryBatchSort {
    #[default]
    Default,
    AwaitingSource,
    Source,
    Title,
}

impl DiscoveryBatchSort {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::AwaitingSource => "Awaiting Source",
            Self::Source => "Source Type",
            Self::Title => "Title (A–Z)",
        }
    }
}

/// A sorted row in the virtualized LibraryTable.
#[derive(Debug, Clone)]
pub struct TableRowEntry {
    pub position: usize,
    pub row_index: usize,
}

/// Complete client-side application state owned by the main `windows-reactor` component.
pub struct AppState {
    pub prefs: UiPrefs,
    pub open_error: Option<String>,
    pub status_text: String,
    pub status_level: StatusLevel,
    pub rekordbox_running: bool,
    pub bypass_rekordbox_check: bool,
    pub copy_replace: bool,
    pub copy_lock: bool,
    pub unresolved_errors: bool,
    pub work_in_flight: String,

    pub scope: AppScope,
    pub query: String,
    pub rows: Rc<Vec<ResolvedTrackRow>>,
    pub row_index_by_id: HashMap<String, usize>,
    pub playlists: Vec<PlaylistNode>,
    pub collapsed_folders: HashSet<String>,
    pub collections: Vec<(Collection, usize)>,
    pub visible_indices: Vec<usize>,
    pub sorted_rows: Rc<Vec<TableRowEntry>>,
    pub table_rev: u64,

    pub selection: HashSet<String>,
    pub primary_selection: Option<String>,
    pub inspection: Option<TrackInspection>,
    pub copied_artwork_track_id: Option<String>,

    pub notices: Vec<Notice>,
    pub toast_notice: Option<Notice>,
    pub toast_deadline: Option<std::time::Instant>,
    pub polled_once: bool,
    pub update_status: Option<String>,
    pub update_busy: bool,
    pub confirmations: Vec<ConfirmSnapshot>,
    pub presented_confirm: Option<ConfirmKind>,
    pub queue_entries: Vec<Entry>,
    pub queue_entry_labels: HashMap<i64, String>,
    pub shop_progress: ShopProgress,
    pub offers: Vec<OfferSnapshot>,
    pub shop_track_states: HashMap<String, i64>,
    pub downloads: Vec<DownloadSnapshot>,
    pub analyze_progress: AnalyzeProgress,
    pub cover_status: CoverStatus,
    pub cover_review: Option<CoverReviewPayload>,
    pub cover_review_presented: bool,
    pub cover_selections: HashMap<String, i32>,
    pub cover_custom_files: HashMap<String, String>,

    pub settings: Vec<(&'static Field, String)>,
    pub credentials: Vec<(&'static Credential, CredentialState)>,
    pub setting_drafts: HashMap<String, String>,
    pub credential_drafts: HashMap<String, String>,
    pub phaseit_model: Option<(ModelStatus, usize, usize)>,
    pub config_path: Option<PathBuf>,
    pub setting_error: Option<String>,

    pub deck: DeckState,
    pub deck_shown: bool,
    pub inspector_shown: bool,
    pub activity_shown: bool,
    pub activity_sync_history_expanded: bool,
    pub dismissed_discovery_error_id: Option<u64>,
    pub settings_open: bool,
    pub settings_tab: usize,

    pub discovery: DiscoverySnapshot,
    pub discovery_row_haystacks: Vec<String>,
    pub discovery_rev: u64,
    pub discovery_settings_draft: DiscoverySettingsData,
    pub discovery_settings_dirty: bool,
    pub discovery_tab: DiscoveryTab,
    pub discovery_sort: DiscoverySort,
    pub discovery_batch_sort: DiscoveryBatchSort,
    pub discovery_query: String,
    pub discovery_selected_key: Option<String>,
    pub discovery_selected_keys: HashSet<String>,
    pub discovery_batch_ids: Option<Vec<i64>>,
    pub discovery_batch_token: String,
    pub discovery_batch_last_plan: Option<serde_json::Value>,
    pub discovery_batch_expanded_id: Option<i64>,

    pub active_dialog: Option<ActiveDialog>,
    pub text_input_focused: bool,
    pub playhead_label: String,
}

impl AppState {
    pub fn new() -> Self {
        let prefs = UiPrefs::load();
        let deck_shown = prefs.deck_shown;
        let inspector_shown = prefs.inspector_shown;
        Self {
            prefs,
            open_error: None,
            status_text: "Opening Rekordbox library…".into(),
            status_level: StatusLevel::Info,
            rekordbox_running: false,
            bypass_rekordbox_check: false,
            copy_replace: false,
            copy_lock: false,
            unresolved_errors: false,
            work_in_flight: String::new(),
            scope: AppScope::Collection(Collection::Library),
            query: String::new(),
            rows: Rc::new(Vec::new()),
            row_index_by_id: HashMap::new(),
            playlists: Vec::new(),
            collapsed_folders: HashSet::new(),
            collections: Vec::new(),
            visible_indices: Vec::new(),
            sorted_rows: Rc::new(Vec::new()),
            table_rev: 1,
            selection: HashSet::new(),
            primary_selection: None,
            inspection: None,
            copied_artwork_track_id: None,
            notices: Vec::new(),
            toast_notice: None,
            toast_deadline: None,
            polled_once: false,
            update_status: None,
            update_busy: false,
            confirmations: Vec::new(),
            presented_confirm: None,
            queue_entries: Vec::new(),
            queue_entry_labels: HashMap::new(),
            shop_progress: ShopProgress::default(),
            offers: Vec::new(),
            shop_track_states: HashMap::new(),
            downloads: Vec::new(),
            analyze_progress: AnalyzeProgress::default(),
            cover_status: CoverStatus::idle(),
            cover_review: None,
            cover_review_presented: false,
            cover_selections: HashMap::new(),
            cover_custom_files: HashMap::new(),
            settings: Vec::new(),
            credentials: Vec::new(),
            setting_drafts: HashMap::new(),
            credential_drafts: HashMap::new(),
            phaseit_model: None,
            config_path: None,
            setting_error: None,
            deck: DeckState::default(),
            deck_shown,
            inspector_shown,
            activity_shown: false,
            activity_sync_history_expanded: false,
            dismissed_discovery_error_id: None,
            settings_open: false,
            settings_tab: 0,
            discovery: DiscoverySnapshot::default(),
            discovery_row_haystacks: Vec::new(),
            discovery_rev: 0,
            discovery_settings_draft: DiscoverySettingsData::default(),
            discovery_settings_dirty: false,
            discovery_tab: DiscoveryTab::Wanted,
            discovery_sort: DiscoverySort::Default,
            discovery_batch_sort: DiscoveryBatchSort::Default,
            discovery_query: String::new(),
            discovery_selected_key: None,
            discovery_selected_keys: HashSet::new(),
            discovery_batch_ids: None,
            discovery_batch_token: String::new(),
            discovery_batch_last_plan: None,
            discovery_batch_expanded_id: None,
            active_dialog: None,
            text_input_focused: false,
            playhead_label: "0:00.00 / 0:00".into(),
        }
    }

    pub fn poll_request(&self) -> PollRequest {
        PollRequest {
            scope: self.scope.to_core_scope(),
            query: self.query.clone(),
            default_filters: self.prefs.collection_default_filters.clone(),
            inspected_id: if self.selection.len() == 1 {
                self.selection.iter().next().cloned()
            } else {
                None
            },
        }
    }

    pub fn active_default_filter(&self) -> String {
        match &self.scope {
            AppScope::Collection(c) => self
                .prefs
                .collection_default_filters
                .get(&format!("{c:?}"))
                .cloned()
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    pub fn scope_title(&self) -> String {
        match &self.scope {
            AppScope::Discovery => "Discovery".into(),
            AppScope::Collection(c) => c.title().into(),
            AppScope::Playlist(id) => self
                .playlists
                .iter()
                .find(|p| &p.id == id)
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "Playlist".into()),
        }
    }

    pub fn scope_subtitle(&self) -> String {
        match &self.scope {
            AppScope::Discovery => {
                if self.discovery.live {
                    "Live".into()
                } else {
                    "Preview".into()
                }
            }
            _ => {
                let count = format!("{} tracks", self.sorted_rows.len());
                let df = self.active_default_filter();
                if df.is_empty() {
                    count
                } else {
                    format!("{count} · Filter: {df}")
                }
            }
        }
    }

    pub fn is_playlist_scope(&self) -> bool {
        matches!(self.scope, AppScope::Playlist(_))
    }

    pub fn active_playlist_id(&self) -> Option<&str> {
        match &self.scope {
            AppScope::Playlist(id) => Some(id.as_str()),
            _ => None,
        }
    }

    pub fn can_reorder_playlist(&self) -> bool {
        let Some(pid) = self.active_playlist_id() else {
            return false;
        };
        let editable = self
            .playlists
            .iter()
            .find(|p| p.id == pid)
            .is_some_and(|p| !p.folder && !p.smart);
        if !editable || self.selection.is_empty() {
            return false;
        }
        let sorts = self.active_sorts();
        sorts.is_empty() || (sorts[0].column == "position" && sorts[0].forward)
    }

    pub fn active_sorts(&self) -> Vec<SavedSort> {
        let key = self.scope.pref_key();
        if let Some(s) = self.prefs.table_sort_orders.get(&key)
            && !s.is_empty()
        {
            return s.clone();
        }
        if self.is_playlist_scope() {
            vec![SavedSort {
                column: "position".into(),
                forward: true,
            }]
        } else {
            vec![SavedSort {
                column: "title".into(),
                forward: true,
            }]
        }
    }

    pub fn toggle_sort(&mut self, column: &str) {
        let mut current = self.active_sorts();
        let forward = if current.first().is_some_and(|s| s.column == column) {
            !current[0].forward
        } else {
            true
        };
        current.retain(|s| s.column != column);
        current.insert(
            0,
            SavedSort {
                column: column.into(),
                forward,
            },
        );
        current.truncate(2);
        self.prefs
            .table_sort_orders
            .insert(self.scope.pref_key(), current);
        self.prefs.save();
        self.rebuild_sorted_rows();
    }

    pub fn rebuild_sorted_rows(&mut self) {
        let sorts = self.active_sorts();
        let rows = &self.rows;
        let mut entries: Vec<TableRowEntry> = self
            .visible_indices
            .iter()
            .enumerate()
            .filter(|&(_, &ri)| ri < rows.len())
            .map(|(pos, &ri)| TableRowEntry {
                position: pos + 1,
                row_index: ri,
            })
            .collect();

        if sorts.is_empty()
            || (sorts.len() == 1 && sorts[0].column == "position" && sorts[0].forward)
        {
            // Already in native order.
        } else if sorts.len() == 1 && sorts[0].column == "position" && !sorts[0].forward {
            entries.reverse();
        } else {
            entries.sort_by(|a, b| {
                for s in &sorts {
                    let ra = &rows[a.row_index].row;
                    let rb = &rows[b.row_index].row;
                    let ord = match s.column.as_str() {
                        "position" => a.position.cmp(&b.position),
                        "title" => cmp_ci(&ra.title, &rb.title),
                        "artist" => cmp_ci(&ra.artist, &rb.artist),
                        "bpm" => ra.bpm.unwrap_or(0).cmp(&rb.bpm.unwrap_or(0)),
                        "key" => ra.key.cmp(&rb.key),
                        "time" => ra.length.unwrap_or(0).cmp(&rb.length.unwrap_or(0)),
                        "source" => source_label(ra).cmp(&source_label(rb)),
                        "cues" => ra.cue_count.cmp(&rb.cue_count),
                        _ => std::cmp::Ordering::Equal,
                    };
                    if ord != std::cmp::Ordering::Equal {
                        return if s.forward { ord } else { ord.reverse() };
                    }
                }
                a.position.cmp(&b.position)
            });
        }

        self.sorted_rows = Rc::new(entries);
        self.table_rev = self.table_rev.wrapping_add(1);
    }

    pub fn apply_snapshot(&mut self, snap: UiSnapshot) -> bool {
        let mut deck_updated = false;
        if snap.open_error.is_some() {
            self.open_error = snap.open_error;
        }
        self.status_text = snap.status_text;
        self.status_level = snap.status_level;
        self.rekordbox_running = snap.rekordbox_running;
        self.bypass_rekordbox_check = snap.bypass_rekordbox_check;
        self.copy_replace = snap.copy_replace;
        self.copy_lock = snap.copy_lock;
        self.unresolved_errors = snap.unresolved_errors;
        self.work_in_flight = snap.work_in_flight;

        let mut need_resort = false;
        if let Some(rows) = snap.rows {
            let mut map = HashMap::with_capacity(rows.len());
            for (i, r) in rows.iter().enumerate() {
                map.insert(r.row.id.clone(), i);
            }
            self.rows = Rc::new(rows);
            self.row_index_by_id = map;
            need_resort = true;
        }
        if let Some(playlists) = snap.playlists {
            self.playlists = playlists;
        }
        if let Some(collections) = snap.collections {
            self.collections = collections;
        }
        if let Some(vis) = snap.visible_indices {
            self.visible_indices = vis;
            need_resort = true;
        }
        if let Some(insp) = snap.inspection {
            self.inspection = insp;
        }
        if !snap.notices.is_empty() {
            if self.polled_once
                && let Some(important) = snap.notices.iter().rev().find(|n| {
                    matches!(n.level, StatusLevel::Err | StatusLevel::Warn) || n.action.is_some()
                })
            {
                let secs = if important.action.is_some() { 8 } else { 6 };
                self.toast_notice = Some(important.clone());
                self.toast_deadline =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(secs));
            }
            self.notices.extend(snap.notices);
            if self.notices.len() > 200 {
                let drop_n = self.notices.len() - 200;
                self.notices.drain(0..drop_n);
            }
        }
        self.polled_once = true;
        let prev_kinds: HashSet<ConfirmKind> = self.confirmations.iter().map(|c| c.kind).collect();
        self.confirmations = snap.confirmations;
        // Auto-present newly arrived confirmations if none is currently open.
        if let Some(req_kind) = snap.open_confirm_request {
            self.presented_confirm = Some(req_kind);
        } else if let Some(new_c) = self
            .confirmations
            .iter()
            .find(|c| !prev_kinds.contains(&c.kind))
        {
            crate::os_win::notify_if_inactive("Rekord Ripper — Review Ready", &new_c.view.title);
            if self.presented_confirm.is_none() {
                self.presented_confirm = Some(new_c.kind);
            }
        } else if let Some(pk) = self.presented_confirm
            && !self.confirmations.iter().any(|c| c.kind == pk)
        {
            self.presented_confirm = None;
        }

        self.queue_entries = snap.queue_entries;
        self.queue_entry_labels = snap.queue_entry_labels;
        self.shop_progress = snap.shop_progress;
        self.offers = snap.offers;
        self.shop_track_states = snap.shop_track_states;
        self.downloads = snap.downloads;
        self.analyze_progress = snap.analyze_progress;
        self.cover_status = snap.cover_status;

        if let Some(rev_opt) = snap.cover_review {
            let had = self.cover_review.is_some();
            self.cover_review = rev_opt;
            if let Some(ref payload) = self.cover_review {
                self.cover_selections.clear();
                self.cover_custom_files.clear();
                for t in &payload.tracks {
                    if let Some(def) = t.default_selection {
                        self.cover_selections.insert(t.content_id.clone(), def);
                    }
                }
                if !had {
                    self.cover_review_presented = true;
                }
            } else {
                self.cover_review_presented = false;
            }
        }

        if let Some(settings) = snap.settings {
            self.settings = settings;
        }
        if let Some(creds) = snap.credentials {
            self.credentials = creds;
        }
        if let Some(pm) = snap.phaseit_model {
            self.phaseit_model = Some(pm);
        }
        if let Some(cp) = snap.config_path {
            self.config_path = Some(cp);
        }
        if snap.setting_error.is_some() {
            self.setting_error = snap.setting_error;
        }
        if let Some(deck) = snap.deck {
            self.deck.ingest_snapshot(deck);
            deck_updated = true;
        }
        if let Some(djson) = snap.discovery_json
            && let Ok(parsed) = serde_json::from_str::<DiscoverySnapshot>(&djson)
        {
            if parsed.cart_completed > self.discovery.cart_completed {
                self.activity_shown = true;
            }
            let settings_changed = parsed.settings != self.discovery.settings;
            if !self.discovery_settings_dirty || settings_changed {
                self.discovery_settings_draft = parsed.settings.clone();
                if settings_changed {
                    self.discovery_settings_dirty = false;
                }
            }
            if let Some(ref p) = parsed.plan
                && p.get("token").and_then(|v| v.as_str())
                    == Some(self.discovery_batch_token.as_str())
            {
                self.discovery_batch_last_plan = Some(p.clone());
            }
            self.discovery_row_haystacks = parsed
                .rows
                .iter()
                .map(|row| {
                    let title = row.get("title").and_then(|v| v.as_str()).unwrap_or("");
                    let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                    let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
                    let local_title = row
                        .get("local_title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    format!("{title} {local_title} {detail} {source}").to_lowercase()
                })
                .collect();
            self.discovery = parsed;
            self.discovery_rev = self.discovery_rev.wrapping_add(1);
        }

        if need_resort {
            self.rebuild_sorted_rows();
        }
        deck_updated
    }

    pub fn track_by_id(&self, id: &str) -> Option<&ResolvedTrackRow> {
        let &idx = self.row_index_by_id.get(id)?;
        self.rows.get(idx)
    }

    pub fn selected_tracks(&self) -> Vec<&ResolvedTrackRow> {
        self.selection
            .iter()
            .filter_map(|id| self.track_by_id(id))
            .collect()
    }

    pub fn deck_track(&self) -> Option<&ResolvedTrackRow> {
        self.deck
            .loaded_track_id
            .as_deref()
            .and_then(|id| self.track_by_id(id))
    }

    pub fn deck_can_write(&self) -> bool {
        !self.rekordbox_running || self.bypass_rekordbox_check
    }

    pub fn is_busy(&self) -> bool {
        self.shop_progress.busy
            || !self.downloads.is_empty()
            || matches!(
                self.analyze_progress.kind,
                crate::core_worker::AnalyzeProgressKind::Downloading
                    | crate::core_worker::AnalyzeProgressKind::Running
            )
            || matches!(self.cover_status.kind.as_str(), "searching" | "applying")
            || self.discovery.cart_busy
            || self.discovery.syncing
            || self.discovery.loading_row_count() > 0
    }

    pub fn active_discovery_error(&self) -> Option<&DiscoveryError> {
        self.discovery
            .error
            .as_ref()
            .filter(|e| self.dismissed_discovery_error_id != Some(e.id))
    }

    pub fn has_attention(&self) -> bool {
        !self.confirmations.is_empty()
            || (self.cover_review.is_some() && !self.cover_review_presented)
            || self.active_discovery_error().is_some()
    }

    pub fn discovery_wanted_count(&self) -> usize {
        self.discovery
            .rows
            .iter()
            .filter(|r| {
                r.get("group")
                    .and_then(|v| v.as_str())
                    .is_some_and(|g| g.eq_ignore_ascii_case("Wanted"))
            })
            .count()
    }

    pub fn playlist_siblings(&self, parent: Option<&str>) -> Vec<&PlaylistNode> {
        self.playlists
            .iter()
            .filter(|p| p.parent.as_deref() == parent)
            .collect()
    }

    pub fn target_folders_for(&self, node: &PlaylistNode) -> Vec<(String, String)> {
        // Folders that are neither `node` itself nor descendants of `node` nor its current parent.
        let mut blocked = HashSet::new();
        blocked.insert(node.id.as_str());
        if node.folder {
            let mut changed = true;
            while changed {
                changed = false;
                for p in &self.playlists {
                    if p.parent.as_deref().is_some_and(|par| blocked.contains(par))
                        && blocked.insert(p.id.as_str())
                    {
                        changed = true;
                    }
                }
            }
        }
        self.playlists
            .iter()
            .filter(|p| {
                p.folder
                    && !blocked.contains(p.id.as_str())
                    && node.parent.as_deref() != Some(p.id.as_str())
            })
            .map(|p| (p.id.clone(), self.playlist_path(&p.id)))
            .collect()
    }

    pub fn playlist_path(&self, id: &str) -> String {
        let mut parts = Vec::new();
        let mut cur = Some(id);
        let mut guard = 0;
        while let Some(cid) = cur {
            if guard > 32 {
                break;
            }
            guard += 1;
            if let Some(node) = self.playlists.iter().find(|p| p.id == cid) {
                parts.push(node.name.clone());
                cur = node.parent.as_deref();
            } else {
                break;
            }
        }
        parts.reverse();
        parts.join(" / ")
    }

    pub fn queue_entry_label(&self, entry: &Entry) -> String {
        if let Some(label) = self.queue_entry_labels.get(&entry.id) {
            return label.clone();
        }
        rekord_ripper::session::view::stored_state_label(
            entry.state,
            entry.verdict.as_deref(),
            false,
        )
        .0
    }

    pub fn upgrade_summary_for(&self, track_id: &str) -> String {
        if let Some(entry) = self
            .queue_entries
            .iter()
            .filter(|e| e.src_content_id == track_id)
            .max_by_key(|e| e.id)
        {
            return self.queue_entry_label(entry);
        }
        if let Some(best) = self.offers.iter().find(|o| o.src_id == track_id) {
            let fmt = match best.offer.offer.formats.as_deref() {
                Some(fs) if !fs.is_empty() => format!(
                    " · {}",
                    fs.iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join("/")
                ),
                _ => String::new(),
            };
            return format!("{}{}", best.offer.offer.backend().label(), fmt);
        }
        match self.shop_track_states.get(track_id).copied() {
            Some(-1) => "Searching…".into(),
            Some(0) => "No offers".into(),
            Some(n) if n > 0 => format!("{n} offer{}", if n == 1 { "" } else { "s" }),
            _ => String::new(),
        }
    }
}

/// Zero-allocation case-insensitive string comparison (ASCII fast path with Unicode fallback).
fn cmp_ci(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ba, bb) in a.bytes().zip(b.bytes()) {
            let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len());
    }
    let mut ca = a.chars().flat_map(char::to_lowercase);
    let mut cb = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ca.next(), cb.next()) {
            (Some(x), Some(y)) => {
                let ord = x.cmp(&y);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
        }
    }
}

pub fn display_title(row: &rekord_ripper::library::TrackRow) -> &str {
    if row.title.trim().is_empty() {
        "(untitled)"
    } else {
        row.title.as_str()
    }
}

pub fn bpm_text(row: &rekord_ripper::library::TrackRow) -> String {
    match row.bpm {
        Some(b) if b > 0 => format!("{:.2}", b as f64 / 100.0),
        _ => "—".into(),
    }
}

pub fn length_text(row: &rekord_ripper::library::TrackRow) -> String {
    match row.length {
        Some(s) if s > 0 => format!("{}:{:02}", s / 60, s % 60),
        _ => "—".into(),
    }
}

pub fn source_label(row: &rekord_ripper::library::TrackRow) -> String {
    match row.origin {
        Origin::Stream => "Stream".into(),
        Origin::Cloud => {
            let ft = file_type_name(row.file_type);
            let ft = if ft.is_empty() || ft == "-" {
                "Cloud"
            } else {
                ft
            };
            if row.present == Some(false) {
                format!("{ft} (Cloud · Missing)")
            } else if ft == "Cloud" {
                "Cloud".into()
            } else {
                format!("{ft} (Cloud)")
            }
        }
        Origin::Local => {
            let ft = file_type_name(row.file_type);
            let ft = if ft.is_empty() { "Local" } else { ft };
            if row.present == Some(false) {
                format!("{ft} (Missing)")
            } else {
                ft.into()
            }
        }
    }
}

pub fn hot_cue_slot_letter(kind: i64) -> Option<&'static str> {
    match kind {
        1 => Some("A"),
        2 => Some("B"),
        3 => Some("C"),
        5 => Some("D"),
        6 => Some("E"),
        7 => Some("F"),
        8 => Some("G"),
        9 => Some("H"),
        _ => None,
    }
}

pub fn slot_index_to_kind(slot_1_based: usize) -> i64 {
    match slot_1_based {
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 5,
        5 => 6,
        6 => 7,
        7 => 8,
        8 => 9,
        _ => 0,
    }
}

pub fn format_ms(ms: i64) -> String {
    let sec = (ms.max(0) as f64) / 1000.0;
    format!("{}:{:05.2}", (sec / 60.0) as u32, sec % 60.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rekord_ripper::phaseit::grid_edit::EditScope;

    #[test]
    fn search_hint_completes_positive_and_negated_terms() {
        let hints = SearchHint::completing("burial is:loss");
        assert!(hints.iter().any(|h| h.query == "burial is:lossless "));
        assert!(hints.iter().any(|h| h.query == "burial is:lossy "));

        let neg = SearchHint::completing("-is:lock");
        assert_eq!(neg.len(), 1);
        assert_eq!(neg[0].query, "-is:locked ");

        let pl = SearchHint::completing("p");
        assert!(pl.iter().any(|h| h.query == "p:"));
    }

    #[test]
    fn deck_state_applies_grid_edits_with_undo_redo() {
        let mut deck = DeckState::default();
        deck.loaded_track_id = Some("track-1".into());
        deck.working_beats = (0..16)
            .map(|i| DecodedBeat {
                time_sec: i as f64 * 0.5,
                time_ms: (i * 500) as u32,
                beat_number: ((i % 4) + 1) as u16,
                tempo_x100: 12000,
            })
            .collect();
        deck.working_anchors = vec![0.0];

        assert!(!deck.can_undo());
        assert!(deck.apply_grid_op(GridEditOp::ShiftMs {
            delta_ms: 10.0,
            playhead_ms: 0.0,
            scope: EditScope::WholeTrack,
        }));
        assert!(deck.can_undo());
        assert!((deck.working_beats[0].time_sec - 0.01).abs() < 1e-4);

        assert!(deck.undo());
        assert!(deck.can_redo());
        assert!(deck.working_beats[0].time_sec.abs() < 1e-4);

        assert!(deck.redo());
        assert!((deck.working_beats[0].time_sec - 0.01).abs() < 1e-4);
    }

    #[test]
    fn target_folders_excludes_self_and_descendants() {
        let mut st = AppState::new();
        st.playlists = vec![
            PlaylistNode {
                id: "f1".into(),
                name: "Root".into(),
                parent: None,
                folder: true,
                smart: false,
            },
            PlaylistNode {
                id: "f2".into(),
                name: "Child".into(),
                parent: Some("f1".into()),
                folder: true,
                smart: false,
            },
            PlaylistNode {
                id: "f3".into(),
                name: "Other".into(),
                parent: None,
                folder: true,
                smart: false,
            },
        ];
        let targets = st.target_folders_for(&st.playlists[0]);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].0, "f3");
    }
}
