import AppKit
import RekordRipperBridge
import SwiftUI

@MainActor @Observable
final class DiscoveryModel {
    @ObservationIgnored private let core = DiscoveryCore.start()
    @ObservationIgnored private var poller: Task<Void, Never>?
    @ObservationIgnored private var previous = ""
    private(set) var state: DiscoverySnapshot?
    private(set) var error = ""
    var group = "Wanted" { didSet { if group != oldValue { selectedKeys = [] } } }
    var query = ""
    var selectedKeys: Set<String> = []

    var wantedCount: Int {
        state?.rows.lazy.filter { $0.group == "Wanted" }.count ?? 0
    }

    var visibleRows: [DiscoverySnapshot.Row] {
        (state?.rows ?? []).filter {
            $0.group == group && (query.isEmpty || $0.title.localizedCaseInsensitiveContains(query)
                || $0.localTitle?.localizedCaseInsensitiveContains(query) == true)
        }
    }

    init() {
        poller = Task { [weak self] in
            while !Task.isCancelled {
                self?.refresh()
                try? await Task.sleep(for: .milliseconds(400))
            }
        }
    }

    deinit { poller?.cancel() }

    func stop() {
        poller?.cancel()
        core.stop()
    }

    func returnToPreview() {
        send("set_live", ["enabled": false])
    }

    func send(_ action: String, _ arguments: [String: Any] = [:]) {
        error = enqueue(action, arguments)
    }

    func enqueue(_ action: String, _ arguments: [String: Any]) -> String {
        do {
            var request = arguments
            request["action"] = action
            let data = try JSONSerialization.data(withJSONObject: request)
            return core.command_json(String(decoding: data, as: UTF8.self)).toString()
        } catch {
            return error.localizedDescription
        }
    }

