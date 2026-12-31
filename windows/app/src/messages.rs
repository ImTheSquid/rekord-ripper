//! Typed UI messages routed through the root `windows-reactor` component.

use std::path::PathBuf;

use rekord_ripper::acquire::ItemRef;
use rekord_ripper::phaseit::decoder::DecodeMode;
use rekord_ripper::session::ConfirmKind;
use rekord_ripper::session::collections::Collection;

use crate::state::{
    AppScope, DeckCompareMode, DeckEditScope, DiscoveryBatchSort, DiscoverySort, DiscoveryTab,
    MoveDir,
};

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum AppMessage {
    // Core worker & periodic refresh
    DrainCore,
    ArtworkReady,
    Tick,
    Reload,
    RequestQuit,
    ConfirmQuit,

    // Navigation & Search
    SelectScope(AppScope),
    ToggleFolder(String),
    QueryChanged(String),
    ToggleDeck,
    ToggleInspector,
    ToggleActivity,
    ToggleSyncHistory,
    DismissDiscoveryError(u64),
    OpenSettings,
    CheckForUpdates,
    OpenAcknowledgments,
    ShowSearchHelp,
    ShowAbout,

    // Table & Selection
    SortBy(String),
    SelectTrack {
        id: String,
        ctrl: bool,
        shift: bool,
    },
    SelectAllVisible,
    OpenTrackInDeck(String),
    DropFilesOnTrack {
        src_id: String,
        paths: Vec<PathBuf>,
    },
    DropTracksOnTrack {
        src_id: String,
        dst_ids: Vec<String>,
    },
    DropTracksOnPlaylist {
        playlist_id: String,
        track_ids: Vec<String>,
    },

    // Playlist & Track mutations
    PromptNewPlaylist {
        parent_id: Option<String>,
        parent_name: Option<String>,
    },
    PromptRenamePlaylist {
        id: String,
        current_name: String,
        is_folder: bool,
    },
    PromptDeletePlaylist {
        id: String,
        name: String,
    },
    MovePlaylistDir {
        id: String,
        dir: MoveDir,
    },
    MovePlaylistTo {
        id: String,
        parent: Option<String>,
    },
    MoveSelectedTracks(MoveDir),
    RemoveSelectedFromPlaylist,
    PromptDeleteSelectedTracks,
    PromptDefaultFilter(Collection),
    SetCopyOpts {
        replace: bool,
        lock: bool,
    },
    PromptBypassRekordbox,
    SetBypassRekordbox(bool),

    // Transfers, Shop, Downloads & Queue
    BuildTransfer {
        src_id: String,
        dst_ids: Vec<String>,
    },
    ShopSelected,
    ShopTrack(String),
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
    PickLocalFileForTrack(String),
    PromptImportLocalFiles {
        playlist_id: Option<String>,
    },
    PromptRelocateTrack(String),
    PromptAutoRelocate(Vec<String>),
    StartImport,
    StartApply,
    RetryEntry(i64),
    ForgetEntry(i64),
    StartForce(i64),
    StartClearQueue,

    // Confirmations & Notices
    PresentConfirm(ConfirmKind),
    DismissConfirm,
    AcceptConfirm(ConfirmKind),
    AcceptAnalyzeWithoutLock,
    CancelConfirm(ConfirmKind),
    PerformNotice(u64),
    CopyText(String),
    DismissToast,

    // PhaseIt & Beat Grid Deck
    AnalyzeSelected(Option<DecodeMode>),
    SetSelectedLocked(bool),
    DownloadPhaseItModel,
    RevealPath(PathBuf),

    // Beat Grid Deck interactive controls (M4)
    DetailMetrics {
        binding: windows_reactor::SwapChainPanelBinding,
        width: f64,
        height: f64,
        scale: f32,
    },
    OverviewMetrics {
        binding: windows_reactor::SwapChainPanelBinding,
        width: f64,
        height: f64,
        scale: f32,
    },
    SwapChainBound(&'static str, Result<(), String>),
    DeckTogglePlay,
    DeckCueDown,
    DeckCueUp,
    DeckToggleMetronome,
    DeckMetronomeVolume(f32),
    DeckZoomIn,
    DeckZoomOut,
    DeckScrubDetailStart(f64),
    DeckScrubDetailMove(f64),
    DeckScrubOverviewStart(f64),
    DeckScrubOverviewMove(f64),
    DeckScrubEnd,
    DeckSetCompareMode(DeckCompareMode),
    DeckSetEditScope(DeckEditScope),
    DeckSetPhaseItMode(DecodeMode),
    DeckAnalyzeNow,
    DeckToggleQuantize,
    DeckPressHotCue(usize),
    DeckDeleteHotCue(usize),
    DeckAddMemoryCue,
    DeckDeleteCueNearPlayhead,
    DeckDeleteCueAt(i64, i64),
    DeckJumpToCue {
        track_id: String,
        sec: f64,
        play: bool,
    },
    DeckPrevCue,
    DeckNextCue,
    DeckJumpBeats(i32),
    DeckSetBar1,
    DeckNudgeMs(f64),
    DeckShiftBeats(i32),
    DeckNudgeBpm(f64),
    DeckBpmTextChanged(String),
    DeckApplyBpmInput,
    DeckHalfBpm,
    DeckDoubleBpm,
    DeckAddAnchor,
    DeckRemoveAnchor,
    DeckUndo,
    DeckRedo,
    DeckFlushAutosave,

    // Cover Art
    FetchCoversSelected {
        include_existing: bool,
    },
    FetchMissingCovers,
    CopyCoverArtSource(String),
    PasteCoverArt,
    OpenCoverReview,
    CloseCoverReview,
    CoverSelectCandidate {
        content_id: String,
        choice: Option<i32>,
    },
    CoverPickLocalFile(String),
    CoverSelectStrong,
    CoverSelectAll,
    CoverClearAll,
    CoverApply,
    CoverCancel,

    // Settings
    SetSettingsTab(usize),
    SetAutoAdvance(bool),
    SetAutoCheckUpdates(bool),
    SetSetting {
        key: String,
        value: String,
    },
    SetCredential {
        key: String,
        value: String,
    },
    UpdateDiscoverySetting {
        field: &'static str,
        value: String,
    },
    SaveDiscoverySettings,

    // Discovery (M6)
    DiscoveryTabSelected(DiscoveryTab),
    DiscoverySortChanged(DiscoverySort),
    DiscoveryBatchSortChanged(DiscoveryBatchSort),
    DiscoveryQueryChanged(String),
    DiscoverySelectRow {
        key: String,
        ctrl: bool,
        shift: bool,
    },
    DiscoveryCommand(String),
    DiscoveryBatchCommands {
        cmds: Vec<String>,
        remove_keys: Vec<String>,
    },
    DiscoveryToggleLive,
    DiscoveryOpenAddLinks,
    DiscoveryOpenSettings,
    DiscoveryOpenCartReview,
    DiscoveryOpenEditTitle {
        id: i64,
        title: String,
    },
    DiscoveryOpenSoulseekSearch {
        id: i64,
        title: String,
    },
    DiscoveryOpenMatchLocal {
        id: i64,
        title: String,
        current_path: Option<String>,
    },
    DiscoveryPickLocalFile {
        id: i64,
    },
    DiscoveryOpenBandcampAmount {
        id: i64,
        title: String,
    },
    DiscoveryReviewBatch(Vec<i64>),
    DiscoveryBatchEdit(serde_json::Value),
    DiscoveryBatchRefresh,
    DiscoveryBatchToggleOffers(i64),
    DiscoveryBatchApprove,
    DiscoveryBatchClose,
    DiscoverySelectOfferDirect {
        id: i64,
        option: usize,
    },

    // Active ContentDialog interactions
    DialogTextChanged(String),
    DialogBoolChanged(bool),
    DialogSelectOption(String),
    DialogPickLocalFile,
    DialogPrimary,
    DialogSecondary,
    DialogClose,
    SetTextInputFocused(bool),
}
