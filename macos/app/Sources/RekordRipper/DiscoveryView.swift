import AppKit
import RekordRipperBridge
import SwiftUI
import UniformTypeIdentifiers

/// Given items in visual order, the current selection, and items being removed
/// (plus any already pending removal), returns the next selection: keeps any
/// surviving selected items, or else selects the next remaining item at/after
/// the first removed selected item (falling back to the previous item at the end).
func nextSelectionAfterRemoving<ID: Hashable>(
    ordered: [ID],
    selection: Set<ID>,
    removing: Set<ID>,
    pendingRemoved: Set<ID> = []
) -> Set<ID> {
    let affected = selection.intersection(removing)
    guard !affected.isEmpty else { return selection }
    let unavailable = removing.union(pendingRemoved)
    let surviving = selection.subtracting(unavailable)
    if !surviving.isEmpty { return surviving }
    guard let anchor = ordered.firstIndex(where: affected.contains) else {
        return []
    }
    if let next = ordered[anchor...].first(where: { !unavailable.contains($0) }) {
        return [next]
    }
    if let prev = ordered[..<anchor].last(where: { !unavailable.contains($0) }) {
        return [prev]
    }
    return []
}

@MainActor @Observable
final class DiscoveryModel {
    @ObservationIgnored private let core = DiscoveryCore.start()
    @ObservationIgnored private var poller: Task<Void, Never>?
    @ObservationIgnored private var quickRefresh: Task<Void, Never>?
    @ObservationIgnored private var previous = ""
    @ObservationIgnored private var pendingRemoved: Set<String> = []
    /// Provides visual row order for the `Filed` tab, which is sorted by `LibraryTable`.
    @ObservationIgnored var filedOrderedKeys: (() -> [String]?)?
    private(set) var state: DiscoverySnapshot?
    private(set) var error = ""
    private var dismissedErrorID: UInt64?
    struct BatchSelection: Identifiable {
        let id = UUID()
        let ids: [Int64]
    }
    struct MatchTarget: Identifiable {
        let id: Int64
        let title: String
        let source: String?
        let currentPath: String?
    }

    var group = "Wanted" {
        didSet {
            if group != oldValue {
                selectedKeys = []
                pendingRemoved = []
                recomputeVisibleRows()
            }
        }
    }
    var query = "" {
        didSet {
            if query != oldValue {
                recomputeVisibleRows()
            }
        }
    }
    var selectedKeys: Set<String> = []
    private(set) var visibleRows: [DiscoverySnapshot.Row] = []
    var showAdd = false
    var cartReview: [DiscoverySnapshot.Job] = []
    var showLiveConfirmation = false
    var batch: BatchSelection?
    var matchTarget: MatchTarget?
    var awaitingSourceFirst = UserDefaults.standard.bool(forKey: "discoveryAwaitingSourceFirst") {
        didSet {
            UserDefaults.standard.set(awaitingSourceFirst, forKey: "discoveryAwaitingSourceFirst")
        }
    }
    private var savedSorts: [String: [SavedSort]] = [:]

    var activeSortOrder: [KeyPathComparator<DiscoverySnapshot.Row>] {
        get { (savedSorts[group] ?? []).compactMap(Self.rowComparator) }
        set {
            let encoded = newValue.compactMap(Self.savedSort)
            if encoded.isEmpty {
                savedSorts.removeValue(forKey: group)
            } else {
                savedSorts[group] = encoded
            }
            if let data = try? JSONEncoder().encode(savedSorts) {
                UserDefaults.standard.set(data, forKey: "discoverySortOrders")
            }
        }
    }

    private func awaitingSourceRank(_ row: DiscoverySnapshot.Row, jobsByID: [Int64: DiscoverySnapshot.Job]) -> Int {
        let jobState = row.requestID.flatMap { jobsByID[$0]?.state } ?? ""
        if ["queued", "running", "browser", "opened", "covered", "saved"].contains(jobState)
            || ["Queued", "In Album"].contains(row.status)
        {
            return 2
        }
        if ["review", "failed"].contains(jobState)
            || ["Check", "Wanted", "Loading…", "Review", "Retry"].contains(row.status)
        {
            return 0
        }
        if ["SC Free DL", "Offer ↗", "Soulseek", "Artist ↗"].contains(row.status) || jobState == "pick" {
            return 1
        }
        return 3
    }

    var sortedRows: [DiscoverySnapshot.Row] {
        let order = activeSortOrder
        let base = order.isEmpty ? visibleRows : visibleRows.sorted(using: order)
        guard awaitingSourceFirst, group != "Filed" else { return base }
        let jobsByID = Dictionary(uniqueKeysWithValues: (state?.jobs ?? []).map { ($0.id, $0) })
        return base.enumerated().sorted { lhs, rhs in
            let rl = awaitingSourceRank(lhs.element, jobsByID: jobsByID)
            let rr = awaitingSourceRank(rhs.element, jobsByID: jobsByID)
            if rl != rr { return rl < rr }
            return lhs.offset < rhs.offset
        }.map(\.element)
    }

    private static func savedSort(_ comparator: KeyPathComparator<DiscoverySnapshot.Row>) -> SavedSort? {
        switch comparator.keyPath {
        case \DiscoverySnapshot.Row.title: SavedSort(column: "title", order: comparator.order)
        case \DiscoverySnapshot.Row.status: SavedSort(column: "status", order: comparator.order)
        default: nil
        }
    }

    private static func rowComparator(_ saved: SavedSort) -> KeyPathComparator<DiscoverySnapshot.Row>? {
        switch saved.column {
        case "title": KeyPathComparator(\DiscoverySnapshot.Row.title, order: saved.sortOrder)
        case "status": KeyPathComparator(\DiscoverySnapshot.Row.status, order: saved.sortOrder)
        default: nil
        }
    }

    func rows(for keys: Set<String>) -> [DiscoverySnapshot.Row] {
        visibleRows.filter { keys.contains($0.key) }
    }

    func rows(forTrackIDs ids: Set<Track.ID>) -> [DiscoverySnapshot.Row] {
        visibleRows.filter { row in row.trackID.map(ids.contains) ?? false }
    }

    func reviewBatch(_ ids: [Int64]) {
        guard !ids.isEmpty else { return }
        batch = BatchSelection(ids: ids)
    }

    private func currentOrderedKeys() -> [String] {
        if group == "Filed", let filed = filedOrderedKeys?() {
            return filed
        }
        return sortedRows.map(\.key)
    }

    private func advanceSelection(removing: Set<String>) {
        guard !removing.isEmpty else { return }
        let ordered = currentOrderedKeys()
        selectedKeys = nextSelectionAfterRemoving(
            ordered: ordered,
            selection: selectedKeys,
            removing: removing,
            pendingRemoved: pendingRemoved
        )
        pendingRemoved.formUnion(removing)
    }

    func toggleExclude(_ rows: [DiscoverySnapshot.Row]) {
        guard !rows.isEmpty else { return }
        advanceSelection(removing: Set(rows.map(\.key)))
        for row in rows {
            send("exclude", ["key": row.key])
        }
    }

