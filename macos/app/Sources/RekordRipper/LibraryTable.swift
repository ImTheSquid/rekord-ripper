import AppKit
import SwiftUI

struct TableTrack: Identifiable {
    let position: Int
    let track: Track

    var id: Track.ID { track.id }
    var title: String { track.title }
    var artist: String { track.artist }
    var bpmValue: Double { track.bpmValue }
    var key: String { track.key }
    var lengthSort: Int64 { track.lengthSort }
    var sourceText: String { track.sourceText }
    var cueCount: Int64 { track.cueCount }
}

struct SavedSort: Codable, Equatable {
    let column: String
    let forward: Bool

    init(column: String, order: SortOrder) {
        self.column = column
        self.forward = order == .forward
    }

    var sortOrder: SortOrder { forward ? .forward : .reverse }

    var trackComparator: KeyPathComparator<TableTrack>? {
        switch column {
        case "position": KeyPathComparator(\TableTrack.position, order: sortOrder)
        case "title": KeyPathComparator(\TableTrack.title, order: sortOrder)
        case "artist": KeyPathComparator(\TableTrack.artist, order: sortOrder)
        case "bpm": KeyPathComparator(\TableTrack.bpmValue, order: sortOrder)
        case "key": KeyPathComparator(\TableTrack.key, order: sortOrder)
        case "time": KeyPathComparator(\TableTrack.lengthSort, order: sortOrder)
        case "source": KeyPathComparator(\TableTrack.sourceText, order: sortOrder)
        case "cues": KeyPathComparator(\TableTrack.cueCount, order: sortOrder)
        default: nil
        }
    }
}

struct LibraryTable: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        let discoveryKey = model.scope == .discovery ? model.discovery.visibleRows.map(\.key) : []
        TrackTableViewRepresentable(
            model: model,
            scope: model.scope,
            visibleRevision: model.visibleRevision,
            discoveryKeys: discoveryKey,
            upgradeRevision: model.upgradeRevision,
            artworkRevision: ArtworkClock.shared.revision,
            savedSorts: model.activeSavedSorts,
            selection: model.selection
        )
        .frame(minWidth: 0, maxWidth: .infinity, minHeight: 0, maxHeight: .infinity)
        .ignoresSafeArea(.container, edges: .top)
    }
}

/// Virtualized AppKit `NSTableView` backing `LibraryTable`. Only instantiates
/// cells for the visible viewport, so switching between multi-thousand-track
/// playlists is O(visible rows) with no SwiftUI diffing or reentrancy warnings.
private struct TrackTableViewRepresentable: NSViewRepresentable {
    let model: SessionModel
    let scope: Scope
    let visibleRevision: UInt64
    let discoveryKeys: [String]
    let upgradeRevision: UInt64
    let artworkRevision: UInt64
    let savedSorts: [SavedSort]
    let selection: Set<Track.ID>

    func makeCoordinator() -> Coordinator { Coordinator(model: model) }

    func makeNSView(context: Context) -> NSScrollView {
        context.coordinator.makeScrollView()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: NSScrollView, context: Context) -> CGSize? {
        proposal.replacingUnspecifiedDimensions(by: CGSize(width: 600, height: 400))
    }

    func updateNSView(_ scrollView: NSScrollView, context: Context) {
        context.coordinator.update(
            model: model,
            scope: scope,
            visibleRevision: visibleRevision,
            discoveryKeys: discoveryKeys,
            upgradeRevision: upgradeRevision,
            artworkRevision: artworkRevision,
            savedSorts: savedSorts,
            selection: selection
        )
    }

    @MainActor
    final class Coordinator: NSObject, NSTableViewDataSource, NSTableViewDelegate {
        private enum Col: String, CaseIterable {
            case position, artwork, title, artist, bpm, key, time, source, cues, upgrade
            var identifier: NSUserInterfaceItemIdentifier { NSUserInterfaceItemIdentifier(rawValue) }
        }

        private var model: SessionModel
        private weak var tableView: TrackNSTableView?
        private var positionColumn: NSTableColumn?
        private var artworkColumnIndex: Int = 1
        private var upgradeColumnIndex: Int = 9

        private var rows: [TableTrack] = []
        private var rowIndicesByID: [Track.ID: [Int]] = [:]

        private var lastScope: Scope?
        private var lastVisibleRevision: UInt64 = .max
        private var lastDiscoveryKeys: [String] = []
        private var lastUpgradeRevision: UInt64 = .max
        private var lastArtworkRevision: UInt64 = .max
        private var lastSavedSorts: [SavedSort] = []
        private var lastSelection: Set<Track.ID> = []

        private var syncingSort = false
        private var syncingSelection = false

        init(model: SessionModel) {
            self.model = model
        }

