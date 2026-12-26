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
                kick()
            }
        }
    }
    var query = "" {
        didSet {
            if query != oldValue {
                applyCachedVisible()
                kick()
            }
        }
    }
    private var defaultFilters: [String: String] = [:]
    private var savedSorts: [String: [SavedSort]] = [:]
    private var librarySelection = Set<Track.ID>()
    // Filed uses library IDs in the table, but keeps Discovery keys for review actions.
    var selection: Set<Track.ID> {
        get {
            guard scope == .discovery else { return librarySelection }
            guard discovery.group == "Filed", !discovery.selectedKeys.isEmpty else { return [] }
            return Set(discovery.visibleRows.compactMap {
                discovery.selectedKeys.contains($0.key) ? $0.trackID : nil
            })
        }
        set {
            guard newValue != selection else { return }
            if scope == .discovery {
                guard discovery.group == "Filed" else { return }
                var remaining = newValue
                discovery.selectedKeys = Set(discovery.visibleRows.compactMap { row in
                    guard let id = row.trackID, remaining.remove(id) != nil else { return nil }
                    return row.key
                })
            } else {
                librarySelection = newValue
            }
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
           let decoded = try? JSONDecoder().decode([String: [SavedSort]].self, from: data) {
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
        let sameVisibleList = scope != .discovery && lastAppliedVisibleKey == currentKey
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
        if case let .some(i) = s.inspection, i != inspection { inspection = i }

        assign(\.status, s.status)
        assign(\.rekordboxRunning, s.rekordboxRunning)
        assign(\.bypassRekordboxCheck, s.bypassRekordboxCheck)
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
        guard polledOnce, let latest = new.last else { return }
        toast = latest
        toastTimer?.cancel()
        toastTimer = Task { [weak self] in
            try? await Task.sleep(for: .seconds(latest.step.title == nil ? 4 : 8))
            guard !Task.isCancelled else { return }
            if self?.toast?.id == latest.id { self?.toast = nil }
        }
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
    private func say(_ text: String, _ level: StatusMessage.Level, showToast: Bool = true) {
        localNotices += 1
        let notice = Notice(id: .max - localNotices, level: level, text: text, step: .none)
        notices = Array((notices + [notice]).suffix(50))
        guard showToast else { return }
        toast = notice
        toastTimer?.cancel()
        toastTimer = Task { [weak self] in
            try? await Task.sleep(for: .seconds(level == .error ? 8 : 4))
            guard !Task.isCancelled else { return }
            if self?.toast?.id == notice.id { self?.toast = nil }
        }
    }

    func recordDiscoveryError(_ message: String, showToast: Bool) {
        say("Discovery: \(message)", .error, showToast: showToast)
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
            if newValue.isEmpty || (activePlaylistID != nil && newValue == [SavedSort(column: "position", order: .forward)]) {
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
        shop.busy || !downloads.isEmpty || entries.contains(where: \.inFlight) || discovery.state?.cart_busy == true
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
              let previous = UserDefaults(suiteName: old) else { return }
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
        send { $0.reload_rows() }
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
        let code = kind.rawValue
        send { _ = $0.accept(code) }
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
            kick()
        }
    }

    /// Empty removes it. Shares `settingError` with the settings.
    func setCredential(_ key: String, _ value: String) {
        guard let core else { return }
        Task {
            let refused = await core.run { $0.set_credential(key, value).toString() }
            settingError = refused.isEmpty ? nil : (key, refused)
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
    /// adds the whole selection, as Finder does.
    func dropOnPlaylist(_ items: [TrackDrop], _ playlist: String) -> Bool {
        let dropped = items.compactMap { if case let .track(id) = $0 { id } else { nil } }
        guard !dropped.isEmpty else {
            say("Only library tracks can be added to a playlist.", .warn)
            return false
        }
        let ids = dropped.count == 1 && selection.contains(dropped[0]) ? selection : Set(dropped)
        addToPlaylist(playlist, ids)
        return true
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
              let last = order.lastIndex(where: selection.contains) else { return }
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
        if !confirmations.isEmpty { bits.append("\(confirmations.count) confirmation(s) waiting") }
        if unresolvedErrors { bits.append("unresolved apply errors") }
        if !workInFlight.isEmpty { bits.append(workInFlight) }
        return bits.isEmpty ? nil : bits.joined(separator: ", ")
    }
}
