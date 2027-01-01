import AppKit
import Observation
import RekordRipperBridge

/// The window's state, fed by `CoreActor` snapshots.
///
/// Main-actor only, and never touches Rust: every read arrives in a snapshot
/// and every action is sent to the actor, so a slow write cannot stall the UI.
@MainActor
@Observable
final class SessionModel {
    let discovery = DiscoveryModel()
    private(set) var openError: String?
    @ObservationIgnored private var core: CoreActor?
    @ObservationIgnored private var loop: Task<Void, Never>?
    @ObservationIgnored private var sleeper: Task<Void, Never>?

    // Library.
    private(set) var tracks: [Track] = []
    @ObservationIgnored private var trackIndex: [Track.ID: Int] = [:]
    @ObservationIgnored private var visibleIndices: [Int] = []
    private var libraryTracks: [Track] = []
    /// Bumped when the active track list content changes.
    private(set) var visibleRevision: UInt64 = 0
    /// Bumped when per-row upgrade badges change.
    private(set) var upgradeRevision: UInt64 = 0
    @ObservationIgnored private var visibleCache: [VisibleCacheKey: [Int]] = [:]
    @ObservationIgnored private var lastAppliedVisibleKey: VisibleCacheKey?
    @ObservationIgnored private var pendingRemovedTrackIDs: Set<Track.ID> = []

    private struct VisibleCacheKey: Hashable {
        let scope: Scope
        let query: String
        let filter: String
    }
    var visibleTracks: [Track] {
        guard scope == .discovery else { return libraryTracks }
        guard discovery.group == "Filed" else { return [] }
        var seen = Set<Track.ID>()
        return discovery.visibleRows.compactMap { row in
            guard let id = row.trackID, seen.insert(id).inserted else { return nil }
            return track(id)
        }
    }
    private(set) var playlists: [PlaylistNode] = []
    private(set) var collections: [CollectionCount] = []
    var scope = Scope.library {
        didSet {
            if scope != oldValue {
                applyCachedVisible()
                scheduleFastFilter()
            }
        }
    }
    var query = "" {
        didSet {
            if query != oldValue {
                applyCachedVisible()
                scheduleFastFilter()
            }
        }
    }
    @ObservationIgnored private var filterTask: Task<Void, Never>?
    private var defaultFilters: [String: String] = [:]
    private var savedSorts: [String: [SavedSort]] = [:]
    private var librarySelection = Set<Track.ID>()
    // Filed uses library IDs in the table, but keeps Discovery keys for review actions.
    var selection: Set<Track.ID> {
        get {
            guard scope == .discovery else { return librarySelection }
            guard discovery.group == "Filed", !discovery.selectedKeys.isEmpty else { return [] }
            return Set(
                discovery.visibleRows.compactMap {
                    discovery.selectedKeys.contains($0.key) ? $0.trackID : nil
                })
        }
        set {
            guard newValue != selection else { return }
            if scope == .discovery {
                guard discovery.group == "Filed" else { return }
                var remaining = newValue
                discovery.selectedKeys = Set(
                    discovery.visibleRows.compactMap { row in
                        guard let id = row.trackID, remaining.remove(id) != nil else { return nil }
                        return row.key
                    })
            } else {
                librarySelection = newValue
            }
            syncDeckToSelection()
            kick()
        }
    }
    /// True when the active table is sorted away from native order.
    var tableSorted: Bool {
        guard let saved = savedSorts[sortScopeKey], !saved.isEmpty else { return false }
        return !(activePlaylistID != nil && saved == [SavedSort(column: "position", order: .forward)])
    }
    private(set) var inspection: Inspection?

    // Session state.
    private(set) var status = StatusMessage()
    private(set) var rekordboxRunning = false
    private(set) var bypassRekordboxCheck = false
    private(set) var copyReplace = false
    private(set) var copyLock = false
    private(set) var shop = ShopStatus()
    private(set) var offers: [Offer] = []
    private var offersBySrc: [String: [Offer]] = [:]
    private(set) var shopStates: [String: Int64] = [:]
    /// What each backend answered for the inspected track.
    @ObservationIgnored private var answersTrack: String?
    private(set) var answers: [BackendAnswer] = []
    @ObservationIgnored private var searched = Set<String>()
    /// The last multi-track search, which the session works through in batches.
    @ObservationIgnored private var lastBasket = Set<String>()
    private(set) var fetch = FetchStatus()
    private(set) var downloads: [Download] = []
    private(set) var entries: [QueueEntry] = []
    private var entriesBySrc: [String: [QueueEntry]] = [:]
    @ObservationIgnored private var unresolvedErrors = false
    @ObservationIgnored private var workInFlight = ""

    // Notices.
    private(set) var notices: [Notice] = []
    /// Notices whose playlist edit has been undone, so their button goes.
    private(set) var undone = Set<UInt64>()
    private(set) var toast: Notice?
    @ObservationIgnored private var toastTimer: Task<Void, Never>?
    @ObservationIgnored private var toastHovered = false
    @ObservationIgnored private var polledOnce = false
    @ObservationIgnored private var localNotices: UInt64 = 0

    // Confirmations.
    private(set) var confirmations: [Confirmation] = []
    /// The one shown as a sheet. Others wait in the activity popover.
    var presented: Confirmation.Kind?
    /// Kinds the user just asked for, so theirs open as a sheet while one the
    /// pipeline opened waits to be looked at.
    @ObservationIgnored private var requested: [Confirmation.Kind: Date] = [:]

    var settingsTab = SettingsTab.general
    var activityShown = false
    var inspectorShown = true
    var deckShown = false {
        didSet {
            if deckShown && !oldValue {
                syncDeckToSelection()
            }
        }
    }

    // PhaseIt batch analysis & interactive Beat Grid Deck.
    let audioDeck = AudioDeckController()
    private(set) var analyze = AnalyzeStatus()
    private(set) var phaseItModel = PhaseItModelStatus()
    private(set) var deck = DeckSnapshot()

    // Interactive Cover Art Fetch & Visual Review.
    private(set) var coverStatus = CoverStatus()
    private(set) var coverReview: CoverReviewPayload?
    var coverReviewPresented = false
    /// Track whose cover art was copied via Copy Cover Art for pasting onto other tracks.
    private(set) var copiedArtworkTrackId: Track.ID?
    private(set) var coverCopyBusy = false

    enum DeckCompareMode: String, CaseIterable, Identifiable {
        case original
        case edited
        var id: String { rawValue }
    }

    private struct DeckGridState: Equatable {
        var beats: [DecodedBeat]
        var anchorsSec: [Double]
        var dominantMeter: UInt16
        var regime: String
        var cues: [EditableCue]
    }

    enum DeckSaveStatus: Equatable {
        case idle
        case saving
        case saved
        case pendingRekordbox
        case failed
    }

    private struct DeckTrackHistory {
        var baselineBeats: [DecodedBeat]
        var workingBeats: [DecodedBeat]
        var workingAnchors: [Double]
        var workingCues: [EditableCue]
        var dominantMeter: UInt16
        var regime: String
        var hasPhaseItResult: Bool
        var undoStack: [DeckGridState]
        var redoStack: [DeckGridState]
        var gridEditSeq: UInt64
        var gridSavedSeq: UInt64
        var cuesEditSeq: UInt64
        var cuesSavedSeq: UInt64

        var hasPendingSave: Bool {
            gridEditSeq != gridSavedSeq || cuesEditSeq != cuesSavedSeq
        }
    }

    var deckCompareMode = DeckCompareMode.edited {
        didSet { syncAudioDeckBeats() }
    }
    var deckEditScope = GridEditScope.wholeTrack
    /// Constant time-density zoom (points per second) so resizing the window
    /// reveals more/less waveform instead of stretching or squishing zoom.
    var deckPointsPerSec: Double = 95.0
    /// Rekordbox-style red `Q` Quantize toggle: snaps new Hot/Memory cues to the nearest beat.
    var deckQuantize = true
    private(set) var deckBaselineBeats: [DecodedBeat] = []
    private(set) var deckWorkingBeats: [DecodedBeat] = []
    private(set) var deckWorkingAnchors: [Double] = []
    private(set) var deckWorkingCues: [EditableCue] = []
    private(set) var deckDominantMeter: UInt16 = 4
    private(set) var deckRegime: String = ""
    private(set) var deckHasAudio = false
    private(set) var deckPhaseItBusy = false
    private(set) var deckHasPhaseItResult = false
    private(set) var deckSaveStatus: DeckSaveStatus = .idle
    private(set) var deckCanUndo = false
    private(set) var deckCanRedo = false
    @ObservationIgnored private var deckGridEditSeq: UInt64 = 0
    @ObservationIgnored private var deckGridSavedSeq: UInt64 = 0
    @ObservationIgnored private var deckCuesEditSeq: UInt64 = 0
    @ObservationIgnored private var deckCuesSavedSeq: UInt64 = 0
    @ObservationIgnored private var deckUndoStack: [DeckGridState] = []
    @ObservationIgnored private var deckRedoStack: [DeckGridState] = []
    @ObservationIgnored private var deckHistory: [Track.ID: DeckTrackHistory] = [:]
    @ObservationIgnored private var deckAutosaveTask: Task<Void, Never>?
    @ObservationIgnored private var deckFlushingTracks: Set<Track.ID> = []
    @ObservationIgnored private var deckPositions: [Track.ID: (playhead: Double, cue: Double)] = [:]
    @ObservationIgnored private var deckPositionRestoredGeneration: UInt64 = 0
    @ObservationIgnored private var deckRequestedTrackId: Track.ID?
    @ObservationIgnored private var deckAutoPlayOnLoad = false
    @ObservationIgnored private var lastDeckGeneration: UInt64 = 0
    @ObservationIgnored private var lastStagedGrid: DecodedGridPayload?