        func makeScrollView() -> NSScrollView {
            let table = TrackNSTableView()
            table.coordinator = self
            table.style = .inset
            table.rowHeight = 24
            table.usesAutomaticRowHeights = false
            table.usesAlternatingRowBackgroundColors = true
            table.allowsMultipleSelection = true
            table.allowsEmptySelection = true
            table.allowsColumnReordering = false
            table.allowsColumnResizing = true
            table.intercellSpacing = NSSize(width: 8, height: 2)
            table.columnAutoresizingStyle = .sequentialColumnAutoresizingStyle
            table.target = self
            table.doubleAction = #selector(handleDoubleClick)
            table.registerForDraggedTypes([.string, .fileURL])
            table.setDraggingSourceOperationMask(.copy, forLocal: true)

            let specs: [(Col, String, CGFloat, CGFloat, CGFloat?, Bool)] = [
                (.position, "#", 40, 32, 56, true),
                (.artwork, "", 24, 24, 24, false),
                (.title, "Title", 280, 160, nil, true),
                (.artist, "Artist", 180, 100, nil, true),
                (.bpm, "BPM", 68, 56, 92, true),
                (.key, "Key", 40, 36, 64, true),
                (.time, "Time", 48, 44, 72, true),
                (.source, "Source", 90, 64, 140, true),
                (.cues, "Cues", 48, 40, 72, true),
                (.upgrade, "Upgrade", 220, 120, nil, false),
            ]
            for (idx, (col, title, width, minW, maxW, sortable)) in specs.enumerated() {
                let c = NSTableColumn(identifier: col.identifier)
                c.title = title
                c.width = width
                c.minWidth = minW
                if let maxW { c.maxWidth = maxW }
                if col == .artwork {
                    c.resizingMask = []
                    artworkColumnIndex = idx
                }
                if col == .position || col == .bpm || col == .time {
                    c.headerCell.alignment = .right
                }
                if sortable {
                    c.sortDescriptorPrototype = NSSortDescriptor(key: col.rawValue, ascending: true)
                }
                if col == .position { positionColumn = c }
                if col == .upgrade { upgradeColumnIndex = idx }
                table.addTableColumn(c)
            }

            table.dataSource = self
            table.delegate = self
            tableView = table

            let scroll = TrackScrollView()
            scroll.documentView = table
            scroll.hasVerticalScroller = true
            scroll.hasHorizontalScroller = true
            scroll.autohidesScrollers = true
            scroll.drawsBackground = false
            scroll.setContentHuggingPriority(.defaultLow, for: .horizontal)
            scroll.setContentHuggingPriority(.defaultLow, for: .vertical)
            scroll.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            scroll.setContentCompressionResistancePriority(.defaultLow, for: .vertical)
            return scroll
        }

        func update(
            model: SessionModel,
            scope: Scope,
            visibleRevision: UInt64,
            discoveryKeys: [String],
            upgradeRevision: UInt64,
            artworkRevision: UInt64,
            savedSorts: [SavedSort],
            selection: Set<Track.ID>
        ) {
            self.model = model
            guard let table = tableView else { return }

            let scopeChanged = lastScope != scope
            let isPlaylist = model.activePlaylistID != nil
            if let pos = positionColumn, pos.isHidden == isPlaylist {
                pos.isHidden = !isPlaylist
            }

            let dataChanged =
                scopeChanged
                || lastVisibleRevision != visibleRevision
                || (scope == .discovery && lastDiscoveryKeys != discoveryKeys)
            let sortChanged = lastSavedSorts != savedSorts

            if scopeChanged || sortChanged {
                syncingSort = true
                table.sortDescriptors = savedSorts.map {
                    NSSortDescriptor(key: $0.column, ascending: $0.forward)
                }
                syncingSort = false
            }

            if dataChanged || sortChanged {
                lastScope = scope
                lastVisibleRevision = visibleRevision
                lastDiscoveryKeys = discoveryKeys
                lastSavedSorts = savedSorts
                lastUpgradeRevision = upgradeRevision
                lastArtworkRevision = artworkRevision
                rebuildRows(savedSorts: savedSorts)
                table.reloadData()
                applySelection(selection, to: table)
                if scopeChanged, !rows.isEmpty {
                    table.scrollRowToVisible(0)
                }
                return
            }

            if lastArtworkRevision != artworkRevision {
                lastArtworkRevision = artworkRevision
                let visible = table.rows(in: table.visibleRect)
                if visible.length > 0 {
                    let rowIndexes = IndexSet(integersIn: visible.location..<(visible.location + visible.length))
                    table.reloadData(forRowIndexes: rowIndexes, columnIndexes: IndexSet(integer: artworkColumnIndex))
                }
            }

            if lastUpgradeRevision != upgradeRevision {
                lastUpgradeRevision = upgradeRevision
                let visible = table.rows(in: table.visibleRect)
                if visible.length > 0 {
                    let rowIndexes = IndexSet(integersIn: visible.location..<(visible.location + visible.length))
                    table.reloadData(forRowIndexes: rowIndexes, columnIndexes: IndexSet(integer: upgradeColumnIndex))
                }
            }

            if lastSelection != selection {
                applySelection(selection, to: table)
            }
        }

