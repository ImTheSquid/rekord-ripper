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

    init?(track comparator: KeyPathComparator<TableTrack>) {
        let col: String
        switch comparator.keyPath {
        case \TableTrack.position: col = "position"
        case \TableTrack.title: col = "title"
        case \TableTrack.artist: col = "artist"
        case \TableTrack.bpmValue: col = "bpm"
        case \TableTrack.key: col = "key"
        case \TableTrack.lengthSort: col = "time"
        case \TableTrack.sourceText: col = "source"
        case \TableTrack.cueCount: col = "cues"
        default: return nil
        }
        self.init(column: col, order: comparator.order)
    }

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
        Group {
            if model.activePlaylistID != nil {
                table {
                    TableColumn("#", value: \.position) { row in
                        Text("\(row.position)")
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                            .frame(maxWidth: .infinity, alignment: .trailing)
                    }
                    .width(min: 32, ideal: 40, max: 56)
                    commonColumns
                }
            } else {
                table {
                    commonColumns
                }
            }
        }
        .overlay {
            if rows.isEmpty, !model.tracks.isEmpty {
                let query = model.scope == .discovery ? model.discovery.query : model.query
                if !query.isEmpty {
                    ContentUnavailableView.search(text: query)
                } else if !model.defaultFilter.isEmpty {
                    ContentUnavailableView("No Matching Tracks", systemImage: "line.3.horizontal.decrease.circle")
                }
            }
        }
        .background(FixedRowHeight(rows: rows.count))
        .onDeleteCommand(perform: model.editablePlaylist == nil ? nil : {
            model.removeFromPlaylist(model.selection)
        })
    }

    private func table<C: TableColumnContent<TableTrack, KeyPathComparator<TableTrack>>>(
        @TableColumnBuilder<TableTrack, KeyPathComparator<TableTrack>> columns: () -> C
    ) -> some View {
        @Bindable var model = model
        return Table(of: TableTrack.self, selection: $model.selection, sortOrder: $model.activeSortOrder, columns: columns) {
            ForEach(rows) { row in
                TableRow(row)
                    .draggable(TrackDrop.prefix + row.id)
                    .dropDestination(for: TrackDrop.self) { model.drop($0, on: row.id) }
            }
        }
        .contextMenu(forSelectionType: Track.ID.self) { ids in
            if !ids.isEmpty {
                Button(ids.count == 1 ? "Find Better Copies" : "Find Better Copies for \(ids.count) Tracks") {
                    model.findBetterCopies(ids)
                }
                Divider()
                Menu("Add to Playlist") {
                    PlaylistMenu(nodes: model.playlists) { model.addToPlaylist($0.id, ids) }
                }
                if let playlist = model.editablePlaylist {
                    Button("Remove from \(playlist.name)") { model.removeFromPlaylist(ids) }
                }
                Button("Delete from Library…", role: .destructive) { confirmDeleteTracks(model, ids) }
                Divider()
                Button("Copy Artist and Title") { model.copy(ids, .both) }
                Button("Copy Title") { model.copy(ids, .title) }
                Button("Copy Artist") { model.copy(ids, .artist) }
                if model.scope == .discovery, let state = model.discovery.state {
                    let discoveryRows = model.discovery.rows(forTrackIDs: ids)
                    if !discoveryRows.isEmpty {
                        Divider()
                        DiscoveryReviewMenuContent(model: model.discovery, rows: discoveryRows, state: state, includeLinks: false)
                    }
                }
            }
        } primaryAction: { _ in
            model.inspectorShown = true
        }
    }

    @TableColumnBuilder<TableTrack, KeyPathComparator<TableTrack>>
    private var commonColumns: some TableColumnContent<TableTrack, KeyPathComparator<TableTrack>> {
        TableColumn("") { row in
            ArtworkView(path: row.track.artworkPath, size: 20)
        }
        .width(24)
        TableColumn("Title", value: \.title) { row in
            let t = row.track
            HStack(spacing: 4) {
                if t.missing {
                    Image(systemName: "exclamationmark.circle")
                        .foregroundStyle(.orange)
                        .help("File missing")
                }
                Text(t.displayTitle)
                    .foregroundStyle(t.missing ? .secondary : .primary)
            }
        }
        .width(min: 160, ideal: 280)
        TableColumn("Artist", value: \.artist)
            .width(min: 100, ideal: 180)
        TableColumn("BPM", value: \.bpmValue) { row in
            Text(row.track.bpmText)
                .monospacedDigit()
                .frame(maxWidth: .infinity, alignment: .trailing)
        }
        .width(56)
        TableColumn("Key", value: \.key)
            .width(40)
        TableColumn("Time", value: \.lengthSort) { row in
            Text(row.track.lengthText)
                .monospacedDigit()
                .frame(maxWidth: .infinity, alignment: .trailing)
        }
        .width(48)
        TableColumn("Source", value: \.sourceText) { row in
            SourceBadge(track: row.track)
        }
        .width(min: 64, ideal: 90)
        TableColumn("Cues", value: \.cueCount) { row in
            let t = row.track
            HStack(spacing: 2) {
                Text(t.cueCount > 0 ? "\(t.cueCount)" : "—").monospacedDigit()
                if t.locked {
                    Image(systemName: "lock.fill").font(.caption2).foregroundStyle(.secondary)
                }
            }
        }
        .width(48)
        TableColumn("Upgrade") { row in
            UpgradeCell(upgrade: model.upgrade(for: row.id))
        }
        .width(min: 120, ideal: 220)
    }

    private var rows: [TableTrack] {
        let numbered = model.visibleTracks.enumerated().map { TableTrack(position: $0 + 1, track: $1) }
        let order = model.activeSortOrder
        if order.isEmpty || order == [KeyPathComparator(\TableTrack.position, order: .forward)] {
            return numbered
        }
        if order == [KeyPathComparator(\TableTrack.position, order: .reverse)] {
            return Array(numbered.reversed())
        }
        return numbered.sorted(using: order)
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

struct UpgradeCell: View {
    let upgrade: Upgrade?

    var body: some View {
        if let upgrade {
            HStack(spacing: 4) {
                switch upgrade {
                case .searching, .downloading:
                    ProgressView().controlSize(.mini)
                case .entry(let e) where e.inFlight:
                    ProgressView().controlSize(.mini)
                default:
                    EmptyView()
                }
                Text(upgrade.text)
                    .lineLimit(1)
                    .foregroundStyle(upgrade.tone.color)
            }
            .font(.callout)
        }
    }
}

/// Gives the library table a fixed row height. SwiftUI turns on automatic
/// heights, whose estimate re-enters the table's own update when thousands of
/// rows change, which AppKit reports as reentrancy. Every row is one line.
private struct FixedRowHeight: NSViewRepresentable {
    /// Only so SwiftUI calls `updateNSView` when the rows change.
    let rows: Int

    /// Applies on joining the window, before the first rows arrive.
    final class Probe: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            FixedRowHeight.apply(near: self)
        }
    }

    func makeNSView(context _: Context) -> NSView { Probe() }

    func updateNSView(_ view: NSView, context _: Context) {
        DispatchQueue.main.async { Self.apply(near: view) }
    }

    fileprivate static func apply(near view: NSView) {
        var ancestor = view.superview
        while let a = ancestor {
            if let table = firstTable(in: a) {
                if table.usesAutomaticRowHeights {
                    table.usesAutomaticRowHeights = false
                    table.rowHeight = 24
                }
                return
            }
            ancestor = a.superview
        }
    }

    /// The first multi-column table: the sidebar is a one-column outline.
    private static func firstTable(in view: NSView) -> NSTableView? {
        if let t = view as? NSTableView, t.numberOfColumns > 1 { return t }
        for sub in view.subviews {
            if let t = firstTable(in: sub) { return t }
        }
        return nil
    }
}
