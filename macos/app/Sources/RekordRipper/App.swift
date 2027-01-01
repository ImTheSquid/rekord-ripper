import AppKit
import SwiftUI

@main
struct RekordRipperApp: App {
    @NSApplicationDelegateAdaptor private var delegate: AppDelegate
    @State private var model = SessionModel()
    @State private var updater = UpdaterController()

    var body: some Scene {
        Window("Rekord Ripper", id: "main") {
            ContentView()
                .environment(model)
                .onAppear { delegate.model = model }
        }
        .defaultSize(width: 1380, height: 820)
        .commands { AppCommands(model: model, updater: updater) }

        Settings {
            SettingsView()
                .environment(model)
                .environment(updater)
        }
    }
}

/// Asks before a quit would throw work away, as the TUI's second `q` does.
final class AppDelegate: NSObject, NSApplicationDelegate {
    @MainActor var model: SessionModel?

    func applicationShouldTerminateAfterLastWindowClosed(_: NSApplication) -> Bool { true }

    @MainActor
    func applicationWillTerminate(_ notification: Notification) {
        model?.discovery.stop()
    }

    @MainActor
    func applicationShouldTerminate(_: NSApplication) -> NSApplication.TerminateReply {
        if let warning = model?.quitWarning {
            let alert = NSAlert()
            alert.messageText = "Quit Rekord Ripper?"
            alert.informativeText = "\(warning.prefix(1).uppercased())\(warning.dropFirst())."
            alert.addButton(withTitle: "Cancel")
            alert.addButton(withTitle: "Quit")
            guard alert.runModal() == .alertSecondButtonReturn else { return .terminateCancel }
        }
        if let model, model.hasPendingDeckSaves && model.deckCanWrite {
            Task { @MainActor in
                await model.flushAllPendingDeckAutosaves()
                NSApp.reply(toApplicationShouldTerminate: true)
            }
            return .terminateLater
        }
        return .terminateNow
    }
}

struct ContentView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        if let error = model.openError {
            ContentUnavailableView {
                Label("Couldn’t Open Library", systemImage: "exclamationmark.triangle")
            } description: {
                Text(error).textSelection(.enabled)
            }
            .frame(minWidth: 520, minHeight: 320)
        } else {
            MainView()
        }
    }
}