        private func rebuildRows(savedSorts: [SavedSort]) {
            rows = model.sortedTableTracks(savedSorts: savedSorts)
            var indices: [Track.ID: [Int]] = [:]
            indices.reserveCapacity(rows.count)
            for (i, r) in rows.enumerated() {
                indices[r.id, default: []].append(i)
            }
            rowIndicesByID = indices
        }

        private func applySelection(_ selection: Set<Track.ID>, to table: NSTableView) {
            lastSelection = selection
            var indexes = IndexSet()
            for id in selection {
                for i in rowIndicesByID[id] ?? [] { indexes.insert(i) }
            }
            guard indexes != table.selectedRowIndexes else { return }
            syncingSelection = true
            table.selectRowIndexes(indexes, byExtendingSelection: false)
            syncingSelection = false
        }

        // MARK: NSTableViewDataSource

        func numberOfRows(in _: NSTableView) -> Int { rows.count }

        func tableView(_ tableView: NSTableView, sortDescriptorsDidChange _: [NSSortDescriptor]) {
            guard !syncingSort else { return }
            let newSorts = tableView.sortDescriptors.compactMap { desc -> SavedSort? in
                guard let key = desc.key else { return nil }
                return SavedSort(column: key, order: desc.ascending ? .forward : .reverse)
            }
            model.activeSavedSorts = newSorts
            lastSavedSorts = model.activeSavedSorts
            rebuildRows(savedSorts: lastSavedSorts)
            tableView.reloadData()
            applySelection(model.selection, to: tableView)
        }

        func tableView(_: NSTableView, pasteboardWriterForRow row: Int) -> (any NSPasteboardWriting)? {
            guard row >= 0, row < rows.count else { return nil }
            let item = NSPasteboardItem()
            item.setString(TrackDrop.prefix + rows[row].id, forType: .string)
            return item
        }

        func tableView(
            _ tableView: NSTableView,
            validateDrop info: any NSDraggingInfo,
            proposedRow row: Int,
            proposedDropOperation _: NSTableView.DropOperation
        ) -> NSDragOperation {
            guard row >= 0, row < rows.count else { return [] }
            guard !extractDrops(from: info.draggingPasteboard).isEmpty else { return [] }
            tableView.setDropRow(row, dropOperation: .on)
            return .copy
        }

        func tableView(
            _: NSTableView,
            acceptDrop info: any NSDraggingInfo,
            row: Int,
            dropOperation _: NSTableView.DropOperation
        ) -> Bool {
            guard row >= 0, row < rows.count else { return false }
            let drops = extractDrops(from: info.draggingPasteboard)
            guard !drops.isEmpty else { return false }
            model.drop(drops, on: rows[row].id)
            return true
        }

        private func extractDrops(from pasteboard: NSPasteboard) -> [TrackDrop] {
            var drops: [TrackDrop] = []
            for item in pasteboard.pasteboardItems ?? [] {
                if let text = item.string(forType: .string), text.hasPrefix(TrackDrop.prefix) {
                    drops.append(.track(String(text.dropFirst(TrackDrop.prefix.count))))
                } else if let raw = item.string(forType: .fileURL), let url = URL(string: raw), url.isFileURL {
                    drops.append(.file(url))
                }
            }
            return drops
        }

        // MARK: NSTableViewDelegate

        func tableViewSelectionDidChange(_ notification: Notification) {
            guard !syncingSelection, let table = notification.object as? NSTableView else { return }
            var selected = Set<Track.ID>()
            selected.reserveCapacity(table.selectedRowIndexes.count)
            for idx in table.selectedRowIndexes where idx < rows.count {
                selected.insert(rows[idx].id)
            }
            lastSelection = selected
            if model.selection != selected {
                model.selection = selected
            }
        }

        func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
            guard let id = tableColumn?.identifier, let col = Col(rawValue: id.rawValue), row < rows.count else {
                return nil
            }
            let item = rows[row]
            let t = item.track