    func refreshOffers(_ rows: [DiscoverySnapshot.Row]) {
        var seen = Set<Int64>()
        for id in rows.compactMap(\.requestID) where seen.insert(id).inserted {
            send("refresh_offers", ["id": id])
        }
    }

    func dismissMatches(_ rows: [DiscoverySnapshot.Row]) {
        for row in rows where row.has_match {
            send("dismiss_match", ["key": row.key])
        }
    }

    func acceptMatches(_ rows: [DiscoverySnapshot.Row]) {
        let eligible = rows.filter { $0.requestID != nil && $0.candidatePath != nil }
        guard !eligible.isEmpty else { return }
        advanceSelection(removing: Set(eligible.map(\.key)))
        for row in eligible {
            if let id = row.requestID, let path = row.candidatePath {
                send("match", ["id": id, "path": path])
            }
        }
    }

    func bindMatch(id: Int64, path: String) {
        let leavesGroup =
            (path.isEmpty && (group == "Filed" || group == "Downloaded"))
            || (!path.isEmpty && (group == "Wanted" || group == "Excluded"))
        if leavesGroup {
            advanceSelection(removing: ["id:\(id)"])
        }
        send("match", ["id": id, "path": path])
        send("search_local", [:])
    }

    func openMatchPicker(for row: DiscoverySnapshot.Row) {
        guard let id = row.requestID else { return }
        matchTarget = MatchTarget(id: id, title: row.title, source: row.source, currentPath: row.path)
        send("search_local", ["id": id, "query": ""])
    }

    func toggleManual(_ rows: [DiscoverySnapshot.Row], toManual: Bool, state: DiscoverySnapshot) {
        let jobsByID = Dictionary(uniqueKeysWithValues: state.jobs.map { ($0.id, $0) })
        var seen = Set<Int64>()
        for id in rows.compactMap(\.requestID) where seen.insert(id).inserted {
            guard let job = jobsByID[id] else { continue }
            let eligible = toManual ? job.state == "pick" : ["skip", "review", "failed"].contains(job.state)
            if eligible {
                send("manual", ["id": id])
            }
        }
    }

    func approveFiling(_ rows: [DiscoverySnapshot.Row]) {
        let eligible = rows.filter { $0.group == "Downloaded" }
        guard !eligible.isEmpty else { return }
        advanceSelection(removing: Set(eligible.map(\.key)))
        for row in eligible {
            send("review_file", ["key": row.key])
        }
    }

    var wantedCount: Int {
        state?.rows.lazy.filter { $0.group == "Wanted" }.count ?? 0
    }

    private func recomputeVisibleRows() {
        let rows = (state?.rows ?? []).filter { $0.group == group }
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            visibleRows = rows
            return
        }
        let folded = trimmed.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
        let tokens = folded.split { !$0.isLetter && !$0.isNumber }
        visibleRows = rows.filter { row in
            let haystack = row.searchableText
            if tokens.isEmpty { return haystack.contains(folded) }
            return tokens.allSatisfy { haystack.contains($0) }
        }
    }

    init() {
        if let data = UserDefaults.standard.data(forKey: "discoverySortOrders"),
            let decoded = try? JSONDecoder().decode([String: [SavedSort]].self, from: data)
        {
            savedSorts = decoded
        }
        poller = Task { [weak self] in
            while !Task.isCancelled {
                self?.refresh()
                try? await Task.sleep(for: .milliseconds(400))
            }
        }
    }

    deinit {
        poller?.cancel()
        quickRefresh?.cancel()
    }

    func stop() {
        poller?.cancel()
        quickRefresh?.cancel()
        core.stop()
    }

    func returnToPreview() {
        send("set_live", ["enabled": false])
    }

    func send(_ action: String, _ arguments: [String: Any] = [:]) {
        error = enqueue(action, arguments)
        if error.isEmpty {
            scheduleRefresh()
        }
    }

    private func scheduleRefresh() {
        quickRefresh?.cancel()
        quickRefresh = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(50))
            guard !Task.isCancelled else { return }
            self?.refresh()
        }
    }

    func enqueue(_ action: String, _ arguments: [String: Any]) -> String {
        do {
            var request = arguments
            request["action"] = action
            let data = try JSONSerialization.data(withJSONObject: request)
            guard let json = String(bytes: data, encoding: .utf8) else {
                return "Failed to encode command JSON"
            }
            return core.command_json(json).toString()
        } catch {
            return error.localizedDescription
        }
    }

    var activeError: String? {
        if !error.isEmpty { return error }
        if let err = state?.error, err.id != dismissedErrorID { return err.message }
        return nil
    }

    var hasError: Bool {
        activeError != nil
    }

    func dismissActiveError() {
        if !error.isEmpty {
            error = ""
        } else if let err = state?.error, err.id != dismissedErrorID {
            dismissedErrorID = err.id
        }
    }

    private func refresh() {
        let text = core.snapshot_json().toString()
        guard text != previous, text != "{}" else { return }
        previous = text
        let data = Data(text.utf8)
        do {
            let decoded = try JSONDecoder().decode(DiscoverySnapshot.self, from: data)
            let previousOrdered = currentOrderedKeys()
            let previousSelection = selectedKeys
            state = decoded
            recomputeVisibleRows()
            error = ""
            let currentKeys = Set(visibleRows.map(\.key))
            pendingRemoved.formIntersection(currentKeys)
            if !previousOrdered.isEmpty, !previousSelection.isEmpty {
                let disappeared = Set(previousOrdered).subtracting(currentKeys)
                let visibleSelection = previousSelection.intersection(previousOrdered)
                if !visibleSelection.isDisjoint(with: disappeared) {
                    selectedKeys = nextSelectionAfterRemoving(
                        ordered: previousOrdered,
                        selection: previousSelection,
                        removing: disappeared
                    )
                }
            }
        } catch {
            if let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["status"] as? String,
                !message.isEmpty
            {
                self.error = message
            } else {
                self.error = "Discovery error: \(error.localizedDescription)"
            }
        }
    }
}

struct DiscoverySnapshot: Decodable {
    struct Settings: Decodable, Equatable {
        var soundcloud: String?
        var soundcloud_playlist: String?
        var link_inbox: String?
        var singles: String
        var albums: String
        var downloads: String
        var playlist_prefix: String?
    }
    struct Row: Decodable, Identifiable {
        var id: String { key }
        let key: String
        let title: String
        let status: String
        let requestID: Int64?
        let trackID: String?
        let localTitle: String?
        let candidatePath: String?
        let candidateTitle: String?
        let url: String?
        let source: String?
        let group: String
        let detail: String?
        let path: String?
        let has_match: Bool
        let loading: Bool
        let offerWarning: String?
        let searchableText: String

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            key = try c.decode(String.self, forKey: .key)
            title = try c.decode(String.self, forKey: .title)
            status = try c.decode(String.self, forKey: .status)
            requestID = try c.decodeIfPresent(Int64.self, forKey: .requestID)
            trackID = try c.decodeIfPresent(String.self, forKey: .trackID)
            localTitle = try c.decodeIfPresent(String.self, forKey: .localTitle)
            candidatePath = try c.decodeIfPresent(String.self, forKey: .candidatePath)
            candidateTitle = try c.decodeIfPresent(String.self, forKey: .candidateTitle)
            url = try c.decodeIfPresent(String.self, forKey: .url)
            source = try c.decodeIfPresent(String.self, forKey: .source)
            group = try c.decode(String.self, forKey: .group)
            detail = try c.decodeIfPresent(String.self, forKey: .detail)
            path = try c.decodeIfPresent(String.self, forKey: .path)
            has_match = try c.decode(Bool.self, forKey: .has_match)
            loading = try c.decode(Bool.self, forKey: .loading)
            offerWarning = try c.decodeIfPresent(String.self, forKey: .offerWarning)
            searchableText = [title, localTitle, candidateTitle, url, source, status]
                .compactMap { $0 }
                .joined(separator: " ")
                .folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
        }