struct MainView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        @Bindable var model = model
        NavigationSplitView {
            SidebarView()
                .frame(minHeight: 0, maxHeight: .infinity)
                .navigationSplitViewColumnWidth(min: 180, ideal: 220)
        } detail: {
            VStack(spacing: 0) {
                if model.rekordboxRunning {
                    RekordboxBanner()
                }
                if model.scope == .discovery {
                    DiscoveryView(model: model.discovery)
                } else {
                    if model.deckShown {
                        GridDeckView()
                        Divider()
                    }
                    LibraryTable()
                }
            }
            .overlay(alignment: .bottom) { ToastView() }
            .inspector(isPresented: $model.inspectorShown) {
                Group {
                    if model.scope == .discovery {
                        DiscoveryInspector(model: model.discovery)
                    } else {
                        InspectorView()
                    }
                }
                .inspectorColumnWidth(min: 300, ideal: 360, max: 520)
            }
            .searchable(
                text: Binding(
                    get: { model.scope == .discovery ? model.discovery.query : model.query },
                    set: { if model.scope == .discovery { model.discovery.query = $0 } else { model.query = $0 } }
                ), placement: .toolbar, prompt: "Search"
            )
            .searchSuggestions {
                if model.scope != .discovery {
                    ForEach(SearchHint.completing(model.query), id: \.self) { hint in
                        Text(hint.term).searchCompletion(hint.query)
                    }
                }
            }
            .toolbar {
                if model.scope == .discovery {
                    DiscoveryToolbar(model: model.discovery)
                } else {
                    if case let .collection(code) = model.scope {
                        ToolbarItem {
                            Button {
                                promptDefaultFilter(model, code: code, title: title)
                            } label: {
                                Label(
                                    "Default Filter",
                                    systemImage: model.defaultFilter.isEmpty
                                        ? "line.3.horizontal.decrease.circle" : "line.3.horizontal.decrease.circle.fill"
                                )
                            }
                            .help(
                                model.defaultFilter.isEmpty
                                    ? "Set Default Filter"
                                    : "Default filter: \(model.defaultFilter)")
                        }
                    }
                    ToolbarItem {
                        Button {
                            model.toggleDeck()
                        } label: {
                            Label("Beat Grid Deck", systemImage: "waveform.path.ecg")
                        }
                        .help(model.deckShown ? "Hide Beat Grid Deck (⌘E)" : "Show Beat Grid Deck (⌘E)")
                    }
                    ToolbarItem {
                        Button {
                            confirmDeleteTracks(model, model.selection)
                        } label: {
                            Label("Delete Tracks from Library", systemImage: "trash")
                        }
                        .help("Delete Selected Tracks from Library")
                        .disabled(!model.visibleTracks.contains { model.selection.contains($0.id) })
                    }
                }
                WindowActions()
            }
        }
        .navigationTitle(title)
        .navigationSubtitle(subtitle)
        .background(WindowMinSize(width: 760, height: 460))
        .onChange(of: model.discovery.state?.cart_completed ?? 0) { previous, completed in
            if completed > previous { model.activityShown = true }
        }
        .onChange(of: model.discovery.state?.error) { _, error in
            if let error {
                model.recordDiscoveryError(error.message, showToast: model.scope != .discovery)
            }
        }
        .onChange(of: model.discovery.state?.library_error) { _, error in
            if let error, !error.isEmpty {
                model.recordDiscoveryError(error, showToast: false)
            }
        }
        .onChange(of: model.discovery.error) { _, error in
            if !error.isEmpty {
                model.recordDiscoveryError(error, showToast: model.scope != .discovery)
            }
        }
        .sheet(item: Binding(get: { model.presentedConfirmation }, set: { if $0 == nil { model.presented = nil } })) {
            ReviewSheet(confirmation: $0)
        }
        .sheet(isPresented: $model.coverReviewPresented) {
            if let review = model.coverReview {
                CoverReviewSheet(review: review)
                    .environment(model)
            }
        }
    }

    private var subtitle: String {
        if model.scope == .discovery { return model.discovery.state?.live == true ? "Live" : "Preview" }
        let count = "\(model.visibleTracks.count) tracks"
        return model.defaultFilter.isEmpty ? count : "\(count) · Filter: \(model.defaultFilter)"
    }

    private var title: String {
        switch model.scope {
        case .discovery:
            "Discovery"
        case let .collection(code):
            model.collections.first { $0.code == code }?.title ?? "Library"
        case let .playlist(id):
            PlaylistNode.find(id, in: model.playlists)?.name ?? "Playlist"
        }
    }
}

struct WindowActions: ToolbarContent {
    @Environment(SessionModel.self) private var model

    var body: some ToolbarContent {
        ToolbarItem(placement: .primaryAction) {
            ActivityButton()
        }
        ToolbarItem(placement: .primaryAction) {
            Button {
                model.inspectorShown.toggle()
            } label: {
                Label("Inspector", systemImage: "sidebar.trailing")
            }
            .help("Toggle Inspector")
        }
    }
}

struct SearchHint: Hashable {
    let term: String
    /// The whole query with the term completed.
    let query: String

    private static let terms = [
        "is:lossless", "is:lossy", "is:stream", "is:cloud", "is:local", "is:missing", "is:locked",
        "has:cues", "type:flac", "type:mp3", "bpm:120-130", "len:>6m", "p:",
    ]

    /// Terms the word being typed could become; none until it is typed.
    static func completing(_ query: String) -> [SearchHint] {
        let word = query.split(separator: " ", omittingEmptySubsequences: false).last.map(String.init) ?? ""
        let bare = word.hasPrefix("-") ? String(word.dropFirst()) : word
        guard !bare.isEmpty else { return [] }
        let head = String(query.dropLast(word.count))
        let sign = word.hasPrefix("-") ? "-" : ""
        return
            terms
            .filter { $0.hasPrefix(bare.lowercased()) && $0 != bare.lowercased() }
            .map { SearchHint(term: sign + $0, query: head + sign + $0 + ($0.hasSuffix(":") ? "" : " ")) }
    }
}