    private(set) var autoAdvance = true
    private(set) var settings: [Setting] = []
    private(set) var credentials: [CredentialSetting] = []
    /// Why the last edit to a setting was refused, by key.
    private(set) var settingError: (key: String, message: String)?
    private(set) var configPath = ""

    init() {
        do {
            core = try CoreActor()
        } catch let e as OpenError {
            openError = e.message
            return
        } catch {
            openError = "\(error)"
            return
        }
        let defaults = UserDefaults.standard
        Self.adoptPreferences(from: "com.github.imthesquid.rekord-ripper", into: defaults)
        defaultFilters = defaults.dictionary(forKey: "collectionDefaultFilters") as? [String: String] ?? [:]
        if let data = defaults.data(forKey: "tableSortOrders"),
            let decoded = try? JSONDecoder().decode([String: [SavedSort]].self, from: data)
        {
            savedSorts = decoded
        }
        setAutoAdvance(defaults.object(forKey: "autoAdvance") as? Bool ?? true)
        if defaults.object(forKey: "replaceCues") != nil {
            setCopyOptions(replace: defaults.bool(forKey: "replaceCues"), lock: defaults.bool(forKey: "lockAfterCopy"))
        }
        Notifier.shared.onOpen = { [weak self] kind in
            if let kind { self?.present(kind) }
        }
        Notifier.shared.start()
        discovery.filedOrderedKeys = { [weak self] in
            guard let self, self.scope == .discovery, self.discovery.group == "Filed" else { return nil }
            let keysByTrackID = Dictionary(
                self.discovery.visibleRows.compactMap { row in row.trackID.map { ($0, row.key) } },
                uniquingKeysWith: { first, _ in first }
            )
            return self.sortedTableTracks(savedSorts: self.activeSavedSorts).compactMap { keysByTrackID[$0.id] }
        }
        loop = Task { [weak self] in
            guard let core = self?.core else { return }
            let path = await core.run { $0.config_path().toString() }
            self?.configPath = path
            await self?.pollLoop()
        }
    }

    // MARK: Polling

    private func pollLoop() async {
        while !Task.isCancelled, let core {
            apply(await core.poll(request))
            let nap = Task { _ = try? await Task.sleep(for: .milliseconds(200)) }
            sleeper = nap
            await nap.value
        }
    }

    /// Polls now rather than at the next tick.
    private func kick() {
        sleeper?.cancel()
    }

    /// Runs only the lightweight visibility filter on the core actor so typing
    /// in the search box updates immediately without a full `poll()`.
    private func scheduleFastFilter() {
        filterTask?.cancel()
        guard scope != .discovery, let core else {
            kick()
            return
        }
        let targetScope = scope
        let targetQuery = query
        let targetFilter = defaultFilter
        let key = VisibleCacheKey(scope: targetScope, query: targetQuery, filter: targetFilter)
        if visibleCache[key] != nil {
            return
        }
        filterTask = Task { [weak self] in
            let v = await core.filterVisible(
                scope: targetScope,
                query: targetQuery,
                defaultFilter: targetFilter
            )
            guard !Task.isCancelled, let self else { return }
            self.visibleCache[key] = v
            if self.scope == targetScope && self.query == targetQuery && self.defaultFilter == targetFilter {
                if v != self.visibleIndices || self.lastAppliedVisibleKey != key {
                    self.visibleIndices = v
                    self.libraryTracks = v.compactMap { $0 < self.tracks.count ? self.tracks[$0] : nil }
                    self.lastAppliedVisibleKey = key
                    self.visibleRevision &+= 1
                }
            }
        }
    }

    private var request: PollRequest {
        PollRequest(
            scope: scope,
            query: query,
            defaultFilters: defaultFilters,
            inspected: selection.count == 1 ? selection.first : nil,
            searched: searched
        )
    }

    private func apply(_ s: Snapshot) {
        let currentKey = VisibleCacheKey(scope: scope, query: query, filter: defaultFilter)
        let willChangeList = s.visible != nil || s.tracks != nil
        let sameVisibleList = willChangeList && scope != .discovery && lastAppliedVisibleKey == currentKey
        let previousDisplayed = sameVisibleList ? displayedTrackIDs : []
        let previousSelection = librarySelection
        var libraryListUpdated = false

        if let t = s.tracks {
            tracks = t
            trackIndex = Dictionary(uniqueKeysWithValues: t.enumerated().map { ($1.id, $0) })
            visibleCache.removeAll()
        }
        if let p = s.playlists {
            visibleCache.removeAll()
            if p != playlists { playlists = p }
        }
        if let c = s.collections, c != collections { collections = c }
        if let st = s.settings { settings = st }
        if let c = s.credentials { credentials = c }
        if let m = s.phaseItModel { phaseItModel = m }
        assign(\.analyze, s.analyze)
        if let d = s.deck { applyDeckSnapshot(d) }
        let wasApplyingCovers = coverStatus.kind == "applying"
        assign(\.coverStatus, s.coverStatus)
        if wasApplyingCovers && s.coverStatus.kind == "idle" {
            Artwork.invalidateAll()
        }
        if let cr = s.coverReview {
            let previousRev = coverReview?.revision
            coverReview = cr
            if let cr, cr.revision != previousRev {
                coverReviewPresented = true
                activityShown = false
            } else if cr == nil {
                coverReviewPresented = false
            }
        }
        if let v = s.visible, let vs = s.visibleScope {
            let key = VisibleCacheKey(scope: vs, query: s.visibleQuery, filter: s.visibleFilter)
            visibleCache[key] = v
            if vs == scope && s.visibleQuery == query && s.visibleFilter == defaultFilter {
                if v != visibleIndices || s.tracks != nil {
                    visibleIndices = v
                    libraryTracks = v.compactMap { $0 < tracks.count ? tracks[$0] : nil }
                    lastAppliedVisibleKey = key
                    visibleRevision &+= 1
                    libraryListUpdated = true
                }
            }
        } else if s.tracks != nil {
            libraryTracks = visibleIndices.compactMap { $0 < tracks.count ? tracks[$0] : nil }
            visibleRevision &+= 1
            libraryListUpdated = true
        }
        if libraryListUpdated {
            let newVisible = Set(libraryTracks.map(\.id))
            pendingRemovedTrackIDs.formIntersection(newVisible)
            if sameVisibleList, !previousDisplayed.isEmpty, !previousSelection.isEmpty {
                let disappeared = Set(previousDisplayed).subtracting(newVisible)
                let visibleSelection = previousSelection.intersection(previousDisplayed)
                if !visibleSelection.isDisjoint(with: disappeared) {
                    librarySelection = nextSelectionAfterRemoving(
                        ordered: previousDisplayed,
                        selection: previousSelection,
                        removing: disappeared
                    )
                }
            }
        }
        if s.tracks != nil {
            let ids = Set(trackIndex.keys)
            if !librarySelection.isSubset(of: ids) { librarySelection.formIntersection(ids) }
            if scope == .discovery, !selection.isSubset(of: ids) { selection.formIntersection(ids) }
        }
        syncDeckToSelection()
        if case let .some(i) = s.inspection, i != inspection { inspection = i }

        let couldWriteBefore = deckCanWrite
        assign(\.status, s.status)
        assign(\.rekordboxRunning, s.rekordboxRunning)
        assign(\.bypassRekordboxCheck, s.bypassRekordboxCheck)
        if !couldWriteBefore && deckCanWrite && hasPendingDeckSaves {
            Task { await self.flushAllPendingDeckAutosaves() }
        } else if !deckCanWrite && !deck.trackId.isEmpty
            && (deckGridEditSeq != deckGridSavedSeq || deckCuesEditSeq != deckCuesSavedSeq)
        {
            deckSaveStatus = .pendingRekordbox
        }
        assign(\.copyReplace, s.copyReplace)
        assign(\.copyLock, s.copyLock)
        assign(\.shop, s.shop)
        var upgradeChanged = false
        if s.offers != offers {
            offers = s.offers
            offersBySrc = Dictionary(grouping: s.offers, by: \.srcId)
            upgradeChanged = true
        }
        if s.shopStates != shopStates {
            shopStates = s.shopStates
            upgradeChanged = true
        }
        answersTrack = s.answers?.trackId
        assign(\.answers, s.answers?.list ?? [])
        if fetch.kind == .running, s.fetch.kind == .done {
            Notifier.shared.post("Download finished", s.fetch.text)
        } else if fetch.kind == .running, s.fetch.kind == .failed {
            Notifier.shared.post("Download failed", s.fetch.text)
        }
        assign(\.fetch, s.fetch)
        if s.downloads != downloads {
            downloads = s.downloads
            upgradeChanged = true
        }
        if s.entries != entries {
            notifySettled(old: entries, new: s.entries)
            entries = s.entries
            entriesBySrc = Dictionary(grouping: s.entries, by: \.srcId)
            upgradeChanged = true
        }
        if upgradeChanged { upgradeRevision &+= 1 }
        unresolvedErrors = s.unresolvedErrors
        workInFlight = s.workInFlight

        receive(s.notices)
        receive(s.confirmations)
        polledOnce = true
    }