        var showsSeparateDiscoveryTitle: Bool {
            guard requestID != nil, !title.isEmpty else { return false }
            guard let localTitle else { return true }
            let normalize: (String) -> String = {
                $0.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
                    .filter { $0.isLetter || $0.isNumber }
            }
            return normalize(title) != normalize(localTitle)
        }

        enum CodingKeys: String, CodingKey {
            case key, title, status, group, detail, url, path, has_match, source, loading
            case requestID = "id"
            case trackID = "track_id"
            case localTitle = "local_title"
            case candidatePath = "candidate_path"
            case candidateTitle = "candidate_title"
            case offerWarning = "offer_warning"
        }
    }
    struct LocalMatch: Decodable, Identifiable {
        var id: String { path }
        let path: String
        let label: String
        let title: String
        let artist: String
        let album: String
        let duration: Int64
        let filed: Bool
        let folder: String
        let suggested: Bool
    }
    struct LocalSearch: Decodable {
        let id: Int64
        let query: String
        let matches: [LocalMatch]
    }
    struct CartItem: Decodable {
        let id: Int64
        let url: String
        let currency: String
        let cents: Int
        let minimum: Int

        var fields: [String: Any] {
            ["id": id, "url": url, "currency": currency, "cents": cents, "minimum": minimum]
        }
    }
    struct Job: Decodable, Identifiable {
        let cart_item: CartItem?
        let id: Int64
        let name: String
        let state: String
        let note: String
        let offer: String?
        let price: String
        let url: String?
    }
    struct Offer: Decodable, Identifiable {
        var id: Int { index }
        let index: Int
        let source: String
        let label: String
        let detail: String
        let url: String?
        let can_album: Bool
        let can_choose: Bool
        let tracklist: [String]
        let peer: String?
    }
    struct Batch: Decodable {
        struct Item: Decodable, Identifiable {
            let id: Int64
            let title: String
            let offer: String?
            let price: String
            let provider: String?
            let sources: [String]
            let covered: Bool
            let included: Bool
            let approved: Bool
            let editable: Bool
            let state: String
            let page: String?
            let openUrl: String?
            let scCookiesHint: Bool?
            let offerWarning: String?

            enum CodingKeys: String, CodingKey {
                case id, title, offer, price, provider, sources, covered, included, approved, editable, state, page
                case openUrl = "open_url"
                case scCookiesHint = "sc_cookies_hint"
                case offerWarning = "offer_warning"
            }

            var status: String? {
                if approved { return included ? "Approved" : "Approved · manual download" }
                if covered { return "Covered by another release" }
                switch state {
                case "skip": return "Manual only"
                case "covered": return "Covered by album"
                case "queued": return "Queued for download"
                case "running": return "Downloading"
                case "saved": return "Downloaded"
                default: return nil
                }
            }
        }
        let token: String
        let summary: String
        let total: String
        let ready: Bool
        let price_error: Bool
        let price_error_detail: String?
        let cart_count: Int
        let approval_count: Int
        let items: [Item]
    }
    let configured: Bool
    let live: Bool
    let paused: Bool
    let syncing: Bool
    let searching_soulseek_id: Int64?
    let status: String
    let library_status: String
    let settings_error: String
    struct DiscoveryError: Decodable, Equatable, Sendable {
        let id: UInt64
        let message: String
    }
    let error: DiscoveryError?
    let library_error: String?
    let sync_issues: [String]?
    let downloads: String
    let settings: Settings
    let soundcloud_playlist_title: String?
    let cart_status: String
    let cart_busy: Bool
    let cart_completed: UInt64
    let rows: [Row]
    let jobs: [Job]
    let offers: [Offer]
    let archives: [String]
    let inspected: Int64?
    let local_search: LocalSearch?
    let plan: Batch?
    struct ReviewError: Decodable {
        let token: String
        let message: String
    }
    let review_error: ReviewError?

    var soundcloudPlaylistLabel: String? {
        if let title = soundcloud_playlist_title?.trimmingCharacters(in: .whitespacesAndNewlines),
            !title.isEmpty
        {
            return title
        }
        guard let raw = settings.soundcloud_playlist,
            let url = URL(string: raw)
        else { return nil }
        let parts = url.pathComponents.filter { $0 != "/" }
        guard let setsIdx = parts.firstIndex(of: "sets"), parts.indices.contains(setsIdx + 1) else {
            return nil
        }
        let slug = parts[setsIdx + 1].replacingOccurrences(of: "-", with: " ").trimmingCharacters(in: .whitespaces)
        return slug.isEmpty ? nil : slug
    }

    var syncSourceLabel: String {
        switch (settings.soundcloud != nil, soundcloudPlaylistLabel) {
        case (true, let playlist?): "Likes & “\(playlist)”"
        case (false, let playlist?): "“\(playlist)”"
        case (true, nil): "SoundCloud Likes"
        case (false, nil): "Sources"
        }
    }
}

