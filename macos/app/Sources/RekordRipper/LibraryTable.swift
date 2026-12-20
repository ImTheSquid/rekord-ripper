import AppKit
import SwiftUI

struct LibraryTable: View {
    @Environment(SessionModel.self) private var model
    @State private var sortOrder: [KeyPathComparator<Track>] = []

    var body: some View {
        @Bindable var model = model
        Table(of: Track.self, selection: $model.selection, sortOrder: $sortOrder) {
            TableColumn("") { t in
                ArtworkView(path: t.artworkPath, size: 20)
            }
            .width(24)
            TableColumn("Title", value: \.title) { t in
                HStack(spacing: 4) {
                    if t.missing {
                        Image(systemName: "exclamationmark.circle")
                            .foregroundStyle(.orange)
                            .help("The file is not on this Mac")
                    }
                    Text(t.displayTitle)
                        .foregroundStyle(t.missing ? .secondary : .primary)
                }
            }
            .width(min: 160, ideal: 280)
            TableColumn("Artist", value: \.artist)
                .width(min: 100, ideal: 180)
            TableColumn("BPM", value: \.bpmValue) { t in
                Text(t.bpmText)
                    .monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .width(56)
            TableColumn("Key", value: \.key)
                .width(40)
            TableColumn("Time", value: \.lengthSort) { t in
                Text(t.lengthText)
                    .monospacedDigit()
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
            .width(48)
            TableColumn("Source", value: \.sourceText) { t in
                SourceBadge(track: t)
            }
            .width(min: 64, ideal: 90)
            TableColumn("Cues", value: \.cueCount) { t in
                HStack(spacing: 2) {
                    Text(t.cueCount > 0 ? "\(t.cueCount)" : "—").monospacedDigit()
                    if t.locked {
                        Image(systemName: "lock.fill").font(.caption2).foregroundStyle(.secondary)
                    }
                }
            }
            .width(48)
            TableColumn("Upgrade") { t in
                UpgradeCell(upgrade: model.upgrade(for: t.id))
            }
            .width(min: 120, ideal: 220)
        } rows: {
            ForEach(rows) { t in
                TableRow(t)
                    .draggable(TrackDrop.prefix + t.id)
                    .dropDestination(for: TrackDrop.self) { model.drop($0, on: t.id) }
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
            }
        } primaryAction: { _ in
            model.inspectorShown = true
        }
        .overlay {
            if rows.isEmpty, !model.tracks.isEmpty {
                let query = model.scope == .discovery ? model.discovery.query : model.query
                if !query.isEmpty {
                    ContentUnavailableView.search(text: query)
                } else if !model.defaultFilter.isEmpty {
                    ContentUnavailableView("No Tracks Match the Default Filter", systemImage: "line.3.horizontal.decrease.circle")
                }
            }
        }
        .background(FixedRowHeight(rows: rows.count))
        .onDeleteCommand(perform: model.editablePlaylist == nil ? nil : {
            model.removeFromPlaylist(model.selection)
        })
        .onChange(of: sortOrder) { model.tableSorted = !sortOrder.isEmpty }
        // A playlist opens in its own order, which is the one moves act on.
        .onChange(of: model.scope) {
            if case .playlist = model.scope { sortOrder = [] }
        }
    }

    private var rows: [Track] {
        sortOrder.isEmpty ? model.visibleTracks : model.visibleTracks.sorted(using: sortOrder)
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