    /// Writes only on change: an @Observable property notifies on every set.
    private func assign<T: Equatable>(_ key: ReferenceWritableKeyPath<SessionModel, T>, _ value: T) {
        if self[keyPath: key] != value { self[keyPath: key] = value }
    }

    private func receive(_ new: [Notice]) {
        guard !new.isEmpty else { return }
        var merged = notices
        for n in new {
            if let i = merged.firstIndex(where: { $0.id == n.id }) { merged[i] = n } else { merged.append(n) }
        }
        notices = Array(merged.suffix(50))
        // What was said before the window opened is history, not news.
        // Only surface warnings, errors, and actionable notices (Undo/Review/etc.)
        // as floating toasts; routine confirmations stay quietly in Activity.
        guard polledOnce else { return }
        if let important = new.last(where: { $0.level == .error || $0.level == .warn || $0.step.title != nil }) {
            showToastNotice(important, seconds: important.step.title == nil ? 6 : 8)
        }
    }

    private func showToastNotice(_ notice: Notice, seconds: Int) {
        toast = notice
        scheduleToastDismiss(id: notice.id, seconds: seconds)
    }

    private func scheduleToastDismiss(id: UInt64, seconds: Int) {
        toastTimer?.cancel()
        toastTimer = nil
        guard !toastHovered else { return }
        toastTimer = Task { [weak self] in
            try? await Task.sleep(for: .seconds(seconds))
            guard !Task.isCancelled, let self, !self.toastHovered else { return }
            if self.toast?.id == id { self.toast = nil }
        }
    }

    func setToastHovered(_ hovered: Bool) {
        toastHovered = hovered
        if hovered {
            toastTimer?.cancel()
            toastTimer = nil
        } else if let current = toast {
            let seconds = (current.level == .error || current.step.title != nil) ? 4 : 2
            scheduleToastDismiss(id: current.id, seconds: seconds)
        }
    }

    func dismissToast() {
        toastHovered = false
        toastTimer?.cancel()
        toastTimer = nil
        toast = nil
    }

    private func receive(_ open: [Confirmation]) {
        let before = Set(confirmations.map(\.kind))
        if open != confirmations { confirmations = open }
        if let p = presented, !open.contains(where: { $0.kind == p }) { presented = nil }
        for c in open where !before.contains(c.kind) {
            let asked = requested.removeValue(forKey: c.kind).map { -$0.timeIntervalSinceNow < 120 } ?? false
            if asked, presented == nil {
                presented = c.kind
            } else if !asked {
                Notifier.shared.post(c.waitingLabel, c.title, review: c.kind)
            }
        }
    }

    /// Entries the pipeline just applied or rejected.
    private func notifySettled(old: [QueueEntry], new: [QueueEntry]) {
        let before = Dictionary(uniqueKeysWithValues: old.map { ($0.id, $0.state) })
        for e in new where before[e.id] != nil && before[e.id] != e.state {
            // The core's stored-state labels lead with the state's name.
            let name = e.title.isEmpty ? e.fileName : e.title
            if e.state.hasPrefix("applied") {
                Notifier.shared.post("Better copy applied", name)
            } else if e.state.hasPrefix("rejected") {
                Notifier.shared.post("Better copy rejected", "\(name): \(e.state)")
            }
        }
    }

    /// A notice from the app itself rather than the session.
    private func say(_ text: String, _ level: StatusMessage.Level, showToast: Bool? = nil) {
        localNotices += 1
        let notice = Notice(id: .max - localNotices, level: level, text: text, step: .none)
        notices = Array((notices + [notice]).suffix(50))
        let shouldToast = showToast ?? (level == .error || level == .warn)
        guard shouldToast else { return }
        showToastNotice(notice, seconds: level == .error ? 8 : 5)
    }

    func recordDiscoveryError(_ message: String, showToast: Bool = false) {
        let text = "Discovery: \(message)"
        guard notices.last?.text != text else { return }
        say(text, showToast ? .error : .info, showToast: showToast)
    }

    // MARK: Reading

    func track(_ id: Track.ID?) -> Track? {
        guard let id, let i = trackIndex[id] else { return nil }
        return tracks[i]
    }

    var selectedTracks: [Track] { selection.compactMap(track) }

    var defaultFilter: String {
        guard case let .collection(code) = scope else { return "" }
        return defaultFilter(for: code)
    }

    func defaultFilter(for code: UInt8) -> String {
        defaultFilters[String(code)] ?? ""
    }

    func setDefaultFilter(_ value: String, for code: UInt8, applyToAll: Bool = false) {
        let filter = value.trimmingCharacters(in: .whitespacesAndNewlines)
        let codes = applyToAll ? collections.map(\.code) : [code]
        for code in codes {
            defaultFilters[String(code)] = filter.isEmpty ? nil : filter
        }
        UserDefaults.standard.set(defaultFilters, forKey: "collectionDefaultFilters")
        kick()
    }

    func stepTitle(_ notice: Notice) -> String? {
        notice.step == .undo && undone.contains(notice.id) ? nil : notice.step.title
    }

    func playlist(_ id: String) -> PlaylistNode? {
        func find(_ nodes: [PlaylistNode]) -> PlaylistNode? {
            for n in nodes {
                if n.id == id { return n }
                if let hit = find(n.children ?? []) { return hit }
            }
            return nil
        }
        return find(playlists)
    }

    /// The selected playlist, when the app can edit its tracks.
    var editablePlaylist: PlaylistNode? {
        guard case let .playlist(id) = scope, let node = playlist(id), node.editable else { return nil }
        return node
    }

    var activePlaylistID: String? {
        if case let .playlist(id) = scope { return id }
        return nil
    }

    var sortScopeKey: String {
        switch scope {
        case let .collection(code): "collection:\(code)"
        case let .playlist(id): "playlist:\(id)"
        case .discovery: "discovery:filed"
        }
    }

    private func applyCachedVisible() {
        guard scope != .discovery else { return }
        pendingRemovedTrackIDs = []
        let key = VisibleCacheKey(scope: scope, query: query, filter: defaultFilter)
        guard let cached = visibleCache[key] else { return }
        if cached != visibleIndices || lastAppliedVisibleKey != key {
            visibleIndices = cached
            libraryTracks = cached.compactMap { $0 < tracks.count ? tracks[$0] : nil }
            lastAppliedVisibleKey = key
            visibleRevision &+= 1
        }
    }

    func sortedTableTracks(savedSorts: [SavedSort]) -> [TableTrack] {
        let visible = visibleTracks
        var numbered = [TableTrack]()
        numbered.reserveCapacity(visible.count)
        for (i, t) in visible.enumerated() {
            numbered.append(TableTrack(position: i + 1, track: t))
        }
        if savedSorts.isEmpty || savedSorts == [SavedSort(column: "position", order: .forward)] {
            return numbered
        } else if savedSorts == [SavedSort(column: "position", order: .reverse)] {
            return Array(numbered.reversed())
        } else {
            let comparators = savedSorts.compactMap(\.trackComparator)
            return comparators.isEmpty ? numbered : numbered.sorted(using: comparators)
        }
    }

    private var displayedTrackIDs: [Track.ID] {
        sortedTableTracks(savedSorts: activeSavedSorts).map(\.id)
    }

    private func advanceTrackSelection(removing: Set<Track.ID>) {
        guard !removing.isEmpty else { return }
        selection = nextSelectionAfterRemoving(
            ordered: displayedTrackIDs,
            selection: selection,
            removing: removing,
            pendingRemoved: pendingRemovedTrackIDs
        )
        pendingRemovedTrackIDs.formUnion(removing)
    }

    var activeSavedSorts: [SavedSort] {
        get {
            if let saved = savedSorts[sortScopeKey], !saved.isEmpty { return saved }
            return activePlaylistID != nil ? [SavedSort(column: "position", order: .forward)] : []
        }
        set {
            if newValue.isEmpty
                || (activePlaylistID != nil && newValue == [SavedSort(column: "position", order: .forward)])
            {
                savedSorts.removeValue(forKey: sortScopeKey)
            } else {
                savedSorts[sortScopeKey] = newValue
            }
            if let data = try? JSONEncoder().encode(savedSorts) {
                UserDefaults.standard.set(data, forKey: "tableSortOrders")
            }
        }
    }

    /// Moves act on the playlist's own order, so the table must show all of it, unsorted.
    var canReorder: Bool { editablePlaylist != nil && query.isEmpty && !tableSorted && !selection.isEmpty }

    var presentedConfirmation: Confirmation? {
        confirmations.first { $0.kind == presented }
    }

    /// Open confirmations not on screen.
    var waiting: [Confirmation] {
        confirmations.filter { $0.kind != presented }
    }

    var busy: Bool {
        shop.busy || analyze.busy || coverStatus.busy || !downloads.isEmpty || entries.contains(where: \.inFlight)
            || discovery.state?.cart_busy == true
    }

    // MARK: PhaseIt & Beat Grid Deck

    var deckTrack: Track? {
        deck.trackId.isEmpty ? nil : track(deck.trackId)
    }

    var deckCues: [CueMark] {
        guard !deck.trackId.isEmpty else { return [] }
        return deckWorkingCues.map(\.asCueMark)
    }

    var deckCanWrite: Bool {
        !rekordboxRunning || bypassRekordboxCheck
    }