struct DiscoveryView: View {
    let model: DiscoveryModel
    @Environment(SessionModel.self) private var session
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        @Bindable var model = model
        VStack(spacing: 0) {
            if let state = model.state {
                if let message = model.activeError {
                    DiscoveryErrorBanner(
                        message: message,
                        canOpenSettings: !state.live,
                        openDiscoverySettings: { showSettings() },
                        dismiss: { model.dismissActiveError() }
                    )
                }
                if state.configured {
                    let loadingCount = state.rows.lazy.filter(\.loading).count
                    if state.syncing || loadingCount > 0 {
                        HStack(spacing: 8) {
                            ProgressView().controlSize(.small)
                            Text(
                                state.syncing
                                    ? "Syncing \(state.syncSourceLabel)…"
                                    : "Loading metadata for \(loadingCount) \(loadingCount == 1 ? "track" : "tracks")…"
                            )
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            Spacer()
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(.bar)
                        Divider()
                    }
                    if model.group == "Filed" {
                        LibraryTable()
                    } else {
                        Table(model.sortedRows, selection: $model.selectedKeys, sortOrder: $model.activeSortOrder) {
                            TableColumn("Track or Release", value: \.title) { row in
                                Text(row.title)
                                    .foregroundStyle(row.loading ? .secondary : .primary)
                            }
                            .width(min: 150, ideal: 300)
                            TableColumn("Status", value: \.status) { row in
                                if row.loading {
                                    HStack(spacing: 6) {
                                        ProgressView().controlSize(.mini)
                                        Text(row.status).foregroundStyle(.secondary)
                                    }
                                } else {
                                    Text(row.status)
                                }
                            }
                            .width(min: 75, ideal: 112)
                        }
                        .contextMenu(forSelectionType: String.self) { keys in
                            let rows = model.rows(for: keys)
                            if !rows.isEmpty {
                                DiscoveryReviewMenuContent(model: model, rows: rows, state: state, includeLinks: true)
                            }
                        } primaryAction: { _ in
                            session.inspectorShown = true
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                } else {
                    ContentUnavailableView {
                        Label("Set Up Discovery", systemImage: "binoculars")
                    } description: {
                        Text("Configure sources and folders in Settings.")
                    } actions: {
                        Button("Discovery Settings…", action: showSettings)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else if model.error.isEmpty {
                ProgressView("Opening Discovery")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ContentUnavailableView(
                    "Discovery Unavailable", systemImage: "exclamationmark.triangle",
                    description: Text(model.error))
            }
        }
        .frame(maxWidth: .infinity, minHeight: 0, maxHeight: .infinity, alignment: .topLeading)
        .sheet(isPresented: $model.showAdd) {
            AddMusicLinks { model.enqueue("add", ["links": $0]) }
        }
        .sheet(item: $model.batch) { selection in
            DiscoveryBatch(model: model, ids: selection.ids)
        }
        .sheet(item: $model.matchTarget) { target in
            MatchLocalTrackSheet(model: model, target: target)
        }
        .sheet(isPresented: Binding(get: { !model.cartReview.isEmpty }, set: { if !$0 { model.cartReview = [] } })) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Add Approved Releases to Bandcamp").font(.title2.bold())
                Text("Owned and in-cart items are skipped. Checkout stays on Bandcamp.")
                    .foregroundStyle(.secondary)
                List(model.cartReview) { job in
                    HStack {
                        Text(job.name).lineLimit(2)
                        Spacer()
                        Text(job.price).monospacedDigit()
                    }
                }
                HStack {
                    Spacer()
                    Button("Cancel", role: .cancel) { model.cartReview = [] }
                    CartActionButton {
                        model.send("add_to_cart", ["items": model.cartReview.compactMap { $0.cart_item?.fields }])
                        model.cartReview = []
                    }
                    .disabled(model.state?.live != true || model.state?.cart_busy != false)
                }
            }
            .padding(20)
            .frame(width: 540, height: 360)
        }
        .confirmationDialog(
            "Enable Live Discovery?", isPresented: $model.showLiveConfirmation, titleVisibility: .visible
        ) {
            Button("Enable Live") { model.send("set_live", ["enabled": true]) }
        } message: {
            Text(
                "Moves downloads, files tracks, and trashes verified ZIPs and expired backups"
                    + (model.state?.settings.link_inbox == nil ? "" : " and imported inbox .txt files")
                    + ". Persists across launches.")
        }
    }

    private func showSettings() {
        session.settingsTab = .discovery
        openSettings()
    }
}

private struct DiscoveryErrorBanner: View {
    let message: String
    let canOpenSettings: Bool
    let openDiscoverySettings: @MainActor () -> Void
    let dismiss: @MainActor () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: "exclamationmark.octagon.fill")
            Text(message)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 8)
            if canOpenSettings {
                Button("Discovery Settings…", action: openDiscoverySettings)
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .tint(.white)
            }
            Button(action: dismiss) {
                Image(systemName: "xmark")
            }
            .buttonStyle(.plain)
            .help("Dismiss")
            .accessibilityLabel("Dismiss error")
        }
        .font(.callout)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .foregroundStyle(.white)
        .background(Color.red)
    }
}

struct DiscoveryToolbar: ToolbarContent {
    let model: DiscoveryModel
    @Environment(SessionModel.self) private var session
    @Environment(\.openSettings) private var openSettings

    var body: some ToolbarContent {
        if let state = model.state, state.configured {
            ToolbarItem(placement: .principal) { groupPicker }
            ToolbarItem(placement: .primaryAction) { liveButton(state) }
            ToolbarItem(placement: .primaryAction) { actionsMenu(state) }
            if #available(macOS 26.0, *) {
                ToolbarSpacer(.fixed, placement: .primaryAction)
            }
        }
    }

    private func showSettings() {
        session.settingsTab = .discovery
        openSettings()
    }

    private var groupPicker: some View {
        @Bindable var model = model
        return Picker("Discovery view", selection: $model.group) {
            ForEach(["Wanted", "Downloaded", "Filed", "Excluded"], id: \.self) { Text($0) }
        }
        .labelsHidden()
        .pickerStyle(.segmented)
        .fixedSize()
    }

    private func liveButton(_ state: DiscoverySnapshot) -> some View {
        let action = state.live ? "Return to Preview" : "Enable Live"
        return Button {
            if state.live { model.returnToPreview() } else { model.showLiveConfirmation = true }
        } label: {
            Label(action, systemImage: state.live ? "stop.fill" : "antenna.radiowaves.left.and.right")
        }
        .help(action)
    }

    private func actionsMenu(_ state: DiscoverySnapshot) -> some View {
        @Bindable var model = model
        let hasSources = state.settings.soundcloud != nil || state.settings.soundcloud_playlist != nil
        return Menu {
            Button("Add Music Links…") { model.showAdd = true }
            Button("Sync \(state.syncSourceLabel)") { model.send("sync", ["older": false]) }
                .disabled(!hasSources)
            if state.settings.soundcloud != nil {
                Button("Load Older SoundCloud Likes") { model.send("sync", ["older": true]) }
                Button("Load All Public SoundCloud Likes") { model.send("sync_all") }
            }
            Button("Refresh All Offers") { model.send("refresh_all_offers", [:]) }
            Button("Scan Browser Downloads Now") { model.send("scan_downloads", [:]) }
                .disabled(!state.live)
            Divider()
            Toggle("Sort Awaiting Source First", isOn: $model.awaitingSourceFirst)
            Divider()
            Button(state.paused ? "Resume Downloads" : "Pause Downloads") { model.send("pause") }
                .disabled(!state.live)
            Button("Add Approved Releases to Cart…") {
                model.cartReview = state.jobs.filter { $0.cart_item != nil }
            }
            .disabled(!state.live || state.cart_busy || !state.jobs.contains { $0.cart_item != nil })
            Link("Open Bandcamp Cart", destination: URL(string: "https://bandcamp.com/cart")!)
            Divider()
            Button("Discovery Settings…", action: showSettings)
        } label: {
            Label("Discovery Actions", systemImage: "ellipsis.circle")
                .labelStyle(.iconOnly)
        }
        .menuIndicator(.hidden)
        .help("Discovery Actions")
    }
}

struct DiscoveryInspector: View {
    @Environment(SessionModel.self) private var session
    let model: DiscoveryModel

    var body: some View {
        Group {
            if let state = model.state, state.configured {
                inspector(state)
            } else {
                ContentUnavailableView("No Selection", systemImage: "music.note")
            }
        }
    }