extension PlaylistNode {
    static func find(_ id: String, in nodes: [PlaylistNode]) -> PlaylistNode? {
        for n in nodes {
            if n.id == id { return n }
            if let hit = find(id, in: n.children ?? []) { return hit }
        }
        return nil
    }
}

struct SidebarView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        // Built once the library has loaded: filling an empty outline with
        // every row at once trips AppKit's reentrancy warning.
        if model.collections.isEmpty {
            ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
        } else {
            list
        }
    }

    private var list: some View {
        List(selection: Binding(get: { model.scope }, set: { if let s = $0 { model.scope = s } })) {
            Section("Library") {
                ForEach(model.collections) { c in
                    Label(c.title, systemImage: c.symbol)
                        .badge(Text(c.count.formatted()))
                        .tag(Scope.collection(c.code))
                }
                Label("Discovery", systemImage: "binoculars")
                    .badge(
                        model.discovery.state?.configured == true
                            ? Text(model.discovery.wantedCount.formatted()) : nil
                    )
                    .tag(Scope.discovery)
            }
            Section {
                PlaylistBranch(nodes: model.playlists, parentId: nil)
            } header: {
                // Beside the title, clear of the Show/Hide control the
                // sidebar adds at the trailing edge on hover.
                HStack(spacing: 6) {
                    Text("Playlists")
                    Button {
                        promptNewPlaylist(model, in: nil)
                    } label: {
                        Image(systemName: "plus")
                    }
                    .buttonStyle(.borderless)
                    .help("New Playlist")
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
                .contextMenu {
                    Button("New Playlist…") { promptNewPlaylist(model, in: nil) }
                }
            }
        }
        .listStyle(.sidebar)
    }
}

/// Recursive `ForEach` + `.onMove` playlist tree so macOS `List(.sidebar)` uses
/// the native blue insertion bar for drag-to-reorder among siblings (including
/// inside folders) while still accepting tracks dropped from `LibraryTable`.
private struct PlaylistBranch: View {
    @Environment(SessionModel.self) private var model
    let nodes: [PlaylistNode]
    let parentId: String?

    var body: some View {
        ForEach(nodes) { node in
            if node.folder {
                DisclosureGroup {
                    PlaylistBranch(nodes: node.children ?? [], parentId: node.id)
                } label: {
                    PlaylistRow(node: node)
                }
                .tag(Scope.playlist(node.id))
            } else {
                PlaylistRow(node: node)
                    .tag(Scope.playlist(node.id))
            }
        }
        .onMove { source, destination in
            model.reorderPlaylists(parent: parentId, from: source, to: destination)
        }
    }
}

/// A sidebar playlist or folder. Editable playlists accept tracks dropped from
/// `LibraryTable`; reordering uses `ForEach.onMove` on the enclosing branch.
private struct PlaylistRow: View {
    @Environment(SessionModel.self) private var model
    let node: PlaylistNode
    @State private var targeted = false

    var body: some View {
        let sibs = model.playlistSiblings(of: node)
        let idx = sibs.firstIndex(where: { $0.id == node.id })
        let canMoveUp = (idx ?? 0) > 0
        let canMoveDown = idx.map { $0 + 1 < sibs.count } ?? false
        let folders = model.targetFolders(for: node)

        let row = Label(node.name, systemImage: node.folder ? "folder" : node.smart ? "gearshape" : "music.note.list")
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
            .contextMenu {
                if node.folder {
                    Button("New Playlist in “\(node.name)”…") { promptNewPlaylist(model, in: node) }
                } else if node.editable {
                    Button("Import Local Files into “\(node.name)”…") {
                        promptImportLocalFiles(model, into: node)
                    }
                }
                Button(node.folder ? "Rename Folder…" : "Rename Playlist…") {
                    promptRenamePlaylist(model, node)
                }
                Divider()
                Button("Move Up") { model.movePlaylist(node, direction: .up) }
                    .disabled(!canMoveUp)
                Button("Move Down") { model.movePlaylist(node, direction: .down) }
                    .disabled(!canMoveDown)
                Button("Move to Top") { model.movePlaylist(node, direction: .top) }
                    .disabled(!canMoveUp)
                Button("Move to Bottom") { model.movePlaylist(node, direction: .bottom) }
                    .disabled(!canMoveDown)
                if node.parent != nil || !folders.isEmpty {
                    Divider()
                    if node.parent != nil {
                        Button("Move to Top Level") { model.movePlaylist(node.id, parent: nil, before: nil) }
                    }
                    if !folders.isEmpty {
                        Menu("Move to Folder") {
                            ForEach(folders, id: \.id) { folder in
                                Button(folder.path) {
                                    model.movePlaylist(node.id, parent: folder.id, before: nil)
                                }
                            }
                        }
                    }
                }
                if node.editable {
                    Divider()
                    Button("Delete Playlist…") { confirmDeletePlaylist(model, node) }
                }
            }

        if node.editable {
            row
                .dropDestination(for: TrackDrop.self) { items, _ in
                    model.dropOnPlaylist(items, node.id)
                } isTargeted: {
                    targeted = $0
                }
                .background(targeted ? Color.accentColor.opacity(0.25) : .clear, in: .rect(cornerRadius: 4))
        } else {
            row
        }
    }
}