    var hasPendingDeckSaves: Bool {
        if !deck.trackId.isEmpty && (deckGridEditSeq != deckGridSavedSeq || deckCuesEditSeq != deckCuesSavedSeq) {
            return true
        }
        return deckHistory.values.contains { $0.hasPendingSave }
    }

    /// Beats currently displayed on the waveform & fed to the metronome.
    var activeDeckBeats: [DecodedBeat] {
        if deckHasComparison && deckCompareMode == .original {
            return deckBaselineBeats
        }
        return deckWorkingBeats
    }

    var activeDeckAnchors: [Double] {
        if deckHasComparison && deckCompareMode == .original {
            return []
        }
        return deckWorkingAnchors
    }

    var deckHasComparison: Bool {
        !deckBaselineBeats.isEmpty && deckWorkingBeats != deckBaselineBeats
    }

    /// Instantaneous BPM at the current playhead (follows dynamic/piecewise grids).
    var deckLiveBpm: Double? {
        let beats = activeDeckBeats
        guard !beats.isEmpty else { return deckTrack?.bpm.map { Double($0) / 100.0 } }
        let t = audioDeck.playheadSec
        var lo = 0
        var hi = beats.count - 1
        while lo < hi {
            let mid = (lo + hi + 1) / 2
            if beats[mid].timeSec <= t { lo = mid } else { hi = mid - 1 }
        }
        return beats[lo].bpm
    }

    private func applyDeckSnapshot(_ snap: DeckSnapshot) {
        let newTrack = snap.generation != lastDeckGeneration
        deck = snap
        assign(\.deckHasAudio, !snap.audioPath.isEmpty)
        assign(\.deckPhaseItBusy, snap.phaseItBusy)

        if newTrack {
            lastDeckGeneration = snap.generation
            lastStagedGrid = snap.stagedGrid
            if let history = deckHistory[snap.trackId] {
                deckBaselineBeats = history.baselineBeats
                deckWorkingBeats = history.workingBeats
                deckWorkingAnchors = history.workingAnchors
                deckWorkingCues = history.workingCues
                deckDominantMeter = history.dominantMeter
                deckRegime = history.regime
                deckHasPhaseItResult = history.hasPhaseItResult
                deckUndoStack = history.undoStack
                deckRedoStack = history.redoStack
                deckGridEditSeq = history.gridEditSeq
                deckGridSavedSeq = history.gridSavedSeq
                deckCuesEditSeq = history.cuesEditSeq
                deckCuesSavedSeq = history.cuesSavedSeq
                deckCanUndo = !deckUndoStack.isEmpty
                deckCanRedo = !deckRedoStack.isEmpty
                if history.hasPendingSave {
                    deckSaveStatus = deckCanWrite ? .saving : .pendingRekordbox
                    if deckCanWrite {
                        let tid = snap.trackId
                        Task { await self.flushDeckAutosave(for: tid) }
                    }
                } else if history.gridSavedSeq > 0 || history.cuesSavedSeq > 0 {
                    deckSaveStatus = .saved
                } else {
                    deckSaveStatus = .idle
                }
            } else {
                deckBaselineBeats = snap.existingBeats
                deckWorkingBeats = snap.existingBeats
                deckWorkingAnchors = []
                deckWorkingCues = snap.existingCues
                deckDominantMeter = 4
                deckRegime = snap.existingBeats.isEmpty ? "" : inferRegime(snap.existingBeats)
                deckHasPhaseItResult = false
                deckGridEditSeq = 0
                deckGridSavedSeq = 0
                deckCuesEditSeq = 0
                deckCuesSavedSeq = 0
                deckUndoStack.removeAll()
                deckRedoStack.removeAll()
                deckCanUndo = false
                deckCanRedo = false
                deckSaveStatus = .idle
            }
            deckCompareMode = .edited
            audioDeck.load(path: snap.audioPath.isEmpty ? nil : snap.audioPath, durationHint: snap.durationSec)
            restoreDeckPositionIfReady(for: snap)
            syncAudioDeckBeats()
            maybeResumeDeckPlayback(for: snap)
            return
        }

        // Waveform & existing PQTZ finished loading for current generation
        if !snap.loading && deckBaselineBeats.isEmpty && !snap.existingBeats.isEmpty {
            deckBaselineBeats = snap.existingBeats
            if deckWorkingBeats.isEmpty && deckGridEditSeq == 0 && snap.stagedGrid == nil {
                deckWorkingBeats = snap.existingBeats
                deckRegime = inferRegime(snap.existingBeats)
            }
            audioDeck.load(path: snap.audioPath.isEmpty ? nil : snap.audioPath, durationHint: snap.durationSec)
            restoreDeckPositionIfReady(for: snap)
            syncAudioDeckBeats()
            maybeResumeDeckPlayback(for: snap)
        } else if !snap.loading && !snap.audioPath.isEmpty && audioDeck.loadedPath != snap.audioPath {
            audioDeck.load(path: snap.audioPath, durationHint: snap.durationSec)
            restoreDeckPositionIfReady(for: snap)
            syncAudioDeckBeats()
            maybeResumeDeckPlayback(for: snap)
        } else if !snap.loading && snap.audioPath.isEmpty && snap.trackId == deckRequestedTrackId {
            deckAutoPlayOnLoad = false
        }

        // Fresh PhaseIt analysis arrived for the deck — apply & auto-save while keeping undo!
        if snap.stagedGrid == nil {
            lastStagedGrid = nil
        } else if let staged = snap.stagedGrid, staged != lastStagedGrid {
            lastStagedGrid = staged
            pushDeckUndo()
            deckWorkingBeats = staged.beats
            deckWorkingAnchors = staged.anchorsSec
            deckDominantMeter = staged.dominantMeter
            deckRegime = staged.regime
            deckHasPhaseItResult = true
            deckCompareMode = .edited
            syncAudioDeckBeats()
            markDeckEdited(grid: true, cues: false)
        }
    }

    private func inferRegime(_ beats: [DecodedBeat]) -> String {
        guard beats.count >= 2 else { return "" }
        let first = beats[0].tempoX100
        let constant = beats.allSatisfy { abs(Int($0.tempoX100) - Int(first)) <= 5 }
        return constant ? "constant" : "elastic"
    }

    private func currentDeckGridState() -> DeckGridState {
        DeckGridState(
            beats: deckWorkingBeats,
            anchorsSec: deckWorkingAnchors,
            dominantMeter: deckDominantMeter,
            regime: deckRegime,
            cues: deckWorkingCues
        )
    }

    private func pushDeckUndo() {
        deckUndoStack.append(currentDeckGridState())
        if deckUndoStack.count > 60 { deckUndoStack.removeFirst() }
        deckRedoStack.removeAll()
        deckCanUndo = !deckUndoStack.isEmpty
        deckCanRedo = false
    }

    private func syncAudioDeckBeats() {
        audioDeck.updateBeats(activeDeckBeats)
    }

    private func stashCurrentDeckHistory() {
        guard !deck.trackId.isEmpty else { return }
        let tid = deck.trackId
        // Retain each track's playhead & CDJ cue point when switching tracks.
        if !deck.audioPath.isEmpty, audioDeck.loadedPath == deck.audioPath {
            let pos = audioDeck.interpolatedPlayheadSec()
            deckPositions[tid] = (playhead: pos, cue: audioDeck.cueSec)
        }
        let hasHistory =
            !deckUndoStack.isEmpty || !deckRedoStack.isEmpty
            || deckGridEditSeq > 0 || deckCuesEditSeq > 0 || deckHasPhaseItResult
        let pending = deckGridEditSeq != deckGridSavedSeq || deckCuesEditSeq != deckCuesSavedSeq
        if hasHistory {
            deckHistory[tid] = DeckTrackHistory(
                baselineBeats: deckBaselineBeats,
                workingBeats: deckWorkingBeats,
                workingAnchors: deckWorkingAnchors,
                workingCues: deckWorkingCues,
                dominantMeter: deckDominantMeter,
                regime: deckRegime,
                hasPhaseItResult: deckHasPhaseItResult,
                undoStack: deckUndoStack,
                redoStack: deckRedoStack,
                gridEditSeq: deckGridEditSeq,
                gridSavedSeq: deckGridSavedSeq,
                cuesEditSeq: deckCuesEditSeq,
                cuesSavedSeq: deckCuesSavedSeq
            )
        } else {
            deckHistory.removeValue(forKey: tid)
        }
        deckAutosaveTask?.cancel()
        deckAutosaveTask = nil
        if pending && deckCanWrite {
            Task { await self.flushDeckAutosave(for: tid) }
        }
    }

    private func restoreDeckPositionIfReady(for snap: DeckSnapshot) {
        guard deckPositionRestoredGeneration != snap.generation,
            !snap.audioPath.isEmpty,
            audioDeck.loadedPath == snap.audioPath
        else { return }
        deckPositionRestoredGeneration = snap.generation
        if let saved = deckPositions[snap.trackId] {
            audioDeck.setCue(at: saved.cue)
            audioDeck.seek(to: saved.playhead)
        }
    }

    private func maybeResumeDeckPlayback(for snap: DeckSnapshot) {
        guard deckAutoPlayOnLoad,
            deckShown,
            snap.trackId == deckRequestedTrackId,
            !snap.audioPath.isEmpty,
            audioDeck.loadedPath == snap.audioPath
        else { return }
        deckAutoPlayOnLoad = false
        audioDeck.play()
    }