    @ViewBuilder
    private func inspector(_ state: DiscoverySnapshot) -> some View {
        let rows = model.visibleRows.filter { model.selectedKeys.contains($0.key) }
        let jobs = state.jobs.filter { ["queued", "running", "browser", "opened", "failed"].contains($0.state) }
        let archives = model.group == "Downloaded" ? state.archives : []
        if rows.isEmpty && jobs.isEmpty && archives.isEmpty {
            // Keep the prompt centered independently of the Wanted-only action.
            ContentUnavailableView("No Selection", systemImage: "music.note")
                .fixedSize(horizontal: false, vertical: true)
                .overlay(alignment: .bottom) {
                    reviewAllButton(state)
                        .alignmentGuide(.bottom) { $0[.top] }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            details(state, rows: rows, jobs: jobs, archives: archives)
        }
    }

    private func wantedRequestIDs(_ state: DiscoverySnapshot) -> [Int64] {
        state.rows.filter { $0.group == "Wanted" }.compactMap(\.requestID)
    }

    @ViewBuilder
    private func reviewAllButton(_ state: DiscoverySnapshot) -> some View {
        let ids = wantedRequestIDs(state)
        if model.group == "Wanted", !ids.isEmpty {
            Button("Review All…") {
                model.reviewBatch(ids)
            }
        }
    }

    private func details(
        _ state: DiscoverySnapshot, rows: [DiscoverySnapshot.Row],
        jobs: [DiscoverySnapshot.Job], archives: [String]
    ) -> some View {
        let ids = rows.compactMap(\.requestID)
        return InspectorScroll {
            VStack(alignment: .leading, spacing: 14) {
                if rows.count == 1, let row = rows.first {
                    let filedTrack = row.group == "Filed" ? session.track(row.trackID) : nil
                    if let track = filedTrack {
                        TrackHeader(track: track)
                        if row.showsSeparateDiscoveryTitle {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Discovery item").font(.caption).foregroundStyle(.secondary)
                                Text(row.title).font(.callout).textSelection(.enabled)
                            }
                        }
                    } else {
                        Text(row.title).font(.headline).textSelection(.enabled)
                    }
                    if let source = row.source { Text(source).font(.caption).foregroundStyle(.secondary) }
                    if let detail = row.detail { Text(detail).foregroundStyle(.secondary) }
                    if let warn = row.offerWarning, !warn.isEmpty {
                        Label(warn, systemImage: "exclamationmark.triangle")
                            .font(.caption)
                            .foregroundStyle(.orange)
                    }
                    if row.group == "Excluded", let matched = row.localTitle {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Matched in library: \(matched)")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                            Button("Move to Filed") { model.toggleExclude([row]) }
                        }
                    } else if let candidateTitle = row.candidateTitle, row.candidatePath != nil {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Candidate: \(candidateTitle)")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                            HStack {
                                Button("Confirm Match") { model.acceptMatches([row]) }
                                Button("Dismiss") { model.dismissMatches([row]) }
                            }
                            .controlSize(.small)
                        }
                    }
                    DiscoveryRowActions(model: model, rows: rows, state: state)
                    if let track = filedTrack {
                        BetterCopiesSection(track: track)
                    }
                } else if !rows.isEmpty {
                    Text("\(rows.count) selected").font(.headline)
                    DiscoveryRowActions(model: model, rows: rows, state: state)
                }
                if !ids.isEmpty && model.group == "Wanted" {
                    Button(ids.count == 1 ? "Review Acquisition…" : "Review Selected Batch…") { model.reviewBatch(ids) }
                }
                reviewAllButton(state)
                if !archives.isEmpty {
                    Text("Archives to Review").font(.headline)
                    ForEach(archives, id: \.self) { path in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(URL(fileURLWithPath: path).lastPathComponent).help(path)
                            HStack {
                                Button("Keep ZIP") { model.send("review_archive", ["path": path, "keep": true]) }
                                Button("Verify for Cleanup") {
                                    model.send("review_archive", ["path": path, "keep": false])
                                }
                                .disabled(!state.live)
                            }
                            .controlSize(.small)
                        }
                    }
                }
                if !jobs.isEmpty {
                    let hasReviewAll = model.group == "Wanted" && !wantedRequestIDs(state).isEmpty
                    if !rows.isEmpty || !archives.isEmpty || hasReviewAll { Divider() }
                    Text("Acquisition").font(.headline)
                    ForEach(jobs) { job in DiscoveryJobView(model: model, job: job, live: state.live) }
                }
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

private struct DiscoveryRowActions: View {
    let model: DiscoveryModel
    let rows: [DiscoverySnapshot.Row]
    let state: DiscoverySnapshot

    var body: some View {
        if rows.count == 1, let row = rows.first {
            HStack {
                if let url = row.url.flatMap(URL.init(string:)) { Link("Open Original", destination: url) }
                if let path = row.path {
                    Button("Reveal File") {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                    }
                }
                if let job = state.jobs.first(where: { $0.id == row.requestID }), let offer = job.offer {
                    Text(offer).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }
        }
        Menu("Review Actions") {
            DiscoveryReviewMenuContent(model: model, rows: rows, state: state, includeLinks: false)
        }
    }
}

struct DiscoveryReviewMenuContent: View {
    let model: DiscoveryModel
    let rows: [DiscoverySnapshot.Row]
    let state: DiscoverySnapshot
    let includeLinks: Bool