            switch col {
            case .position:
                let cell = reuseTextCell(
                    in: tableView, id: id, alignment: .right, monospaced: true, color: .secondaryLabelColor)
                cell.textField?.stringValue = "\(item.position)"
                return cell
            case .artwork:
                let cell =
                    (tableView.makeView(withIdentifier: id, owner: nil) as? ArtworkCellView)
                    ?? {
                        let v = ArtworkCellView()
                        v.identifier = id
                        return v
                    }()
                let scale = tableView.window?.backingScaleFactor ?? 2
                cell.configure(path: t.artworkPath, pixels: Int(20 * scale), revision: lastArtworkRevision)
                return cell
            case .title:
                let cell =
                    (tableView.makeView(withIdentifier: id, owner: nil) as? TitleCellView)
                    ?? {
                        let v = TitleCellView()
                        v.identifier = id
                        return v
                    }()
                cell.configure(title: t.displayTitle, missing: t.missing)
                return cell
            case .artist:
                let cell = reuseTextCell(in: tableView, id: id, alignment: .left, monospaced: false, color: .labelColor)
                cell.textField?.stringValue = t.artist
                return cell
            case .bpm:
                let cell = reuseTextCell(in: tableView, id: id, alignment: .right, monospaced: true, color: .labelColor)
                cell.textField?.stringValue = t.bpmText
                return cell
            case .key:
                let cell = reuseTextCell(in: tableView, id: id, alignment: .left, monospaced: false, color: .labelColor)
                cell.textField?.stringValue = t.key
                return cell
            case .time:
                let cell = reuseTextCell(in: tableView, id: id, alignment: .right, monospaced: true, color: .labelColor)
                cell.textField?.stringValue = t.lengthText
                return cell
            case .source:
                let cell =
                    (tableView.makeView(withIdentifier: id, owner: nil) as? SourceCellView)
                    ?? {
                        let v = SourceCellView()
                        v.identifier = id
                        return v
                    }()
                cell.configure(track: t)
                return cell
            case .cues:
                let cell =
                    (tableView.makeView(withIdentifier: id, owner: nil) as? CuesCellView)
                    ?? {
                        let v = CuesCellView()
                        v.identifier = id
                        return v
                    }()
                cell.configure(cueCount: t.cueCount, locked: t.locked)
                return cell
            case .upgrade:
                let cell =
                    (tableView.makeView(withIdentifier: id, owner: nil) as? UpgradeCellView)
                    ?? {
                        let v = UpgradeCellView()
                        v.identifier = id
                        return v
                    }()
                cell.configure(upgrade: model.upgrade(for: t.id))
                return cell
            }
        }