    private func loadTrackInDeck(_ id: Track.ID) {
        if deckRequestedTrackId == id && (deck.trackId == id || deck.loading) { return }
        stashCurrentDeckHistory()
        // Keep playing across track switches (including rapid arrow-key stepping).
        deckAutoPlayOnLoad = audioDeck.isPlaying || deckAutoPlayOnLoad
        deckRequestedTrackId = id
        audioDeck.stop()
        send { $0.deck_load(id) }
    }

    private func syncDeckToSelection() {
        guard deckShown, scope != .discovery else { return }
        guard librarySelection.count == 1, let id = librarySelection.first else { return }
        loadTrackInDeck(id)
    }

    func openInDeck(_ id: Track.ID) {
        if selection != [id] { selection = [id] }
        deckShown = true
        loadTrackInDeck(id)
    }

    func toggleDeck() {
        if deckShown {
            closeDeck()
        } else {
            deckShown = true
            if let first = selection.first ?? visibleTracks.first?.id {
                loadTrackInDeck(first)
            }
        }
    }

    func closeDeck() {
        stashCurrentDeckHistory()
        deckAutoPlayOnLoad = false
        audioDeck.pause()
        deckShown = false
    }

    func toggleDeckTrackLock() {
        guard let track = deckTrack else { return }
        setTracksLocked([track.id], locked: !track.locked)
    }

    func analyzeInDeck(mode: PhaseItMode? = nil) {
        guard !deck.trackId.isEmpty else { return }
        let id = deck.trackId
        let code = mode?.rawValue ?? 255
        send { _ = $0.deck_analyze(id, code) }
    }

    func applyDeckEdit(_ op: [String: Any]) {
        guard let core, !deckWorkingBeats.isEmpty else { return }
        let targetTrackId = deck.trackId
        let encoder = JSONEncoder()
        guard let beatsData = try? encoder.encode(deckWorkingBeats),
            let beatsJson = String(data: beatsData, encoding: .utf8),
            let anchorsData = try? encoder.encode(deckWorkingAnchors),
            let anchorsJson = String(data: anchorsData, encoding: .utf8),
            let opData = try? JSONSerialization.data(withJSONObject: op),
            let opJson = String(data: opData, encoding: .utf8)
        else { return }

        struct EditOut: Decodable {
            let beats: [DecodedBeat]
            let anchors: [Double]
        }

        Task {
            let result = await core.run { $0.deck_apply_edit(beatsJson, anchorsJson, opJson).toString() }
            guard deck.trackId == targetTrackId,
                !result.isEmpty,
                let data = result.data(using: .utf8),
                let parsed = try? JSONDecoder().decode(EditOut.self, from: data)
            else { return }
            pushDeckUndo()
            deckWorkingBeats = parsed.beats
            deckWorkingAnchors = parsed.anchors
            deckRegime = inferRegime(parsed.beats)
            deckCompareMode = .edited
            syncAudioDeckBeats()
            markDeckEdited(grid: true, cues: false)
        }
    }

    // MARK: - Cue Point Editing (Hot Cues A–H & Memory Cues)

    func quantizedPlayheadMs() -> Int64 {
        let rawSec = audioDeck.interpolatedPlayheadSec()
        if deckQuantize, !activeDeckBeats.isEmpty {
            let nearest = activeDeckBeats.min { abs($0.timeSec - rawSec) < abs($1.timeSec - rawSec) }
            if let nearest {
                return max(0, Int64((nearest.timeSec * 1000.0).rounded()))
            }
        }
        return max(0, Int64((rawSec * 1000.0).rounded()))
    }

    func hotCue(slot: Int64) -> EditableCue? {
        let kind = CueMark.hotCueKind(forSlot: slot)
        guard kind != 0 else { return nil }
        return deckWorkingCues.first { $0.kind == kind }
    }

    var memoryCues: [EditableCue] {
        deckWorkingCues.filter { $0.kind == 0 }.sorted { $0.inMsec < $1.inMsec }
    }

    /// Pioneer CDJ Hot Cue pad press: jumps & plays if set, or stores a new Hot Cue here if empty.
    func pressHotCue(slot: Int64) {
        if let existing = hotCue(slot: slot) {
            audioDeck.jumpAndPlay(to: existing.timeSec)
        } else {
            setHotCue(slot: slot)
        }
    }

    func setHotCue(slot: Int64, atMs: Int64? = nil) {
        let kind = CueMark.hotCueKind(forSlot: slot)
        guard !deck.trackId.isEmpty, kind != 0 else { return }
        let ms = atMs ?? quantizedPlayheadMs()
        pushDeckUndo()
        deckWorkingCues.removeAll { $0.kind == kind }
        deckWorkingCues.append(EditableCue(kind: kind, inMsec: ms, outMsec: nil, color: nil, comment: nil))
        deckWorkingCues.sort { ($0.inMsec, $0.kind) < ($1.inMsec, $1.kind) }
        markDeckEdited(grid: false, cues: true)
    }

    func deleteHotCue(slot: Int64) {
        let kind = CueMark.hotCueKind(forSlot: slot)
        guard kind != 0, deckWorkingCues.contains(where: { $0.kind == kind }) else { return }
        pushDeckUndo()
        deckWorkingCues.removeAll { $0.kind == kind }
        markDeckEdited(grid: false, cues: true)
    }

    func addMemoryCue(atMs: Int64? = nil) {
        guard !deck.trackId.isEmpty else { return }
        let ms = atMs ?? quantizedPlayheadMs()
        if deckWorkingCues.contains(where: { $0.kind == 0 && abs($0.inMsec - ms) < 15 }) {
            say("A memory cue is already set here.", .info)
            return
        }
        pushDeckUndo()
        deckWorkingCues.append(EditableCue(kind: 0, inMsec: ms, outMsec: nil, color: nil, comment: nil))
        deckWorkingCues.sort { ($0.inMsec, $0.kind) < ($1.inMsec, $1.kind) }
        markDeckEdited(grid: false, cues: true)
    }

    func deleteCue(_ cue: EditableCue) {
        guard let idx = deckWorkingCues.firstIndex(of: cue) else { return }
        pushDeckUndo()
        deckWorkingCues.remove(at: idx)
        markDeckEdited(grid: false, cues: true)
    }

    func deleteMemoryCueNearPlayhead() {
        let curMs = Int64((audioDeck.interpolatedPlayheadSec() * 1000.0).rounded())
        guard let nearest = memoryCues.min(by: { abs($0.inMsec - curMs) < abs($1.inMsec - curMs) }),
            abs(nearest.inMsec - curMs) <= 250
        else { return }
        deleteCue(nearest)
    }

    var hasMemoryCueNearPlayhead: Bool {
        let curMs = Int64((audioDeck.playheadSec * 1000.0).rounded())
        return memoryCues.contains { abs($0.inMsec - curMs) <= 250 }
    }

    /// Pioneer CDJ `MEMORY CALL ◀ / ▶`: jump to previous or next Memory Cue.
    func callMemoryCue(direction: Int) {
        let mems = memoryCues
        guard !mems.isEmpty else { return }
        let curMs = Int64((audioDeck.interpolatedPlayheadSec() * 1000.0).rounded())
        let target: EditableCue?
        if direction < 0 {
            target = mems.last { $0.inMsec < curMs - 60 } ?? mems.first
        } else {
            target = mems.first { $0.inMsec > curMs + 60 } ?? mems.last
        }
        if let target {
            audioDeck.seek(to: target.timeSec)
            audioDeck.setCue(at: target.timeSec)
        }
    }

    /// Jump playhead backward or forward by `delta` beats (e.g. -1, +1, -8, +8).
    /// Snaps to exact beat markers when paused with Quantize enabled; preserves
    /// fractional groove phase while playing.
    func jumpBeats(_ delta: Int) {
        guard !deck.audioPath.isEmpty, delta != 0 else { return }
        let curSec = audioDeck.interpolatedPlayheadSec()
        let maxSec = max(audioDeck.durationSec, 0)
        let beats = activeDeckBeats
        let targetSec: Double
        if beats.count < 2 {
            let trackBpm = track(deck.trackId)?.bpm.map { Double($0) / 100.0 }
            let bpm = trackBpm.flatMap { (30.0...300.0).contains($0) ? $0 : nil } ?? 120.0
            targetSec = max(0, min(maxSec, curSec + Double(delta) * (60.0 / bpm)))
        } else {
            let n = beats.count
            let firstPeriod = max(0.1, beats[1].timeSec - beats[0].timeSec)
            let lastPeriod = max(0.1, beats[n - 1].timeSec - beats[n - 2].timeSec)
            let curPos: Double
            if curSec <= beats[0].timeSec {
                curPos = (curSec - beats[0].timeSec) / firstPeriod
            } else if curSec >= beats[n - 1].timeSec {
                curPos = Double(n - 1) + (curSec - beats[n - 1].timeSec) / lastPeriod
            } else {
                var lo = 0
                var hi = n
                while lo < hi {
                    let mid = (lo + hi) / 2
                    if beats[mid].timeSec <= curSec { lo = mid + 1 } else { hi = mid }
                }
                let i = min(max(0, lo - 1), n - 2)
                let span = max(0.05, beats[i + 1].timeSec - beats[i].timeSec)
                curPos = Double(i) + (curSec - beats[i].timeSec) / span
            }
            let snap = !audioDeck.isPlaying && deckQuantize
            let targetPos = (snap ? curPos.rounded() : curPos) + Double(delta)
            let raw: Double
            if targetPos <= 0 {
                raw = beats[0].timeSec + targetPos * firstPeriod
            } else if targetPos >= Double(n - 1) {
                raw = beats[n - 1].timeSec + (targetPos - Double(n - 1)) * lastPeriod
            } else {
                let i = min(max(0, Int(floor(targetPos))), n - 2)
                let frac = targetPos - Double(i)
                raw = beats[i].timeSec + frac * (beats[i + 1].timeSec - beats[i].timeSec)
            }
            targetSec = max(0, min(maxSec, raw))
        }
        audioDeck.seek(to: targetSec)
    }