    var body: some View {
        let ids = rows.compactMap(\.requestID)
        let matchRows = rows.filter(\.has_match)
        let acceptRows = rows.filter { $0.requestID != nil && $0.candidatePath != nil }
        let jobsByID = Dictionary(uniqueKeysWithValues: state.jobs.map { ($0.id, $0) })
        let pickRows = rows.filter { $0.requestID.flatMap { jobsByID[$0]?.state } == "pick" }
        let nonPickRows = rows.filter {
            $0.requestID.flatMap { jobsByID[$0]?.state }.map { ["skip", "review", "failed"].contains($0) } == true
        }
        let filingRows = state.live ? rows.filter { $0.group == "Downloaded" } : []
        let allExcluded = rows.allSatisfy { $0.group == "Excluded" }

        if includeLinks {
            if !ids.isEmpty && model.group == "Wanted" {
                Button(ids.count == 1 ? "Review Acquisition…" : "Review Selected Batch…") {
                    model.reviewBatch(ids)
                }
                Divider()
            }
            if rows.count == 1, let row = rows.first {
                let url = row.url.flatMap(URL.init(string:))
                if let url {
                    Button("Open Original") { NSWorkspace.shared.open(url) }
                }
                if let path = row.path {
                    Button("Reveal File") {
                        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                    }
                }
                if url != nil || row.path != nil { Divider() }
            }
        }
        if !ids.isEmpty {
            Button(ids.count == 1 ? "Refresh Offers" : "Refresh Offers (\(ids.count))") {
                model.refreshOffers(rows)
            }
        }
        if rows.count == 1, let row = rows.first, let id = row.requestID {
            Button("Edit Search Title…") {
                promptDiscoveryField(title: "Edit Search Title", placeholder: "Search title", initial: row.title) {
                    model.send("edit", ["id": id, "title": $0])
                }
            }
            Button("Alternate Soulseek Search…") {
                promptDiscoveryField(
                    title: "Alternate Soulseek Search", placeholder: "e.g. Artist Song Name", initial: row.title
                ) {
                    model.send("search_soulseek", ["id": id, "query": $0])
                }
            }
            .disabled(state.searching_soulseek_id != nil)
            Button("Match Local File…") {
                model.openMatchPicker(for: row)
            }
        }
        if !acceptRows.isEmpty {
            Button(acceptRows.count == 1 ? "Confirm Match" : "Confirm \(acceptRows.count) Matches") {
                model.acceptMatches(acceptRows)
            }
        }
        if !matchRows.isEmpty {
            Button(matchRows.count == 1 ? "Dismiss Candidate" : "Dismiss \(matchRows.count) Candidates") {
                model.dismissMatches(matchRows)
            }
        }
        if !pickRows.isEmpty {
            Button(pickRows.count == 1 ? "Mark Manual Only" : "Mark \(pickRows.count) Manual Only") {
                model.toggleManual(pickRows, toManual: true, state: state)
            }
        }
        if !nonPickRows.isEmpty {
            Button(nonPickRows.count == 1 ? "Include in Batch" : "Include \(nonPickRows.count) in Batch") {
                model.toggleManual(nonPickRows, toManual: false, state: state)
            }
        }
        if !filingRows.isEmpty {
            Button(filingRows.count == 1 ? "Approve Filing" : "Approve Filing (\(filingRows.count))") {
                model.approveFiling(filingRows)
            }
        }
        if !rows.isEmpty {
            if !ids.isEmpty || !matchRows.isEmpty || !pickRows.isEmpty || !nonPickRows.isEmpty || !filingRows.isEmpty {
                Divider()
            }
            Button(
                allExcluded
                    ? (rows.count == 1 ? "Restore Discovery" : "Restore \(rows.count) Items")
                    : (rows.count == 1 ? "Exclude" : "Exclude \(rows.count) Items")
            ) {
                model.toggleExclude(rows)
            }
        }
    }
}

@MainActor
func promptDiscoveryField(title: String, placeholder: String, initial: String, save: (String) -> Void) {
    let alert = NSAlert()
    alert.messageText = title
    let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 320, height: 24))
    field.placeholderString = placeholder
    field.stringValue = initial
    alert.accessoryView = field
    alert.window.initialFirstResponder = field
    alert.addButton(withTitle: "Save")
    alert.addButton(withTitle: "Cancel")
    if alert.runModal() == .alertFirstButtonReturn {
        save(field.stringValue)
    }
}

@MainActor
private func pickLocalAudioFile() -> String? {
    let panel = NSOpenPanel()
    panel.title = "Choose Audio File"
    panel.canChooseFiles = true
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = false
    panel.allowedContentTypes = [
        .audio
    ]
    return panel.runModal() == .OK ? panel.url?.path : nil
}

private struct MatchLocalTrackSheet: View {
    let model: DiscoveryModel
    let target: DiscoveryModel.MatchTarget
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var selectedPath: String?

    private var matches: [DiscoverySnapshot.LocalMatch] {
        guard let search = model.state?.local_search, search.id == target.id else { return [] }
        return search.matches
    }

    private var pastedFilePath: String? {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, FileManager.default.fileExists(atPath: trimmed) else { return nil }
        return trimmed
    }

    private var effectivePath: String? {
        selectedPath ?? pastedFilePath
    }

    private func formatDuration(_ secs: Int64) -> String {
        guard secs > 0 else { return "" }
        return String(format: "%d:%02d", secs / 60, secs % 60)
    }

    private func bind(_ path: String) {
        model.bindMatch(id: target.id, path: path)
        dismiss()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Match Local Track").font(.title2.bold())
                Text(target.title).foregroundStyle(.secondary).lineLimit(2)
            }
            HStack(spacing: 8) {
                TextField("Search library or paste an audio file path…", text: $query)
                    .textFieldStyle(.roundedBorder)
                    .onChange(of: query) { _, value in
                        model.send("search_local", ["id": target.id, "query": value])
                    }
                Button("Choose File…") {
                    if let path = pickLocalAudioFile() {
                        bind(path)
                    }
                }
            }
            if matches.isEmpty {
                ContentUnavailableView(
                    query.isEmpty
                        ? "No Local Tracks Found"
                        : (pastedFilePath != nil ? "Ready to Import Audio File" : "No Matching Tracks"),
                    systemImage: pastedFilePath != nil ? "doc.badge.plus" : "magnifyingglass",
                    description: Text(
                        pastedFilePath != nil
                            ? "Click Associate to import this file into Singles and match it with Discovery."
                            : "Tracks in your Rekordbox library and watched folders appear here, or use Choose File… to pick any audio file on disk."
                    )
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(matches, selection: $selectedPath) { item in
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(item.label).lineLimit(1)
                                if item.suggested {
                                    Text("Suggested")
                                        .font(.caption2.weight(.medium))
                                        .padding(.horizontal, 5)
                                        .padding(.vertical, 1)
                                        .background(Color.accentColor.opacity(0.15), in: Capsule())
                                }
                                if item.filed {
                                    Text("Filed")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                            }
                            Text(URL(fileURLWithPath: item.path).lastPathComponent)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer(minLength: 8)
                        Text(formatDuration(item.duration))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    .tag(item.path)
                    .contentShape(Rectangle())
                    .onTapGesture(count: 2) { bind(item.path) }
                }
                .listStyle(.inset(alternatesRowBackgrounds: true))
            }
            HStack {
                if target.currentPath != nil {
                    Button("Clear Match", role: .destructive) { bind("") }
                }
                Spacer()
                Button("Cancel", role: .cancel) {
                    model.send("search_local", [:])
                    dismiss()
                }
                Button("Associate") {
                    if let path = effectivePath { bind(path) }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(effectivePath == nil)
            }
        }
        .padding(20)
        .frame(width: 580, height: 420)
        .onDisappear { model.send("search_local", [:]) }
    }
}

private struct CartActionButton: View {
    @Environment(SessionModel.self) private var session
    @Environment(\.openSettings) private var openSettings
    var title = "Add to Cart"
    var requiresCart = true
    let action: () -> Void

    var body: some View {
        let configured = ["bandcamp.identity_cookie", "bandcamp.cart_client_id"].allSatisfy { key in
            session.credentials.contains { $0.id == key && $0.set }
        }
        if requiresCart && !configured {
            Button("Set Up Bandcamp Cart…") {
                session.settingsTab = .sources
                openSettings()
            }
            .help("Set identity and cart_client_id from the same browser profile in Settings → Sources.")
        } else {
            Button(title, action: action)
        }
    }
}