struct RekordboxBanner: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        HStack {
            Image(systemName: "exclamationmark.triangle.fill")
            Text(
                model.bypassRekordboxCheck
                    ? "Rekordbox is running (safety check bypassed). Writes may corrupt master.db."
                    : "Rekordbox is running. Quit it to make changes.")
            Spacer()
        }
        .font(.callout)
        .padding(.horizontal, 12)
        .padding(.vertical, 6)
        .foregroundStyle(.white)
        .background(model.bypassRekordboxCheck ? Color.red : Color.orange)
    }
}

/// Sets `NSWindow.contentMinSize` directly instead of `.frame(minWidth:)` on
/// `NavigationSplitView`, and works around a macOS 26/27 AppKit bug where
/// `.inspector` inside `NavigationSplitView` leaves its titlebar sections
/// unregistered at launch until a divider is dragged.
///
/// Putting `minWidth` on `NavigationSplitView` with an `.inspector` triggers a
/// `SplitViewChildController` Auto Layout constraint loop crash on macOS 27
/// when the window opens narrower than ~950pt.
///
/// Separately, on Retina displays the inspector's 0.5pt divider places
/// `NSWindowSectionController`'s trailing partition 0.5pt ahead of the split
/// wrappers' `splitFrame`, so the detail and inspector wrappers stay stranded
/// in `_pendingSplitViewItemRegistrationQueue` and the top toolbar glass bar
/// (`NSTitlebarBackgroundView`) stays blank until the user resizes a divider.
private struct WindowMinSize: NSViewRepresentable {
    let width: CGFloat
    let height: CGFloat

    func makeNSView(context: Context) -> View {
        View(size: NSSize(width: width, height: height))
    }

    func updateNSView(_ view: View, context: Context) {
        view.minSize = NSSize(width: width, height: height)
        view.apply()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: View, context: Context) -> CGSize? {
        .zero
    }

    final class View: NSView {
        var minSize: NSSize
        private var observers: [NSObjectProtocol] = []
        private var repairScheduled = false

        init(size: NSSize) {
            self.minSize = size
            super.init(frame: .zero)
        }

        required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

        override var intrinsicContentSize: NSSize {
            NSSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric)
        }