    func jumpToCueInDeck(trackId: Track.ID, sec: Double, play: Bool = false) {
        if !deckShown || deck.trackId != trackId {
            deckPositions[trackId] = (playhead: sec, cue: sec)
            openInDeck(trackId)
        } else {
            if play {
                audioDeck.jumpAndPlay(to: sec)
            } else {
                audioDeck.seek(to: sec)
                audioDeck.setCue(at: sec)
            }
        }
    }

    func undoDeckEdit() {
        guard let prev = deckUndoStack.popLast() else { return }
        let beatsChanged = prev.beats != deckWorkingBeats
        let cuesChanged = prev.cues != deckWorkingCues
        deckRedoStack.append(currentDeckGridState())
        deckWorkingBeats = prev.beats
        deckWorkingAnchors = prev.anchorsSec
        deckWorkingCues = prev.cues
        deckDominantMeter = prev.dominantMeter
        deckRegime = prev.regime
        deckCompareMode = .edited
        deckCanUndo = !deckUndoStack.isEmpty
        deckCanRedo = !deckRedoStack.isEmpty
        syncAudioDeckBeats()
        if beatsChanged || cuesChanged {
            markDeckEdited(grid: beatsChanged, cues: cuesChanged)
        }
    }

    func redoDeckEdit() {
        guard let next = deckRedoStack.popLast() else { return }
        let beatsChanged = next.beats != deckWorkingBeats
        let cuesChanged = next.cues != deckWorkingCues
        deckUndoStack.append(currentDeckGridState())
        deckWorkingBeats = next.beats
        deckWorkingAnchors = next.anchorsSec
        deckWorkingCues = next.cues
        deckDominantMeter = next.dominantMeter
        deckRegime = next.regime
        deckCompareMode = .edited
        deckCanUndo = !deckUndoStack.isEmpty
        deckCanRedo = !deckRedoStack.isEmpty
        syncAudioDeckBeats()
        if beatsChanged || cuesChanged {
            markDeckEdited(grid: beatsChanged, cues: cuesChanged)
        }
    }

    // MARK: - Deck Auto-Save Engine

    private func markDeckEdited(grid: Bool, cues: Bool) {
        guard !deck.trackId.isEmpty else { return }
        if grid { deckGridEditSeq &+= 1 }
        if cues { deckCuesEditSeq &+= 1 }
        scheduleDeckAutosave()
    }