struct DiscoveryJobView: View {
    let model: DiscoveryModel
    let job: DiscoverySnapshot.Job
    let live: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(job.name).lineLimit(2)
            Text(
                [job.cart_item == nil ? job.state.capitalized : "Approved", job.note].filter { !$0.isEmpty }.joined(
                    separator: " · ")
            )
            .font(.caption).foregroundStyle(.secondary)
            HStack {
                if let url = job.url.flatMap(URL.init(string:)), job.state == "browser" || job.state == "opened" {
                    Link("Open Release", destination: url)
                }
                if ["browser", "opened", "queued", "running", "failed"].contains(job.state) {
                    Button("Choose File…") {
                        if let path = pickLocalAudioFile() {
                            model.bindMatch(id: job.id, path: path)
                        }
                    }
                }
                if live, let item = job.cart_item {
                    CartActionButton { model.send("add_to_cart", ["items": [item.fields]]) }
                        .disabled(model.state?.cart_busy != false)
                    Text(job.price).monospacedDigit()
                }
                if live && job.state == "failed" {
                    Button("Retry") { model.send("retry", ["id": job.id]) }
                }
                if live && ["queued", "running"].contains(job.state) {
                    Button("Cancel Download", role: .destructive) { model.send("cancel", ["id": job.id]) }
                }
            }
            .controlSize(.small)
        }
    }
}

private struct AddMusicLinks: View {
    @Environment(\.dismiss) private var dismiss
    @FocusState private var focused: Bool
    @State private var text = ""
    @State private var error = ""
    let submit: (String) -> String

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Add Music Links").font(.title2.bold())
            Text("One URL per line.")
                .foregroundStyle(.secondary)
            TextEditor(text: $text)
                .accessibilityLabel("Music URLs, one per line")
                .font(.body)
                .autocorrectionDisabled()
                .focused($focused)
                .padding(6)
                .background(Color(nsColor: .textBackgroundColor), in: .rect(cornerRadius: 6))
                .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(.separator))
                .frame(height: 180)
                .onChange(of: text) { error = "" }
            if !error.isEmpty {
                Text(error).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button("Add") {
                    error = submit(text)
                    if error.isEmpty { dismiss() } else { focused = true }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.return, modifiers: .command)
                .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .help("Add links (⌘Return)")
            }
        }
        .padding(22)
        .frame(width: 500)
        .onAppear { focused = true }
    }
}

private struct SourceMenu: View {
    let title: String
    let options: [[String]]
    let select: (String) -> Void

    var body: some View {
        let counts = options.joined().reduce(into: [String: Int]()) { $0[$1, default: 0] += 1 }
        Menu(counts.isEmpty ? "No available offers" : title) {
            ForEach(counts.keys.sorted(), id: \.self) { source in
                let label = options.count > 1 ? "\(source) (\(counts[source] ?? 0) of \(options.count))" : source
                Button(label) { select(source) }
            }
        }
        .disabled(counts.isEmpty)
        .accessibilityLabel(options.count > 1 ? "Apply source to batch" : "Acquisition source")
        .accessibilityValue(counts.isEmpty ? "No available offers" : title)
    }
}

private enum BatchSortOrder: String, CaseIterable, Identifiable {
    case `default` = "Default Order"
    case awaitingSource = "Awaiting Source First"
    case source = "Source Type"
    case title = "Title (A–Z)"
    var id: String { rawValue }
}