        private func reuseTextCell(
            in tableView: NSTableView,
            id: NSUserInterfaceItemIdentifier,
            alignment: NSTextAlignment,
            monospaced: Bool,
            color: NSColor
        ) -> NSTableCellView {
            if let existing = tableView.makeView(withIdentifier: id, owner: nil) as? NSTableCellView {
                return existing
            }
            let cell = NSTableCellView()
            cell.identifier = id
            let tf = NSTextField(labelWithString: "")
            tf.lineBreakMode = .byTruncatingTail
            tf.alignment = alignment
            tf.textColor = color
            tf.font =
                monospaced
                ? NSFont.monospacedDigitSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
                : NSFont.systemFont(ofSize: NSFont.systemFontSize)
            tf.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(tf)
            cell.textField = tf
            NSLayoutConstraint.activate([
                tf.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 2),
                tf.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -2),
                tf.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
            ])
            return cell
        }

        // MARK: Actions & Context Menu

        @objc private func handleDoubleClick() {
            guard let table = tableView, table.clickedRow >= 0, table.clickedRow < rows.count else { return }
            let track = rows[table.clickedRow].track
            if track.origin != .stream && !track.missing {
                model.openInDeck(track.id)
            } else {
                model.inspectorShown = true
            }
        }

        func handleDeleteKey() -> Bool {
            guard model.editablePlaylist != nil, !model.selection.isEmpty else { return false }
            model.removeFromPlaylist(model.selection)
            return true
        }

        func contextMenu(forClickedRow clickedRow: Int) -> NSMenu? {
            guard let table = tableView else { return nil }
            let targetIndexes: IndexSet
            if clickedRow >= 0, clickedRow < rows.count {
                targetIndexes =
                    table.selectedRowIndexes.contains(clickedRow)
                    ? table.selectedRowIndexes
                    : IndexSet(integer: clickedRow)
            } else {
                targetIndexes = table.selectedRowIndexes
            }
            let ids = Set(targetIndexes.compactMap { $0 < rows.count ? rows[$0].id : nil })
            guard !ids.isEmpty else { return nil }

            let menu = NSMenu()
            if ids.count == 1, let singleId = ids.first, let t = model.track(singleId),
                t.origin != .stream && !t.missing
            {
                menu.addItem(
                    ClosureMenuItem(title: "Open in Beat Grid Deck") { [model] in
                        model.openInDeck(singleId)
                    })
            }
            let analyzeItem = NSMenuItem(
                title: ids.count == 1 ? "Analyze Beat Grid (PhaseIt)" : "Analyze \(ids.count) Tracks (PhaseIt)",
                action: nil,
                keyEquivalent: ""
            )
            let analyzeSub = NSMenu()
            for mode in PhaseItMode.allCases {
                analyzeSub.addItem(
                    ClosureMenuItem(title: "\(mode.description)…") { [model] in
                        model.analyzeTracks(ids, mode: mode)
                    })
            }
            analyzeItem.submenu = analyzeSub
            menu.addItem(analyzeItem)

            let targetTracks = ids.compactMap { model.track($0) }
            let canLock = targetTracks.contains { !$0.locked }
            let canUnlock = targetTracks.contains { $0.locked }
            let lockItem = NSMenuItem(title: "Analysis Lock", action: nil, keyEquivalent: "")
            let lockSub = NSMenu()
            lockSub.autoenablesItems = false
            let doLock = ClosureMenuItem(title: "Lock") { [model] in
                model.setTracksLocked(ids, locked: true)
            }
            doLock.isEnabled = canLock
            let doUnlock = ClosureMenuItem(title: "Unlock") { [model] in
                model.setTracksLocked(ids, locked: false)
            }
            doUnlock.isEnabled = canUnlock
            lockSub.addItem(doLock)
            lockSub.addItem(doUnlock)
            lockItem.submenu = lockSub
            menu.addItem(lockItem)

            menu.addItem(.separator())

            let missingRelocate = ids.compactMap { model.track($0) }.filter { $0.origin != .stream && $0.missing }
            if ids.count == 1, let single = missingRelocate.first {
                menu.addItem(
                    ClosureMenuItem(title: "Relocate…") { [model] in
                        promptRelocateTrack(model, track: single)
                    })
            }
            if !missingRelocate.isEmpty {
                let missingIDs = missingRelocate.map(\.id)
                menu.addItem(
                    ClosureMenuItem(
                        title: missingIDs.count == 1
                            ? "Auto Relocate Missing File…"
                            : "Auto Relocate \(missingIDs.count) Missing Files…"
                    ) { [model] in
                        promptAutoRelocate(model, ids: missingIDs)
                    })
            }

            menu.addItem(
                ClosureMenuItem(
                    title: ids.count == 1 ? "Find Better Copies" : "Find Better Copies for \(ids.count) Tracks"
                ) { [model] in
                    model.findBetterCopies(ids)
                })
            menu.addItem(
                ClosureMenuItem(
                    title: ids.count == 1 ? "Fetch Cover Art…" : "Fetch Cover Art for \(ids.count) Tracks…"
                ) { [model] in
                    model.fetchCovers(for: ids, includeExisting: ids.count == 1)
                })
            let menuTracks = ids.compactMap { model.track($0) }.sorted { $0.displayTitle < $1.displayTitle }
            let selectedWithArt = menuTracks.filter { $0.artworkPath != nil }
            if ids.count == 1, let single = menuTracks.first, single.artworkPath != nil {
                menu.addItem(
                    ClosureMenuItem(title: "Copy Cover Art") { [model] in
                        model.rememberCoverArtSource(single.id)
                    })
            }
            if ids.count > 1, !selectedWithArt.isEmpty {
                let copyArtItem = NSMenuItem(title: "Copy Cover Art From", action: nil, keyEquivalent: "")
                let sub = NSMenu()
                for src in selectedWithArt {
                    let item = ClosureMenuItem(title: src.displayTitle) { [model] in
                        model.copyCoverArt(from: src.id, to: ids)
                    }
                    item.isEnabled = model.deckCanWrite && !model.coverCopyBusy
                    sub.addItem(item)
                }
                sub.autoenablesItems = false
                copyArtItem.submenu = sub
                menu.addItem(copyArtItem)
            }
            if let copied = model.copiedArtworkTrack {
                let pasteTargets = ids.filter { $0 != copied.id }
                if !pasteTargets.isEmpty {
                    let pasteItem = ClosureMenuItem(title: "Paste Cover Art from “\(copied.displayTitle)”") { [model] in
                        model.copyCoverArt(from: copied.id, to: pasteTargets)
                    }
                    pasteItem.isEnabled = model.deckCanWrite && !model.coverCopyBusy
                    menu.addItem(pasteItem)
                }
            }
            menu.addItem(.separator())

            let addItem = NSMenuItem(title: "Add to Playlist", action: nil, keyEquivalent: "")
            addItem.submenu = buildPlaylistSubmenu(nodes: model.playlists, ids: ids)
            menu.addItem(addItem)

            if let playlist = model.editablePlaylist {
                menu.addItem(
                    ClosureMenuItem(title: "Remove from \(playlist.name)") { [model] in
                        model.removeFromPlaylist(ids)
                    })
            }
            menu.addItem(
                ClosureMenuItem(title: "Delete from Library…") { [model] in
                    confirmDeleteTracks(model, ids)
                })

            menu.addItem(.separator())
            menu.addItem(ClosureMenuItem(title: "Copy Artist and Title") { [model] in model.copy(ids, .both) })
            menu.addItem(ClosureMenuItem(title: "Copy Title") { [model] in model.copy(ids, .title) })
            menu.addItem(ClosureMenuItem(title: "Copy Artist") { [model] in model.copy(ids, .artist) })

            if model.scope == .discovery, let state = model.discovery.state {
                let discoveryRows = model.discovery.rows(forTrackIDs: ids)
                if !discoveryRows.isEmpty {
                    menu.addItem(.separator())
                    appendDiscoveryReviewItems(to: menu, model: model.discovery, rows: discoveryRows, state: state)
                }
            }
            return menu
        }

        private func buildPlaylistSubmenu(nodes: [PlaylistNode], ids: Set<Track.ID>) -> NSMenu {
            let sub = NSMenu()
            for node in nodes {
                if node.folder {
                    let item = NSMenuItem(title: node.name, action: nil, keyEquivalent: "")
                    item.submenu = buildPlaylistSubmenu(nodes: node.children ?? [], ids: ids)
                    sub.addItem(item)
                } else if node.editable {
                    sub.addItem(
                        ClosureMenuItem(title: node.name) { [model] in
                            model.addToPlaylist(node.id, ids)
                        })
                }
            }
            return sub
        }

        private func appendDiscoveryReviewItems(
            to menu: NSMenu,
            model discovery: DiscoveryModel,
            rows: [DiscoverySnapshot.Row],
            state: DiscoverySnapshot
        ) {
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

            var addedPrior = false
            if !ids.isEmpty {
                menu.addItem(
                    ClosureMenuItem(title: ids.count == 1 ? "Refresh Offers" : "Refresh Offers (\(ids.count))") {
                        discovery.refreshOffers(rows)
                    })
                addedPrior = true
            }
            if rows.count == 1, let row = rows.first, let id = row.requestID {
                menu.addItem(
                    ClosureMenuItem(title: "Edit Search Title…") {
                        promptDiscoveryField(
                            title: "Edit Search Title", placeholder: "Search title", initial: row.title
                        ) {
                            discovery.send("edit", ["id": id, "title": $0])
                        }
                    })
                menu.addItem(
                    ClosureMenuItem(title: "Match Local File…") {
                        discovery.openMatchPicker(for: row)
                    })
                addedPrior = true
            }
            if !acceptRows.isEmpty {
                menu.addItem(
                    ClosureMenuItem(
                        title: acceptRows.count == 1 ? "Confirm Match" : "Confirm \(acceptRows.count) Matches"
                    ) {
                        discovery.acceptMatches(acceptRows)
                    })
                addedPrior = true
            }
            if !matchRows.isEmpty {
                menu.addItem(
                    ClosureMenuItem(
                        title: matchRows.count == 1 ? "Dismiss Candidate" : "Dismiss \(matchRows.count) Candidates"
                    ) {
                        discovery.dismissMatches(matchRows)
                    })
                addedPrior = true
            }
            if !pickRows.isEmpty {
                menu.addItem(
                    ClosureMenuItem(
                        title: pickRows.count == 1 ? "Mark Manual Only" : "Mark \(pickRows.count) Manual Only"
                    ) {
                        discovery.toggleManual(pickRows, toManual: true, state: state)
                    })
                addedPrior = true
            }
            if !nonPickRows.isEmpty {
                menu.addItem(
                    ClosureMenuItem(
                        title: nonPickRows.count == 1 ? "Include in Batch" : "Include \(nonPickRows.count) in Batch"
                    ) {
                        discovery.toggleManual(nonPickRows, toManual: false, state: state)
                    })
                addedPrior = true
            }
            if !filingRows.isEmpty {
                menu.addItem(
                    ClosureMenuItem(
                        title: filingRows.count == 1 ? "Approve Filing" : "Approve Filing (\(filingRows.count))"
                    ) {
                        discovery.approveFiling(filingRows)
                    })
                addedPrior = true
            }
            if addedPrior { menu.addItem(.separator()) }
            menu.addItem(
                ClosureMenuItem(
                    title: allExcluded
                        ? (rows.count == 1 ? "Restore Discovery" : "Restore \(rows.count) Items")
                        : (rows.count == 1 ? "Exclude" : "Exclude \(rows.count) Items")
                ) {
                    discovery.toggleExclude(rows)
                })
        }
    }
}