    private func refresh() {
        let text = core.snapshot_json().toString()
        guard text != previous else { return }
        previous = text
        let data = Data(text.utf8)
        do {
            state = try JSONDecoder().decode(DiscoverySnapshot.self, from: data)
            error = ""
        } catch {
            if let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["status"] as? String {
                self.error = message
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
        let url: String?
        let source: String?
        let group: String
        let detail: String?
        let path: String?
        let has_match: Bool
        enum CodingKeys: String, CodingKey {
            case key, title, status, group, detail, url, path, has_match, source
            case requestID = "id"
            case trackID = "track_id"
            case localTitle = "local_title"
        }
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

            var status: String? {
                if approved { return included ? "Approved" : "Approved · manual download" }
                if covered { return "Covered by another release" }
                switch state {
                case "skip": return "Manual only"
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
        let cart_count: Int
        let approval_count: Int
        let items: [Item]
    }
    let configured: Bool
    let live: Bool
    let paused: Bool
    let status: String
    let library_status: String
    let settings_error: String
    let downloads: String
    let settings: Settings
    let cart_status: String
    let cart_busy: Bool
    let cart_completed: UInt64
    let rows: [Row]
    let jobs: [Job]
    let offers: [Offer]
    let archives: [String]
    let inspected: Int64?
    let plan: Batch?
    struct ReviewError: Decodable {
        let token: String
        let message: String
    }
    let review_error: ReviewError?
}

struct DiscoveryView: View {
    let model: DiscoveryModel
    @Environment(SessionModel.self) private var session
    @Environment(\.openSettings) private var openSettings
    @State private var showAdd = false
    @State private var cartReview: [DiscoverySnapshot.Job] = []
    @State private var showLiveConfirmation = false

    var body: some View {
        @Bindable var model = model
        VStack(spacing: 0) {
            if let state = model.state {
                if state.configured {
                    if model.group == "Filed" {
                        LibraryTable()
                    } else {
                        Table(model.visibleRows, selection: $model.selectedKeys) {
                            TableColumn("Track or Release", value: \.title)
                                .width(min: 150, ideal: 300)
                            TableColumn("Status", value: \.status)
                                .width(min: 65, ideal: 112)
                        }
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    }
                } else {
                    ContentUnavailableView {
                        Label("Set Up Discovery", systemImage: "binoculars")
                    } description: {
                        Text("Choose a SoundCloud profile or playlist, or use saved links. Set where downloads and albums are filed.")
                    } actions: {
                        Button("Discovery Settings…", action: showSettings)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else if model.error.isEmpty {
                ProgressView("Opening Discovery")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ContentUnavailableView("Discovery Unavailable", systemImage: "exclamationmark.triangle",
                                       description: Text(model.error))
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .toolbar {
            if let state = model.state, state.configured {
                ToolbarItem(placement: .principal) { groupPicker }
                ToolbarItem(placement: .primaryAction) { liveButton(state) }
                ToolbarItem(placement: .primaryAction) { actionsMenu(state) }
                if #available(macOS 26.0, *) {
                    ToolbarSpacer(.fixed, placement: .primaryAction)
                }
            }
            WindowActions()
        }
        .sheet(isPresented: $showAdd) {
            AddMusicLinks { model.enqueue("add", ["links": $0]) }
        }
        .sheet(isPresented: Binding(get: { !cartReview.isEmpty }, set: { if !$0 { cartReview = [] } })) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Add Approved Releases to Bandcamp").font(.title2.bold())
                Text("Already owned releases and items in the cart will be skipped. Checkout stays on Bandcamp.")
                    .foregroundStyle(.secondary)
                List(cartReview) { job in
                    HStack {
                        Text(job.name).lineLimit(2)
                        Spacer()
                        Text(job.price).monospacedDigit()
                    }
                }
                HStack {
                    Spacer()
                    Button("Cancel", role: .cancel) { cartReview = [] }
                    CartActionButton {
                        model.send("add_to_cart", ["items": cartReview.compactMap { $0.cart_item?.fields }])
                        cartReview = []
                    }
                    .disabled(model.state?.live != true || model.state?.cart_busy != false)
                }
            }
            .padding(20)
            .frame(width: 540, height: 360)
        }
        .confirmationDialog("Enable Live Discovery?", isPresented: $showLiveConfirmation, titleVisibility: .visible) {
            Button("Enable Live") { model.send("set_live", ["enabled": true]) }
        } message: {
            Text("Live resumes when Rekord Ripper opens. It can move downloads, file tracks, and move verified ZIPs and expired backup sets to Trash."
                 + (model.state?.settings.link_inbox == nil ? "" : " Imported .txt files in the music URL inbox also go to Trash."))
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
            if state.live { model.returnToPreview() }
            else { showLiveConfirmation = true }
        } label: {
            Label(action, systemImage: state.live ? "stop.fill" : "antenna.radiowaves.left.and.right")
        }
        .help(action)
    }

    private func actionsMenu(_ state: DiscoverySnapshot) -> some View {
        Menu {
            Button("Add Music Links…") { showAdd = true }
            Button("Sync Sources") { model.send("sync", ["older": false]) }
            Button("Load Older SoundCloud Likes") { model.send("sync", ["older": true]) }.disabled(state.settings.soundcloud == nil)
            Button("Load All Public SoundCloud Likes") { model.send("sync_all") }.disabled(state.settings.soundcloud == nil)
            Divider()
            Button(state.paused ? "Resume Downloads" : "Pause Downloads") { model.send("pause") }
                .disabled(!state.live)
            Button("Add Approved Releases to Cart…") {
                cartReview = state.jobs.filter { $0.cart_item != nil }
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
    private struct BatchSelection: Identifiable {
        let id = UUID()
        let ids: [Int64]
    }
    @State private var batch: BatchSelection?

    var body: some View {
        Group {
            if let state = model.state, state.configured {
                inspector(state)
            } else {
                ContentUnavailableView("No Discovery Selected", systemImage: "binoculars")
            }
        }
        .sheet(item: $batch) { selection in
            DiscoveryBatch(model: model, ids: selection.ids)
        }
    }

    @ViewBuilder
    private func inspector(_ state: DiscoverySnapshot) -> some View {
        let rows = model.visibleRows.filter { model.selectedKeys.contains($0.key) }
        let jobs = state.jobs.filter { ["queued", "running", "browser", "opened", "failed"].contains($0.state) }
        let archives = model.group == "Downloaded" ? state.archives : []
        if rows.isEmpty && jobs.isEmpty && archives.isEmpty {
            // Keep the prompt centered independently of the Wanted-only action.
            ContentUnavailableView("Choose a Discovery", systemImage: "music.note.list")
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

    @ViewBuilder
    private func reviewAllButton(_ state: DiscoverySnapshot) -> some View {
        if model.group == "Wanted" {
            Button("Review All Suggested Releases…") {
                reviewBatch(state.rows.filter { $0.group == "Wanted" }.compactMap(\.requestID))
            }
        }
    }

    private func details(_ state: DiscoverySnapshot, rows: [DiscoverySnapshot.Row],
                         jobs: [DiscoverySnapshot.Job], archives: [String]) -> some View {
        let ids = rows.compactMap(\.requestID)
        return InspectorScroll {
            VStack(alignment: .leading, spacing: 14) {
                if rows.count == 1, let row = rows.first {
                    let filedTrack = row.group == "Filed" ? session.track(row.trackID) : nil
                    if let track = filedTrack {
                        TrackHeader(track: track)
                    } else {
                        Text(row.title).font(.headline).textSelection(.enabled)
                    }
                    if let source = row.source { Text(source).font(.caption).foregroundStyle(.secondary) }
                    if let detail = row.detail { Text(detail).foregroundStyle(.secondary) }
                    DiscoveryRowActions(model: model, row: row, state: state)
                    if let track = filedTrack {
                        BetterCopiesSection(track: track)
                    }
                } else if !rows.isEmpty {
                    Text("\(rows.count) selected").font(.headline)
                }
                if !ids.isEmpty && model.group == "Wanted" {
                    Button(ids.count == 1 ? "Review Acquisition…" : "Review Selected Batch…") { reviewBatch(ids) }
                }
                reviewAllButton(state)
                if !archives.isEmpty {
                    Text("Archives to Review").font(.headline)
                    ForEach(archives, id: \.self) { path in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(URL(fileURLWithPath: path).lastPathComponent).help(path)
                            HStack {
                                Button("Keep ZIP") { model.send("review_archive", ["path": path, "keep": true]) }
                                Button("Verify for Cleanup") { model.send("review_archive", ["path": path, "keep": false]) }
                                    .disabled(!state.live)
                            }
                            .controlSize(.small)
                        }
                    }
                }
                if !jobs.isEmpty {
                    if !rows.isEmpty || !archives.isEmpty || model.group == "Wanted" { Divider() }
                    Text("Acquisition").font(.headline)
                    ForEach(jobs) { job in DiscoveryJobView(model: model, job: job, live: state.live) }
                }
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func reviewBatch(_ ids: [Int64]) {
        batch = BatchSelection(ids: ids)
    }
}

private struct DiscoveryRowActions: View {
    let model: DiscoveryModel
    let row: DiscoverySnapshot.Row
    let state: DiscoverySnapshot
    @State private var prompt = "Edit Search Title"
    @State private var showPrompt = false
    @State private var input = ""

    var body: some View {
        HStack {
            if let url = row.url.flatMap(URL.init(string:)) { Link("Open Original", destination: url) }
            if let path = row.path {
                Button("Reveal File") { NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)]) }
            }
            if let job = state.jobs.first(where: { $0.id == row.requestID }), let offer = job.offer {
                Text(offer).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        Menu("Review Actions") {
            if let id = row.requestID {
                Button("Refresh Offers") { model.send("refresh_offers", ["id": id]) }
                Button("Edit Search Title…") { input = row.title; prompt = "Edit Search Title"; showPrompt = true }
                Button("Match Local File…") { input = ""; prompt = "Match Local File"; showPrompt = true }
                if row.has_match {
                    Button("Dismiss Candidate") { model.send("dismiss_match", ["key": row.key]) }
                }
                if let job = state.jobs.first(where: { $0.id == id }),
                   ["skip", "pick", "review", "failed"].contains(job.state) {
                    Button(job.state == "pick" ? "Mark Manual Only" : "Include in Batch") {
                        model.send("manual", ["id": id])
                    }
                }
            }
            if state.live && row.group == "Downloaded" {
                Button("Approve Filing") { model.send("review_file", ["key": row.key]) }
            }
            Button(row.group == "Excluded" ? "Restore Discovery" : "Exclude") {
                model.send("exclude", ["key": row.key])
            }
        }
        .alert(prompt, isPresented: $showPrompt) {
            TextField(prompt == "Match Local File" ? "Unique part of the file path" : "Search title", text: $input)
            Button("Save") {
                if let id = row.requestID {
                    if prompt == "Match Local File" { model.send("match", ["id": id, "path": input]) }
                    else { model.send("edit", ["id": id, "title": input]) }
                }
            }
            Button("Cancel", role: .cancel) {}
        }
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
            Text([job.cart_item == nil ? job.state.capitalized : "Approved", job.note].filter { !$0.isEmpty }.joined(separator: " · "))
                .font(.caption).foregroundStyle(.secondary)
            HStack {
                if let url = job.url.flatMap(URL.init(string:)), job.state == "browser" || job.state == "opened" {
                    Link("Open Release", destination: url)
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
            Text("Paste one music URL per line. Blank lines and duplicates are skipped.")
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

private struct DiscoveryBatch: View {
    @Environment(\.dismiss) private var dismiss
    let model: DiscoveryModel
    let ids: [Int64]
    @State private var token = ""
    @State private var expanded: Int64?
    @State private var amountTarget: Int64?
    @State private var amount = ""
    @State private var previousReview: DiscoverySnapshot.Batch?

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
                }
                Spacer()
                Text(item.price).monospacedDigit()
                if item.editable {
                    SourceMenu(title: item.approved || item.included || item.covered ? item.provider ?? "Selected offer" : "Choose Source",
                               options: [item.sources]) { source in
                        refresh(edit: ["kind": "source", "source": source, "target": item.id])
                    }
                    .frame(width: 160, alignment: .trailing)
                }
            }
            if item.editable {
                DisclosureGroup("Offers and Albums", isExpanded: Binding(
                    get: { expanded == item.id },
                    set: { if $0 { inspect(item.id) } else { expanded = nil } }
                )) {
                    if let state = model.state, state.inspected == item.id {
                        if (item.included || item.approved) && item.provider == "Bandcamp" {
                            Button("Set Bandcamp Amount…") { amount = ""; amountTarget = item.id }
                        }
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
                if let plan = review ?? previousReview, plan.items.filter(\.editable).count > 1 {
                    SourceMenu(title: "Apply to Batch", options: plan.items.filter(\.editable).map(\.sources)) { source in
                        refresh(edit: ["kind": "source", "source": source])
                    }
                    .fixedSize()
                    .disabled(review == nil || (model.state?.cart_busy == true && plan.items.contains(where: \.approved)))
                }
            }
            if let plan = review ?? previousReview {
                if plan.items.contains(where: \.editable) {
                    Text(plan.items.contains(where: \.approved)
                         ? "Changing an approved selection requires fresh approval. Existing items stay in your Bandcamp cart."
                         : plan.items.count > 1
                           ? "Batch changes save the top matching offer. Items without a match keep their source."
                           : "Choose a source or a specific offer below. Changes save automatically.")
                        .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 6) {
                        ForEach(plan.items) { item in
                            if item.id != plan.items.first?.id { Divider() }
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
                        ContentUnavailableView("No Releases to Review", systemImage: "tray",
                            description: Text("Check for local matches or refresh the offers in Wanted."))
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
                        Text("Couldn’t verify Bandcamp pricing. Retry or change the source.")
                            .foregroundStyle(.orange)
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
                CartActionButton(title: cartOnly ? "Add to Cart" : addsToCart ? "Approve & Add to Cart" : "Approve",
                                 requiresCart: addsToCart) {
                    model.send("approve", ["token": token])
                    dismiss()
                }
                .disabled(model.state?.live != true || review?.ready != true ||
                          (addsToCart && model.state?.cart_busy == true))
            }
        }
        .padding(22)
        .frame(width: 650, height: 450)
        .onAppear {
            refresh()
            if ids.count == 1, let id = ids.first { inspect(id) }
        }
        .alert("Set Bandcamp Amount", isPresented: Binding(
            get: { amountTarget != nil }, set: { if !$0 { amountTarget = nil } }
        ), presenting: amountTarget) { id in
            TextField("Amount in the listing currency", text: $amount)
            Button("Apply") { refresh(edit: ["kind": "amount", "target": id, "amount": amount]) }
            Button("Cancel", role: .cancel) {}
        }
    }
}