private struct DiscoveryBatch: View {
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openSettings) private var openSettings
    let model: DiscoveryModel
    let ids: [Int64]
    @State private var token = ""
    @State private var expanded: Int64?
    @State private var amountTarget: Int64?
    @State private var amount = ""
    @State private var previousReview: DiscoverySnapshot.Batch?
    @State private var sortOrder: BatchSortOrder = .default

    private func sortedItems(_ items: [DiscoverySnapshot.Batch.Item]) -> [DiscoverySnapshot.Batch.Item] {
        switch sortOrder {
        case .default:
            return items
        case .title:
            return items.enumerated().sorted { lhs, rhs in
                let cmp = lhs.element.title.localizedCaseInsensitiveCompare(rhs.element.title)
                if cmp != .orderedSame { return cmp == .orderedAscending }
                return lhs.offset < rhs.offset
            }.map(\.element)
        case .source:
            func key(_ item: DiscoverySnapshot.Batch.Item) -> (Int, String) {
                if item.included || item.approved || item.covered,
                    let p = item.provider, !p.isEmpty
                {
                    return (0, p.lowercased())
                }
                if let first = item.sources.first, !first.isEmpty {
                    return (1, first.lowercased())
                }
                return (2, "")
            }
            return items.enumerated().sorted { lhs, rhs in
                let kl = key(lhs.element)
                let kr = key(rhs.element)
                if kl != kr { return kl < kr }
                let cmp = lhs.element.title.localizedCaseInsensitiveCompare(rhs.element.title)
                if cmp != .orderedSame { return cmp == .orderedAscending }
                return lhs.offset < rhs.offset
            }.map(\.element)
        case .awaitingSource:
            func tier(_ item: DiscoverySnapshot.Batch.Item) -> Int {
                if !item.approved && !item.covered && !item.included && !item.sources.isEmpty { return 0 }
                if !item.approved && !item.covered && !item.included { return 1 }
                if item.included && !item.approved { return 2 }
                if item.covered { return 3 }
                return 4
            }
            return items.enumerated().sorted { lhs, rhs in
                let tl = tier(lhs.element)
                let tr = tier(rhs.element)
                if tl != tr { return tl < tr }
                return lhs.offset < rhs.offset
            }.map(\.element)
        }
    }

    private var review: DiscoverySnapshot.Batch? {
        guard let plan = model.state?.plan, plan.token == token else { return nil }
        return plan
    }

    private func refresh(edit: [String: Any]? = nil) {
        previousReview = review ?? previousReview
        token = UUID().uuidString
        var fields: [String: Any] = ["ids": ids, "token": token]
        if let edit { fields["edit"] = edit }
        model.send("batch", fields)
    }

    private func inspect(_ id: Int64) {
        expanded = id
        model.send("inspect", ["id": id])
    }

    private func offerCard(_ offer: DiscoverySnapshot.Offer, id: Int64) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(offer.label).font(.subheadline.weight(.medium))
            Text(offer.source + " · " + offer.detail)
                .font(.caption).foregroundStyle(.secondary).lineLimit(3)
            if let peer = offer.peer { Text(peer).font(.caption).foregroundStyle(.secondary) }
            if !offer.tracklist.isEmpty {
                DisclosureGroup("\(offer.tracklist.count) tracks") {
                    ForEach(Array(offer.tracklist.enumerated()), id: \.offset) { _, track in
                        Text(track).font(.caption).frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
            }
            HStack {
                if let link = offer.url.flatMap(URL.init(string:)) {
                    Link("Open Page", destination: link)
                }
                if offer.can_album {
                    Button("View Album") { model.send("album", ["id": id, "option": offer.index]) }
                }
                if offer.can_choose {
                    Button("Select Offer") {
                        refresh(edit: ["kind": "offer", "target": id, "option": offer.index])
                    }
                }
            }
            .controlSize(.small)
        }
        .padding(8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.4), in: .rect(cornerRadius: 6))
    }

    private func reviewRow(_ item: DiscoverySnapshot.Batch.Item) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 3) {
                    Text(item.title).lineLimit(2)
                    if let offer = item.offer {
                        Text(offer).font(.caption).foregroundStyle(.secondary).lineLimit(2).help(offer)
                    }
                    if let status = item.status {
                        HStack {
                            Text(status)
                            if let url = item.page.flatMap(URL.init(string:)) {
                                Link("Open Release", destination: url)
                            }
                        }
                        .font(.caption).foregroundStyle(.secondary)
                    } else if !item.included {
                        Text(item.sources.isEmpty ? "No offers · not included" : "Choose a source to include")
                            .font(.caption).foregroundStyle(.orange)
                    }
                    if item.scCookiesHint == true {
                        Text(
                            "Tip: set SoundCloud cookies in Settings to auto-download originals, or open the page in your browser."
                        )
                        .font(.caption)
                        .foregroundStyle(.orange)
                    }
                    if let warn = item.offerWarning, !warn.isEmpty {
                        Text(warn)
                            .font(.caption)
                            .foregroundStyle(.orange)
                            .lineLimit(2)
                            .help(warn)
                    }
                }
                Spacer()
                Text(item.price).monospacedDigit()
                if item.editable {
                    SourceMenu(
                        title: item.approved || item.included || item.covered
                            ? item.provider ?? "Selected offer" : "Choose Source",
                        options: [item.sources]
                    ) { source in
                        refresh(edit: ["kind": "source", "source": source, "target": item.id])
                    }
                    .frame(width: 160, alignment: .trailing)
                }
            }
            if item.editable {
                HStack(spacing: 8) {
                    Button(
                        model.state?.searching_soulseek_id == item.id
                            ? "Searching Soulseek…"
                            : "Alternate Soulseek…"
                    ) {
                        promptDiscoveryField(
                            title: "Alternate Soulseek Search",
                            placeholder: "e.g. Artist Song Name",
                            initial: item.title
                        ) {
                            model.send("search_soulseek", ["id": item.id, "query": $0])
                        }
                    }
                    .controlSize(.small)
                    .disabled(model.state?.searching_soulseek_id != nil)
                    if !item.approved, item.scCookiesHint == true,
                        let url = item.openUrl.flatMap(URL.init(string:))
                    {
                        Link("Open Page", destination: url)
                            .controlSize(.small)
                    }
                    if item.scCookiesHint == true {
                        Button("SoundCloud Settings…") { openSettings() }
                            .controlSize(.small)
                    }
                    if (item.included || item.approved) && item.provider == "Bandcamp" {
                        Button("Set Bandcamp Amount…") {
                            amount = ""; amountTarget = item.id
                        }
                        .controlSize(.small)
                    }
                }
                DisclosureGroup(
                    "Offers and Albums",
                    isExpanded: Binding(
                        get: { expanded == item.id },
                        set: { if $0 { inspect(item.id) } else { expanded = nil } }
                    )
                ) {
                    if let state = model.state, state.inspected == item.id {
                        if state.offers.isEmpty {
                            Text("No offers available").foregroundStyle(.secondary)
                        }
                        ForEach(state.offers) { offer in offerCard(offer, id: item.id) }
                    } else {
                        ProgressView().controlSize(.small)
                    }
                }
                .font(.callout)
            }
        }
        .padding(.vertical, 5)
        .disabled(item.approved && model.state?.cart_busy == true)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Review Acquisition").font(.title2.bold())
                Spacer()
                if let plan = review ?? previousReview, plan.items.count > 1 {
                    Menu {
                        Picker("Sort", selection: $sortOrder) {
                            ForEach(BatchSortOrder.allCases) { order in
                                Text(order.rawValue).tag(order)
                            }
                        }
                    } label: {
                        Label(
                            sortOrder == .default ? "Sort" : sortOrder.rawValue,
                            systemImage: "arrow.up.arrow.down")
                    }
                    .fixedSize()
                }
                if let plan = review ?? previousReview, plan.items.filter(\.editable).count > 1 {
                    SourceMenu(title: "Apply to Batch", options: plan.items.filter(\.editable).map(\.sources)) {
                        source in
                        refresh(edit: ["kind": "source", "source": source])
                    }
                    .fixedSize()
                    .disabled(
                        review == nil || (model.state?.cart_busy == true && plan.items.contains(where: \.approved)))
                }
            }
            if let plan = review ?? previousReview {
                let displayedItems = sortedItems(plan.items)
                if plan.items.contains(where: \.editable),
                    plan.items.contains(where: \.approved) || plan.items.count > 1
                {
                    Text(
                        plan.items.contains(where: \.approved)
                            ? "Editing an approved item requires re-approval."
                            : "Batch changes pick the top match; unmatched items stay unchanged."
                    )
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 6) {
                        ForEach(displayedItems) { item in
                            if item.id != displayedItems.first?.id { Divider() }
                            reviewRow(item)
                        }
                    }
                    .padding(12)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(.background, in: .rect(cornerRadius: 8))
                .disabled(review == nil)
                .overlay {
                    if plan.items.isEmpty {
                        ContentUnavailableView("No Releases to Review", systemImage: "tray")
                    }
                }
            } else {
                Spacer()
            }
            if let error = model.state?.review_error, error.token == token {
                HStack {
                    Text(error.message).foregroundStyle(.red).lineLimit(3).help(error.message)
                    Button("Refresh Batch") { refresh() }
                }
            } else if !model.error.isEmpty {
                Text(model.error).foregroundStyle(.red)
            } else if let plan = review {
                if plan.price_error {
                    HStack {
                        Text(plan.price_error_detail ?? "Bandcamp price check failed.")
                            .foregroundStyle(.orange)
                            .lineLimit(2)
                            .help(plan.price_error_detail ?? "Bandcamp price check failed.")
                        Spacer()
                        Button("Retry") { refresh() }
                    }
                } else {
                    HStack {
                        Text(plan.summary)
                        Spacer()
                        Text(plan.total).font(.headline)
                    }
                }
            } else {
                HStack {
                    ProgressView().controlSize(.small)
                    Text("Updating offers and prices…").foregroundStyle(.secondary)
                }
            }
            HStack {
                if model.state?.live == false { Text("Preview · approval disabled").foregroundStyle(.secondary) }
                Spacer()
                Button("Close", role: .cancel) { dismiss() }
                let addsToCart = (review?.cart_count ?? 0) > 0
                let cartOnly = addsToCart && review?.approval_count == 0
                CartActionButton(
                    title: cartOnly ? "Add to Cart" : addsToCart ? "Approve & Add to Cart" : "Approve",
                    requiresCart: addsToCart
                ) {
                    model.send("approve", ["token": token])
                    dismiss()
                }
                .disabled(
                    model.state?.live != true || review?.ready != true || (addsToCart && model.state?.cart_busy == true)
                )
            }
        }
        .padding(22)
        .frame(width: 650, height: 450)
        .onAppear {
            refresh()
            if ids.count == 1, let id = ids.first { inspect(id) }
        }
        .alert(
            "Set Bandcamp Amount",
            isPresented: Binding(
                get: { amountTarget != nil }, set: { if !$0 { amountTarget = nil } }
            ), presenting: amountTarget
        ) { id in
            TextField("Amount in the listing currency", text: $amount)
            Button("Apply") { refresh(edit: ["kind": "amount", "target": id, "amount": amount]) }
            Button("Cancel", role: .cancel) {}
        }
    }
}