        override func viewWillMove(toWindow newWindow: NSWindow?) {
            if newWindow == nil {
                removeObservers()
            }
            super.viewWillMove(toWindow: newWindow)
        }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            apply()
            installTitlebarRepairIfNeeded()
        }

        func apply() {
            guard let window, window.contentMinSize != minSize else { return }
            window.contentMinSize = minSize
        }

        private func removeObservers() {
            for observer in observers {
                NotificationCenter.default.removeObserver(observer)
            }
            observers.removeAll()
        }

        private func installTitlebarRepairIfNeeded() {
            guard #available(macOS 26.0, *), let window else { return }
            removeObservers()
            let nc = NotificationCenter.default
            observers.append(
                nc.addObserver(
                    forName: NSSplitView.didResizeSubviewsNotification,
                    object: nil,
                    queue: .main
                ) { [weak self] _ in
                    MainActor.assumeIsolated {
                        self?.scheduleTitlebarRepair()
                    }
                })
            observers.append(
                nc.addObserver(
                    forName: NSWindow.didBecomeKeyNotification,
                    object: window,
                    queue: .main
                ) { [weak self] _ in
                    MainActor.assumeIsolated {
                        self?.scheduleTitlebarRepair()
                    }
                })
            scheduleTitlebarRepair()
        }

        private func scheduleTitlebarRepair() {
            guard !repairScheduled else { return }
            repairScheduled = true
            DispatchQueue.main.async { [weak self] in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.repairScheduled = false
                    guard let window = self.window else { return }
                    Self.repairTitlebarSplitRegistrations(in: window)
                }
            }
        }

        private static func safeValue(_ object: NSObject, forKey key: String) -> Any? {
            if object.responds(to: Selector((key)))
                || class_getInstanceVariable(type(of: object), key) != nil
            {
                return object.value(forKey: key)
            }
            return nil
        }

        private static func findTitlebarContainer(in root: NSView) -> NSView? {
            if String(describing: type(of: root)) == "NSTitlebarContainerView" {
                return root
            }
            for subview in root.subviews {
                if let match = findTitlebarContainer(in: subview) {
                    return match
                }
            }
            return nil
        }

        private static func repairTitlebarSplitRegistrations(in window: NSWindow) {
            guard let root = window.contentView?.superview,
                let tbc = findTitlebarContainer(in: root),
                let sc = safeValue(tbc, forKey: "_windowSectionController") as? NSObject,
                let controllers = safeValue(sc, forKey: "contentControllers") as? [NSObject],
                controllers.count >= 3
            else { return }

            let setSplitAdapter = Selector(("setSplitViewItemTrackingAdapter:"))
            let setScrollAdapter = Selector(("setScrollViewTrackingAdapter:"))
            let removePending = Selector(("_removePendingSplitViewItemRegistration:"))
            let updateAdjacency = Selector(("_updateControllersAdjacencyState"))
            let updateSection = Selector(("updateSectionStateIfNeeded"))
            let updateState = Selector(("updateStateIfNeeded"))

            let pending =
                (safeValue(sc, forKey: "_pendingSplitViewItemRegistrationQueue") as? NSSet)?
                .allObjects as? [NSView] ?? []

            var changed = false
            if !pending.isEmpty {
                for cc in controllers {
                    guard safeValue(cc, forKey: "splitViewItemTrackingAdapter") == nil,
                        cc.responds(to: setSplitAdapter),
                        let leadItem = safeValue(cc, forKey: "leadingItem") as? NSObject,
                        let trailItem = safeValue(cc, forKey: "trailingItem") as? NSObject,
                        let lead = safeValue(leadItem, forKey: "_visualPartitionPosition") as? CGFloat,
                        let trail = safeValue(trailItem, forKey: "_visualPartitionPosition") as? CGFloat,
                        trail - lead > 1
                    else { continue }

                    if let match = pending.first(where: { view in
                        guard let frame = (safeValue(view, forKey: "splitFrame") as? NSValue)?.rectValue else {
                            return false
                        }
                        return abs(frame.minX - lead) <= 1.0 && abs(frame.maxX - trail) <= 1.0
                    }) {
                        cc.setValue(match, forKey: "splitViewItemTrackingAdapter")
                        if sc.responds(to: removePending) {
                            sc.perform(removePending, with: match)
                        }
                        changed = true
                    }
                }
            }

            // When the inspector closes and reopens, the detail section can keep a stale
            // scrollViewTrackingAdapter from when it spanned full width, suppressing the
            // extended titlebar background pocket across detail + inspector.
            let detailController = controllers[1]
            if let trailingWidth = safeValue(detailController, forKey: "trailingNeighborInspectorWidth") as? CGFloat,
                trailingWidth > 0,
                safeValue(detailController, forKey: "scrollViewTrackingAdapter") != nil,
                detailController.responds(to: setScrollAdapter)
            {
                detailController.setValue(nil, forKey: "scrollViewTrackingAdapter")
                changed = true
            }

            guard changed else { return }
            if sc.responds(to: updateAdjacency) { sc.perform(updateAdjacency) }
            for cc in controllers where cc.responds(to: updateSection) {
                cc.perform(updateSection)
            }
            if sc.responds(to: updateState) { sc.perform(updateState) }
            tbc.needsLayout = true
            tbc.layoutSubtreeIfNeeded()
        }
    }
}