    private func scheduleDeckAutosave() {
        guard !deck.trackId.isEmpty else { return }
        deckAutosaveTask?.cancel()
        deckAutosaveTask = nil

        guard deckCanWrite else {
            deckSaveStatus = .pendingRekordbox
            return
        }

        let targetTrackId = deck.trackId
        deckSaveStatus = .saving
        deckAutosaveTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled, let self else { return }
            await self.flushDeckAutosave(for: targetTrackId)
        }
    }

    /// Retry saving the active track (e.g. after a transient error).
    func retryDeckSave() {
        guard !deck.trackId.isEmpty, deckCanWrite else { return }
        let tid = deck.trackId
        Task { await self.flushDeckAutosave(for: tid) }
    }

    /// Flush all pending autosaves across the active track and background tracks
    /// (called on Rekordbox quit, reload, or app termination).
    func flushAllPendingDeckAutosaves() async {
        deckAutosaveTask?.cancel()
        deckAutosaveTask = nil
        var ids: [Track.ID] = []
        if !deck.trackId.isEmpty && (deckGridEditSeq != deckGridSavedSeq || deckCuesEditSeq != deckCuesSavedSeq) {
            ids.append(deck.trackId)
        }
        for (tid, h) in deckHistory where h.hasPendingSave && !ids.contains(tid) {
            ids.append(tid)
        }
        for tid in ids {
            await flushDeckAutosave(for: tid)
        }
    }

    private func pendingPayload(for trackId: Track.ID) -> (
        beats: [DecodedBeat]?,
        gridSeq: UInt64,
        cues: [EditableCue]?,
        cuesSeq: UInt64
    )? {
        if deck.trackId == trackId {
            let needGrid = deckGridEditSeq != deckGridSavedSeq && !deckWorkingBeats.isEmpty
            let needCues = deckCuesEditSeq != deckCuesSavedSeq
            guard needGrid || needCues else { return nil }
            return (
                beats: needGrid ? deckWorkingBeats : nil,
                gridSeq: deckGridEditSeq,
                cues: needCues ? deckWorkingCues : nil,
                cuesSeq: deckCuesEditSeq
            )
        } else if let h = deckHistory[trackId] {
            let needGrid = h.gridEditSeq != h.gridSavedSeq && !h.workingBeats.isEmpty
            let needCues = h.cuesEditSeq != h.cuesSavedSeq
            guard needGrid || needCues else { return nil }
            return (
                beats: needGrid ? h.workingBeats : nil,
                gridSeq: h.gridEditSeq,
                cues: needCues ? h.workingCues : nil,
                cuesSeq: h.cuesEditSeq
            )
        }
        return nil
    }

    private func markSavedSeq(for trackId: Track.ID, gridSeq: UInt64?, cuesSeq: UInt64?) {
        if deck.trackId == trackId {
            if let g = gridSeq { deckGridSavedSeq = max(deckGridSavedSeq, g) }
            if let c = cuesSeq { deckCuesSavedSeq = max(deckCuesSavedSeq, c) }
        }
        if var h = deckHistory[trackId] {
            if let g = gridSeq { h.gridSavedSeq = max(h.gridSavedSeq, g) }
            if let c = cuesSeq { h.cuesSavedSeq = max(h.cuesSavedSeq, c) }
            deckHistory[trackId] = h
        }
    }

    private func flushDeckAutosave(for trackId: Track.ID) async {
        guard let core, !trackId.isEmpty else { return }
        guard deckCanWrite else {
            if deck.trackId == trackId { deckSaveStatus = .pendingRekordbox }
            return
        }
        // Serialized per-track: if already flushing, the active loop will pick up newer edits.
        guard !deckFlushingTracks.contains(trackId) else { return }
        deckFlushingTracks.insert(trackId)
        defer { deckFlushingTracks.remove(trackId) }

        while deckCanWrite, let payload = pendingPayload(for: trackId) {
            if deck.trackId == trackId { deckSaveStatus = .saving }

            var failed = false
            if let beats = payload.beats,
                let data = try? JSONEncoder().encode(beats),
                let beatsJson = String(data: data, encoding: .utf8)
            {
                let ok = await core.run { $0.deck_save_grid(trackId, beatsJson, -1) }
                if ok {
                    markSavedSeq(for: trackId, gridSeq: payload.gridSeq, cuesSeq: nil)
                } else {
                    failed = true
                }
            }
            if !failed,
                let cues = payload.cues,
                let data = try? JSONEncoder().encode(cues),
                let cuesJson = String(data: data, encoding: .utf8)
            {
                let ok = await core.run { $0.deck_save_cues(trackId, cuesJson) }
                if ok {
                    markSavedSeq(for: trackId, gridSeq: nil, cuesSeq: payload.cuesSeq)
                } else {
                    failed = true
                }
            }

            kick()

            if failed {
                if deck.trackId == trackId {
                    deckSaveStatus = deckCanWrite ? .failed : .pendingRekordbox
                }
                return
            }
        }

        if deck.trackId == trackId {
            if pendingPayload(for: trackId) == nil {
                deckSaveStatus = .saved
            } else if !deckCanWrite {
                deckSaveStatus = .pendingRekordbox
            }
        }
    }

    func analyzeTracks(
        _ ids: Set<Track.ID>,
        mode: PhaseItMode? = nil,
        lock: Bool? = nil,
        includeLocked: Bool? = nil
    ) {
        let csv = ids.sorted().joined(separator: ",")
        guard !csv.isEmpty else { return }
        let modeCode = mode?.rawValue ?? 255
        let lockCode: Int8 = lock.map { $0 ? 1 : 0 } ?? -1
        let inclCode: Int8 = includeLocked.map { $0 ? 1 : 0 } ?? -1
        ask(.analyze)
        send { _ = $0.start_analyze_tracks(csv, modeCode, lockCode, inclCode) }
    }

    func downloadPhaseItModel() {
        send { _ = $0.download_phaseit_model() }
    }

    func setTracksLocked(_ ids: Set<Track.ID>, locked: Bool) {
        let csv = ids.sorted().joined(separator: ",")
        guard !csv.isEmpty else { return }
        send { _ = $0.set_tracks_locked(csv, locked) }
    }

    // MARK: Cover Art Fetch & Visual Review

    func fetchCovers(for ids: Set<Track.ID>, includeExisting: Bool = false) {
        let csv = ids.sorted().joined(separator: ",")
        guard !csv.isEmpty else { return }
        send { _ = $0.start_cover_search(csv, includeExisting) }
    }

    func fetchMissingCovers() {
        send { _ = $0.start_cover_search("", false) }
    }

    func applyCoverSelections(_ selections: [CoverSelectionInput]) {
        guard let data = try? JSONEncoder().encode(selections),
            let json = String(data: data, encoding: .utf8)
        else { return }
        coverReviewPresented = false
        guard let core else { return }
        Task {
            let ok = await core.run { $0.apply_cover_selections(json) }
            if ok { Artwork.invalidateAll() }
            kick()
        }
    }

    func cancelCoverReview() {
        coverReviewPresented = false
        send { $0.cancel_cover_review() }
    }

    var copiedArtworkTrack: Track? {
        guard let id = copiedArtworkTrackId, let t = track(id), t.artworkPath != nil else { return nil }
        return t
    }

    func rememberCoverArtSource(_ id: Track.ID) {
        guard let t = track(id), t.artworkPath != nil else { return }
        copiedArtworkTrackId = id
        say("Copied cover art from “\(t.displayTitle)”.", .info)
    }

    func copyCoverArt(from src: Track.ID, to dsts: some Sequence<Track.ID>) {
        let targets = Array(Set(dsts.filter { $0 != src })).sorted()
        guard let core, !targets.isEmpty else { return }
        let csv = targets.joined(separator: ",")
        coverCopyBusy = true
        Task {
            let ok = await core.run { $0.copy_cover_art(src, csv) }
            coverCopyBusy = false
            if ok {
                Artwork.invalidateAll()
            }
            kick()
        }
    }

    func offers(for id: Track.ID) -> [Offer] { offersBySrc[id] ?? [] }

    func answers(for id: Track.ID) -> [BackendAnswer] { answersTrack == id ? answers : [] }

    func entries(for id: Track.ID) -> [QueueEntry] { entriesBySrc[id] ?? [] }

    func upgrade(for id: Track.ID) -> Upgrade? {
        if let e = entriesBySrc[id]?.max(by: { $0.id < $1.id }) { return .entry(e) }
        let found = offersBySrc[id] ?? []
        if found.contains(where: { $0.fetch == .running || $0.fetch == .queued }) { return .downloading }
        switch shopStates[id] {
        case .some(-1): return .searching
        case .some(0): return .notFound
        default: break
        }
        if let best = found.first { return .found(best, count: found.count) }
        return nil
    }

    // MARK: Actions

    /// Copies preferences saved under the app's former bundle ID, once.
    private static func adoptPreferences(from old: String, into defaults: UserDefaults) {
        let keys = ["autoAdvance", "replaceCues", "lockAfterCopy"]
        guard keys.allSatisfy({ defaults.object(forKey: $0) == nil }),
            let previous = UserDefaults(suiteName: old)
        else { return }
        for key in keys {
            if let value = previous.object(forKey: key) { defaults.set(value, forKey: key) }
        }
    }

    private func send(_ body: @escaping @Sendable (CoreSession) -> Void) {
        guard let core else { return }
        Task {
            await core.run(body)
            kick()
        }
    }

    private func ask(_ kind: Confirmation.Kind) {
        requested[kind] = Date()
    }

    func reload() {
        Task {
            if deckCanWrite && hasPendingDeckSaves {
                await flushAllPendingDeckAutosaves()
            }
            deckHistory = deckHistory.filter { $0.value.hasPendingSave }
            send { $0.reload_rows() }
        }
    }

    func deleteTracks(_ tracks: [Track], withAudio: Bool) {
        guard !tracks.isEmpty else { return }
        advanceTrackSelection(removing: Set(tracks.map(\.id)))
        let keys = tracks.map { "\($0.id):\($0.uuid)" }.joined(separator: ",")
        send { core in
            let paths = core.delete_tracks(keys, withAudio)
            var moved: UInt32 = 0
            var failures: [String] = []
            for path in paths {
                let url = URL(fileURLWithPath: path.as_str().toString())
                do {
                    let values = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
                    guard values.isRegularFile == true, values.isSymbolicLink == false else {
                        failures.append("\(url.lastPathComponent) is no longer a regular file.")
                        continue
                    }
                    try FileManager.default.trashItem(at: url, resultingItemURL: nil)
                    moved += 1
                } catch {
                    failures.append("\(url.lastPathComponent) — \(error.localizedDescription)")
                }
            }
            core.report_trash_result(moved, UInt32(failures.count), failures.first ?? "")
        }
    }

    func findBetterCopies(_ ids: Set<Track.ID>) {
        searched.formUnion(ids)
        if ids.count > 1 { lastBasket = ids }
        let csv = ids.sorted().joined(separator: ",")
        let one = ids.count == 1 ? ids.first : nil
        send { core in
            if let one { _ = core.shop_track(one) } else { _ = core.shop_basket(csv) }
        }
    }

    func research(_ id: Track.ID) {
        searched.insert(id)
        send { _ = $0.research(id) }
    }

    func download(_ offer: Offer) {
        send { _ = $0.start_fetch(offer.srcId, offer.itemRef, "") }
    }

    func cancelDownload(_ itemRef: String) {
        send { _ = $0.cancel_fetch(itemRef) }
    }

    func openPage(_ offer: Offer) {
        send { $0.open_offer(offer.srcId, offer.itemRef) }
    }

    enum CopyPart { case title, artist, both }

    /// One line per track, in title order.
    func copyText(_ ids: some Sequence<Track.ID>, _ part: CopyPart) -> String? {
        let lines = ids.compactMap { track($0) }.sorted { $0.title < $1.title }.map { t in
            switch part {
            case .title: t.title
            case .artist: t.artist
            case .both: t.artist.isEmpty ? t.title : "\(t.artist) - \(t.title)"
            }
        }
        return lines.isEmpty ? nil : lines.joined(separator: "\n")
    }

    func copy(_ ids: some Sequence<Track.ID>, _ part: CopyPart) {
        guard let text = copyText(ids, part) else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }

    /// Ask to copy `src`'s analysis onto `dsts`.
    func reviewTransfer(from src: Track.ID, to dsts: some Sequence<Track.ID>) {
        let csv = dsts.filter { $0 != src }.sorted().joined(separator: ",")
        guard !csv.isEmpty else { return }
        ask(.transfer)
        send { $0.build_pending(src, csv) }
    }

    func importDownloads() {
        ask(.importRows)
        send { $0.start_import() }
    }

    func importLocalFiles(_ urls: [URL], into playlistID: String? = nil) {
        let paths = urls.filter(\.isFileURL).map(\.path)
        guard !paths.isEmpty,
            let data = try? JSONEncoder().encode(paths),
            let json = String(data: data, encoding: .utf8)
        else { return }
        let targetPlaylist = playlistID ?? editablePlaylist?.id ?? ""
        ask(.importRows)
        send { $0.import_local_files(json, targetPlaylist) }
    }

    func relocateTrack(_ id: Track.ID, to url: URL) {
        guard url.isFileURL else { return }
        ask(.relocate)
        send { $0.relocate_track(id, url.path) }
    }

    func autoRelocate(_ ids: some Sequence<Track.ID>, in folder: URL) {
        guard folder.isFileURL else { return }
        let csv = ids.sorted().joined(separator: ",")
        ask(.relocate)
        send { $0.auto_relocate(csv, folder.path) }
    }

    func checkDownloads() {
        send { $0.start_apply() }
    }

    func retry(_ id: QueueEntry.ID) {
        send { $0.retry_entry(id) }
    }

    func forget(_ id: QueueEntry.ID) {
        send { $0.forget_entry(id) }
    }

    func force(_ id: QueueEntry.ID) {
        ask(.forceApply)
        send { $0.start_force(id) }
    }

    func clearQueue() {
        ask(.clearQueue)
        send { $0.start_clear_queue() }
    }

    func perform(_ notice: Notice) {
        switch notice.step {
        case .nextBasketBatch: return findBetterCopies(lastBasket)
        case .allowWrites: return confirmBypassRekordboxCheck(self)
        case .undo: return undo(notice.id)
        default: break
        }
        guard let core else { return }
        let id = notice.id
        if notice.step == .importDownloads { ask(.importRows) }
        Task {
            let review = await core.run { $0.perform_notice(id) }
            if let kind = Confirmation.Kind(rawValue: review) { presented = kind }
            kick()
        }
    }

    func present(_ kind: Confirmation.Kind) {
        presented = kind
        activityShown = false
    }

    func accept(_ kind: Confirmation.Kind) {
        if kind == .analyze || kind == .transfer {
            deckHistory = deckHistory.filter { $0.value.hasPendingSave }
        }
        let code = kind.rawValue
        send { _ = $0.accept(code) }
    }

    func acceptAnalyzeWithoutLock() {
        deckHistory = deckHistory.filter { $0.value.hasPendingSave }
        send { _ = $0.accept_analyze_without_lock() }
    }

    func cancel(_ kind: Confirmation.Kind) {
        if presented == kind { presented = nil }
        let code = kind.rawValue
        send { $0.cancel(code) }
    }

    func setCopyOptions(replace: Bool, lock: Bool) {
        UserDefaults.standard.set(replace, forKey: "replaceCues")
        UserDefaults.standard.set(lock, forKey: "lockAfterCopy")
        send { $0.set_copy_opts(replace, lock) }
    }

    func setBypassRekordboxCheck(_ on: Bool) {
        send { $0.set_bypass_rekordbox_check(on) }
    }

    func setSetting(_ key: String, _ value: String) {
        guard let core else { return }
        Task {
            let refused = await core.run { $0.set_setting(key, value).toString() }
            settingError = refused.isEmpty ? nil : (key, refused)
            if refused.isEmpty
                && (key.hasPrefix("soulseek.") || key.hasPrefix("bandcamp.") || key.hasPrefix("soundcloud."))
                && discovery.state?.configured == true
            {
                discovery.send("refresh_all_offers", [:])
            }
            kick()
        }
    }

    /// Empty removes it. Shares `settingError` with the settings.
    func setCredential(_ key: String, _ value: String) {
        guard let core else { return }
        Task {
            let refused = await core.run { $0.set_credential(key, value).toString() }
            settingError = refused.isEmpty ? nil : (key, refused)
            if refused.isEmpty && discovery.state?.configured == true {
                discovery.send("refresh_all_offers", [:])
            }
            kick()
        }
    }

    func setAutoAdvance(_ on: Bool) {
        autoAdvance = on
        UserDefaults.standard.set(on, forKey: "autoAdvance")
        send { $0.set_auto_advance(on) }
    }

    /// Something dropped on `target`: another track means copy its analysis
    /// here; an audio file means it is a better copy of this one.
    func drop(_ items: [TrackDrop], on target: Track.ID) {
        let tracks = items.compactMap { if case let .track(id) = $0 { id } else { nil } }
        let files = items.compactMap { if case let .file(url) = $0 { url } else { nil } }
        if let file = files.first {
            guard files.count == 1 else { return say("Drop one file at a time.", .warn) }
            let path = file.path
            send { _ = $0.queue_file(target, path) }
        } else if let src = tracks.first {
            guard tracks.count == 1 else { return say("Drop one track at a time.", .warn) }
            guard src != target else { return }
            reviewTransfer(from: src, to: [target])
        }
    }

    // MARK: Playlists

    /// `ids` in the order the table shows them, then any it does not.
    private func ordered(_ ids: Set<Track.ID>) -> [Track.ID] {
        let shown = visibleTracks.map(\.id).filter(ids.contains)
        return shown + ids.subtracting(shown).sorted()
    }

    func addToPlaylist(_ playlist: String, _ ids: Set<Track.ID>) {
        let csv = ordered(ids).joined(separator: ",")
        guard !csv.isEmpty else { return }
        send { _ = $0.add_to_playlist(playlist, csv, "") }
    }

    /// Tracks dropped on a sidebar playlist. Dragging one row of a selection
    /// adds the whole selection, as Finder does. Dropping audio files imports
    /// them directly into the library and adds them to the playlist.
    func dropOnPlaylist(_ items: [TrackDrop], _ playlist: String) -> Bool {
        let dropped = items.compactMap { if case let .track(id) = $0 { id } else { nil } }
        if !dropped.isEmpty {
            let ids = dropped.count == 1 && selection.contains(dropped[0]) ? selection : Set(dropped)
            addToPlaylist(playlist, ids)
            return true
        }
        let files = items.compactMap { if case let .file(url) = $0 { url } else { nil } }
        if !files.isEmpty {
            importLocalFiles(files, into: playlist)
            return true
        }
        say("Only library tracks or local audio files can be added to a playlist.", .warn)
        return false
    }

    func removeFromPlaylist(_ ids: Set<Track.ID>) {
        guard let playlist = editablePlaylist?.id, !ids.isEmpty else { return }
        let csv = ordered(ids).joined(separator: ",")
        advanceTrackSelection(removing: ids)
        send { _ = $0.remove_from_playlist(playlist, csv) }
    }

    enum Move { case up, down, top, bottom }

    /// Moves the selection as a block, in its current order.
    func move(_ direction: Move) {
        guard canReorder, let playlist = editablePlaylist?.id else { return }
        let order = visibleTracks.map(\.id)
        guard let first = order.firstIndex(where: selection.contains),
            let last = order.lastIndex(where: selection.contains)
        else { return }
        let rest = order.filter { !selection.contains($0) }
        let before: Track.ID?
        switch direction {
        case .top:
            guard let top = rest.first else { return }
            before = top
        case .bottom:
            before = nil
        case .up:
            guard first > 0 else { return }
            before = order[first - 1]
        case .down:
            guard last + 1 < order.count, let i = rest.firstIndex(of: order[last + 1]) else { return }
            before = i + 1 < rest.count ? rest[i + 1] : nil
        }
        let csv = order.filter(selection.contains).joined(separator: ",")
        send { _ = $0.move_in_playlist(playlist, csv, before ?? "") }
    }

    /// In `folder`, or at the top level.
    func newPlaylist(named name: String, in folder: PlaylistNode?) {
        guard let core else { return }
        let parent = folder?.id ?? ""
        Task {
            let id = await core.run { $0.create_playlist(name, parent).toString() }
            kick()
            if !id.isEmpty { scope = .playlist(id) }
        }
    }

    func deletePlaylist(_ node: PlaylistNode) {
        if scope == .playlist(node.id) { scope = .library }
        let id = node.id
        send { _ = $0.delete_playlist(id) }
    }

    func renamePlaylist(_ node: PlaylistNode, to name: String) {
        let id = node.id
        send { _ = $0.rename_playlist(id, name) }
    }

    func movePlaylist(_ id: String, parent: String?, before: String?) {
        let p = parent ?? ""
        let b = before ?? ""
        send { _ = $0.move_playlist(id, p, b) }
    }

    /// Siblings of `node` in their current sidebar order.
    func playlistSiblings(of node: PlaylistNode) -> [PlaylistNode] {
        guard let parentId = node.parent else { return playlists }
        return PlaylistNode.find(parentId, in: playlists)?.children ?? []
    }

    /// Reorder siblings from a SwiftUI `ForEach.onMove` drag gesture.
    func reorderPlaylists(parent: String?, from source: IndexSet, to destination: Int) {
        let sibs = parent.flatMap { PlaylistNode.find($0, in: playlists)?.children } ?? playlists
        guard let from = source.first, from < sibs.count else { return }
        if destination == from || destination == from + 1 { return }
        let draggedId = sibs[from].id
        let before: String? = destination < sibs.count ? sibs[destination].id : nil
        movePlaylist(draggedId, parent: parent, before: before)
    }

    /// Every folder in the sidebar that `node` can legally move into (excluding
    /// `node` itself, its descendants, and its current parent).
    func targetFolders(for node: PlaylistNode) -> [(id: String, path: String)] {
        var out: [(String, String)] = []
        func walk(_ nodes: [PlaylistNode], prefix: String) {
            for n in nodes where n.folder {
                if n.id == node.id { continue } // skip self and subtree
                let full = prefix.isEmpty ? n.name : "\(prefix) / \(n.name)"
                if n.id != node.parent {
                    out.append((n.id, full))
                }
                walk(n.children ?? [], prefix: full)
            }
        }
        walk(playlists, prefix: "")
        return out
    }

    /// Reorder a playlist or folder among its siblings.
    func movePlaylist(_ node: PlaylistNode, direction: Move) {
        let sibs = playlistSiblings(of: node)
        guard let idx = sibs.firstIndex(where: { $0.id == node.id }) else { return }
        let before: String?
        switch direction {
        case .top:
            guard idx > 0 else { return }
            before = sibs.first?.id
        case .up:
            guard idx > 0 else { return }
            before = sibs[idx - 1].id
        case .down:
            guard idx + 1 < sibs.count else { return }
            before = idx + 2 < sibs.count ? sibs[idx + 2].id : nil
        case .bottom:
            guard idx + 1 < sibs.count else { return }
            before = nil
        }
        movePlaylist(node.id, parent: node.parent, before: before)
    }

    /// Handles a playlist/folder dropped onto a sidebar row (`target`).
    /// - Dropping on a folder places inside it (unless hovering the very top edge).
    /// - Dropping on a playlist places before it (top half) or after it (bottom half).
    func dropPlaylist(_ draggedId: String, onto target: PlaylistNode, placeAfter: Bool, intoFolder: Bool) -> Bool {
        guard draggedId != target.id else { return false }
        if intoFolder && target.folder {
            movePlaylist(draggedId, parent: target.id, before: nil)
            return true
        }
        if placeAfter {
            let sibs = playlistSiblings(of: target)
            let nextId: String?
            if let idx = sibs.firstIndex(where: { $0.id == target.id }), idx + 1 < sibs.count {
                nextId = sibs[idx + 1].id
            } else {
                nextId = nil
            }
            if nextId == draggedId { return false }
            movePlaylist(draggedId, parent: target.parent, before: nextId)
        } else {
            movePlaylist(draggedId, parent: target.parent, before: target.id)
        }
        return true
    }

    private func undo(_ id: UInt64) {
        guard let core else { return }
        Task {
            if await core.run({ $0.undo_notice(id) }) { undone.insert(id) }
            kick()
        }
    }

    // MARK: Quitting

    /// What a quit would throw away, or nil when nothing would be lost.
    var quitWarning: String? {
        var bits: [String] = []
        if hasPendingDeckSaves && !deckCanWrite {
            bits.append("unsaved deck edits (Rekordbox is open)")
        }
        if !confirmations.isEmpty { bits.append("\(confirmations.count) confirmation(s) waiting") }
        if unresolvedErrors { bits.append("unresolved apply errors") }
        if !workInFlight.isEmpty { bits.append(workInFlight) }
        return bits.isEmpty ? nil : bits.joined(separator: ", ")
    }
}