private final class TrackScrollView: NSScrollView {
    override var intrinsicContentSize: NSSize {
        NSSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric)
    }
}

private final class TrackNSTableView: NSTableView {
    weak var coordinator: TrackTableViewRepresentable.Coordinator?

    override func keyDown(with event: NSEvent) {
        if let chars = event.charactersIgnoringModifiers,
            chars == "\u{7F}" || chars == UnicodeScalar(NSDeleteFunctionKey).map(String.init)
        {
            if coordinator?.handleDeleteKey() == true { return }
        }
        super.keyDown(with: event)
    }

    override func menu(for event: NSEvent) -> NSMenu? {
        let point = convert(event.locationInWindow, from: nil)
        return coordinator?.contextMenu(forClickedRow: row(at: point))
    }
}

@MainActor
private final class ClosureMenuItem: NSMenuItem {
    private let handler: @MainActor () -> Void

    init(title: String, handler: @escaping @MainActor () -> Void) {
        self.handler = handler
        super.init(title: title, action: #selector(invoke), keyEquivalent: "")
        target = self
    }

    required init(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    @objc private func invoke() { handler() }
}

// MARK: - Lightweight Reusable AppKit Cells

private final class ArtworkCellView: NSTableCellView {
    private let box = NSView()
    private let thumb = NSImageView()
    private let note = NSImageView()
    private var currentPath: String?
    private var currentRevision: UInt64 = .max
    private var loadTask: Task<Void, Never>?

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        box.wantsLayer = true
        box.layer?.cornerRadius = 3
        box.layer?.masksToBounds = true
        box.layer?.backgroundColor = NSColor.quaternaryLabelColor.cgColor
        box.translatesAutoresizingMaskIntoConstraints = false

        thumb.imageScaling = .scaleProportionallyUpOrDown
        thumb.translatesAutoresizingMaskIntoConstraints = false

        note.image = NSImage(systemSymbolName: "music.note", accessibilityDescription: nil)
        note.contentTintColor = .secondaryLabelColor
        note.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 8, weight: .regular)
        note.translatesAutoresizingMaskIntoConstraints = false

        addSubview(box)
        box.addSubview(note)
        box.addSubview(thumb)
        NSLayoutConstraint.activate([
            box.widthAnchor.constraint(equalToConstant: 20),
            box.heightAnchor.constraint(equalToConstant: 20),
            box.centerXAnchor.constraint(equalTo: centerXAnchor),
            box.centerYAnchor.constraint(equalTo: centerYAnchor),
            thumb.leadingAnchor.constraint(equalTo: box.leadingAnchor),
            thumb.trailingAnchor.constraint(equalTo: box.trailingAnchor),
            thumb.topAnchor.constraint(equalTo: box.topAnchor),
            thumb.bottomAnchor.constraint(equalTo: box.bottomAnchor),
            note.centerXAnchor.constraint(equalTo: box.centerXAnchor),
            note.centerYAnchor.constraint(equalTo: box.centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(path: String?, pixels: Int, revision: UInt64) {
        if currentPath == path && currentRevision == revision && (path == nil || thumb.image != nil) { return }
        loadTask?.cancel()
        loadTask = nil
        currentPath = path
        currentRevision = revision
        guard let path else {
            thumb.image = nil
            note.isHidden = false
            return
        }
        if let hit = Artwork.cached(path, pixels: pixels) {
            thumb.image = NSImage(cgImage: hit, size: NSSize(width: 20, height: 20))
            note.isHidden = true
            return
        }
        thumb.image = nil
        note.isHidden = false
        loadTask = Task { [weak self] in
            let image = await Artwork.thumbnail(path, pixels: pixels)
            guard !Task.isCancelled, let self, self.currentPath == path, self.currentRevision == revision else {
                return
            }
            if let image {
                self.thumb.image = NSImage(cgImage: image, size: NSSize(width: 20, height: 20))
                self.note.isHidden = true
            }
        }
    }
}

private final class TitleCellView: NSTableCellView {
    private let icon = NSImageView()
    private let label = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        icon.image = NSImage(systemSymbolName: "exclamationmark.circle", accessibilityDescription: "File missing")
        icon.contentTintColor = .systemOrange
        icon.toolTip = "File missing"
        icon.setContentHuggingPriority(.required, for: .horizontal)

        label.lineBreakMode = .byTruncatingTail
        label.font = NSFont.systemFont(ofSize: NSFont.systemFontSize)
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        textField = label

        let stack = NSStackView(views: [icon, label])
        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 4
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            stack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(title: String, missing: Bool) {
        icon.isHidden = !missing
        label.stringValue = title
        label.textColor = missing ? .secondaryLabelColor : .labelColor
    }
}

private final class SourceCellView: NSTableCellView {
    private let icon = NSImageView()
    private let label = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        icon.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 10, weight: .regular)
        icon.setContentHuggingPriority(.required, for: .horizontal)

        label.lineBreakMode = .byTruncatingTail
        label.font = NSFont.systemFont(ofSize: NSFont.smallSystemFontSize)
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        let stack = NSStackView(views: [icon, label])
        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 4
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            stack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(track: Track) {
        switch track.origin {
        case .stream:
            icon.image = NSImage(systemSymbolName: "dot.radiowaves.left.and.right", accessibilityDescription: nil)
            icon.toolTip = "Streamed: \(track.fileType)"
            icon.isHidden = false
        case .cloud:
            icon.image = NSImage(systemSymbolName: "icloud", accessibilityDescription: nil)
            icon.toolTip = "Cloud Library Sync"
            icon.isHidden = false
        case .local:
            icon.isHidden = true
            icon.toolTip = nil
        }
        label.stringValue = track.fileType
        label.textColor =
            switch track.lossless {
            case true?: .systemGreen
            case false?: .systemOrange
            case nil: .secondaryLabelColor
            }
    }
}

private final class CuesCellView: NSTableCellView {
    private let label = NSTextField(labelWithString: "")
    private let lock = NSImageView()

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        label.font = NSFont.monospacedDigitSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
        label.lineBreakMode = .byClipping
        textField = label

        lock.image = NSImage(systemSymbolName: "lock.fill", accessibilityDescription: "Locked")
        lock.contentTintColor = .secondaryLabelColor
        lock.symbolConfiguration = NSImage.SymbolConfiguration(pointSize: 9, weight: .regular)
        lock.setContentHuggingPriority(.required, for: .horizontal)

        let stack = NSStackView(views: [label, lock])
        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 2
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            stack.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -2),
            stack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(cueCount: Int64, locked: Bool) {
        label.stringValue = cueCount > 0 ? "\(cueCount)" : "—"
        lock.isHidden = !locked
    }
}

private final class UpgradeCellView: NSTableCellView {
    private let spinner = NSProgressIndicator()
    private let label = NSTextField(labelWithString: "")

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        spinner.style = .spinning
        spinner.controlSize = .mini
        spinner.isDisplayedWhenStopped = false
        spinner.setContentHuggingPriority(.required, for: .horizontal)

        label.lineBreakMode = .byTruncatingTail
        label.font = NSFont.systemFont(ofSize: NSFont.systemFontSize - 1)
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        let stack = NSStackView(views: [spinner, label])
        stack.orientation = .horizontal
        stack.alignment = .centerY
        stack.spacing = 4
        stack.translatesAutoresizingMaskIntoConstraints = false
        addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 2),
            stack.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -2),
            stack.centerYAnchor.constraint(equalTo: centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    func configure(upgrade: Upgrade?) {
        guard let upgrade else {
            spinner.stopAnimation(nil)
            spinner.isHidden = true
            label.stringValue = ""
            return
        }
        let spinning: Bool =
            switch upgrade {
            case .searching, .downloading: true
            case .entry(let e): e.inFlight
            default: false
            }
        spinner.isHidden = !spinning
        if spinning { spinner.startAnimation(nil) } else { spinner.stopAnimation(nil) }
        label.stringValue = upgrade.text
        label.textColor = upgrade.tone.nsColor
    }
}

private extension Tone {
    var nsColor: NSColor {
        switch self {
        case .plain, .strong: .labelColor
        case .active: .systemBlue
        case .warn: .systemOrange
        case .good: .systemGreen
        case .bad: .systemRed
        case .muted: .secondaryLabelColor
        }
    }
}

/// Folders as submenus, playlists that hold tracks as items. Smart playlists
/// fill themselves, so they are left out.
struct PlaylistMenu: View {
    let nodes: [PlaylistNode]
    let pick: (PlaylistNode) -> Void

    var body: some View {
        ForEach(nodes) { node in
            if node.folder {
                Menu(node.name) { PlaylistMenu(nodes: node.children ?? [], pick: pick) }
            } else if node.editable {
                Button(node.name) { pick(node) }
            }
        }
    }
}

extension Track {
    var lengthSort: Int64 { lengthSecs ?? 0 }

    var sourceText: String {
        switch origin {
        case .stream: fileType
        case .cloud, .local: fileType
        }
    }
}

struct SourceBadge: View {
    let track: Track

    var body: some View {
        HStack(spacing: 4) {
            switch track.origin {
            case .stream:
                Image(systemName: "dot.radiowaves.left.and.right").help("Streamed: \(track.fileType)")
            case .cloud:
                Image(systemName: "icloud").help("Cloud Library Sync")
            case .local:
                EmptyView()
            }
            Text(track.fileType)
                .lineLimit(1)
                .foregroundStyle(color)
        }
        .font(.caption)
    }

    private var color: Color {
        switch track.lossless {
        case true?: .green
        case false?: .orange
        case nil: .secondary
        }
    }
}
