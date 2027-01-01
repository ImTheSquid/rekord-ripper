import AppKit
import SwiftUI

struct InspectorView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        let selected = model.selectedTracks
        switch selected.count {
        case 0:
            ContentUnavailableView("No Selection", systemImage: "music.note")
        case 1:
            TrackInspector(track: selected[0])
                .id(selected[0].id)
        default:
            MultiInspector(tracks: selected.sorted { $0.title < $1.title })
                .id(model.selection)
        }
    }
}

struct TrackInspector: View {
    @Environment(SessionModel.self) private var model
    let track: Track

    private var inspection: Inspection? {
        model.inspection?.trackId == track.id ? model.inspection : nil
    }

    var body: some View {
        InspectorScroll {
            VStack(alignment: .leading, spacing: 18) {
                TrackHeader(track: track)
                if let lengthSecs = track.lengthSecs, lengthSecs > 0 {
                    let activeMarks: [CueMark] =
                        (model.deckShown && model.deck.trackId == track.id)
                        ? model.deckCues
                        : (inspection?.cueMarks ?? [])
                    CueStrip(marks: activeMarks, lengthMs: lengthSecs * 1000)
                        .frame(height: 22)
                }
                CueListSection(track: track, inspectionMarks: inspection?.cueMarks ?? [])
                BeatGridSection(track: track)
                CoverArtSection(track: track, suggestions: inspection?.suggestions)
                BetterCopiesSection(track: track)
                CopyAnalysisSection(track: track, suggestions: inspection?.suggestions)
                let entries = model.entries(for: track.id)
                if !entries.isEmpty {
                    PipelineSection(entries: entries)
                }
            }
            .padding()
        }
    }
}

/// A scroll view that takes the toolbar's inset as padding instead.
///
/// Under the toolbar, SwiftUI draws scrolled content below the inset but matches
/// clicks as if there were none, so a button missed clicks by the toolbar's height.
struct InspectorScroll<Content: View>: View {
    @ViewBuilder let content: Content

    var body: some View {
        GeometryReader { geo in
            ScrollView {
                content.padding(.top, geo.safeAreaInsets.top)
            }
            .ignoresSafeArea(.container, edges: .top)
        }
    }
}

struct TrackHeader: View {
    @Environment(SessionModel.self) private var model
    let track: Track

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            ArtworkView(path: track.artworkPath, size: 72)
            VStack(alignment: .leading, spacing: 3) {
                Text(track.displayTitle).font(.headline).lineLimit(2)
                    .textSelection(.enabled)
                Text(track.artist).foregroundStyle(.secondary).lineLimit(1)
                    .textSelection(.enabled)
                HStack(spacing: 6) {
                    SourceBadge(track: track)
                    if track.missing { Tag("Missing", .orange) }
                    if track.locked { Tag("Locked", .secondary) }
                    if track.missing && track.origin != .stream {
                        Button("Relocate…") { promptRelocateTrack(model, track: track) }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                    }
                }
                .padding(.top, 2)
            }
        }
        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 4) {
            GridRow {
                Fact("BPM", track.bpmText)
                Fact("Key", track.key.isEmpty ? "—" : track.key)
                Fact("Time", track.lengthText)
                Fact("Cues", track.cueCount > 0 ? "\(track.cueCount)" : "—")
            }
        }
    }
}

private struct Tag: View {
    let text: String
    let color: Color

    init(_ text: String, _ color: Color) {
        self.text = text
        self.color = color
    }

    var body: some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .foregroundStyle(color)
            .overlay(Capsule().strokeBorder(color.opacity(0.6)))
    }
}

private struct Fact: View {
    let label: String
    let value: String

    init(_ label: String, _ value: String) {
        self.label = label
        self.value = value
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 1) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Text(value).monospacedDigit()
        }
    }
}

/// Cues along the track: hot cues green, memory cues red, loops as spans.
struct CueStrip: View {
    let marks: [CueMark]
    let lengthMs: Int64

    var body: some View {
        Canvas { ctx, size in
            ctx.fill(
                Path(roundedRect: CGRect(origin: .zero, size: size), cornerRadius: 4),
                with: .color(.secondary.opacity(0.15)))
            func x(_ ms: Int64) -> CGFloat { size.width * CGFloat(min(max(ms, 0), lengthMs)) / CGFloat(lengthMs) }
            for m in marks {
                let colour = m.displayColor
                if let end = m.endMs {
                    let span = CGRect(x: x(m.ms), y: 2, width: max(x(end) - x(m.ms), 2), height: size.height - 4)
                    ctx.fill(Path(span), with: .color(colour.opacity(0.35)))
                }
                ctx.fill(Path(CGRect(x: x(m.ms) - 1, y: 0, width: 2, height: size.height)), with: .color(colour))
            }
        }
        .accessibilityLabel("\(marks.count) cues")
        .help(marks.isEmpty ? "No cues" : "\(marks.count) cue(s)")
    }
}

private struct SectionBox<Content: View>: View {
    let title: String
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title).font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
            content
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct CueListSection: View {
    @Environment(SessionModel.self) private var model
    let track: Track
    let inspectionMarks: [CueMark]

    private var isInDeck: Bool {
        model.deckShown && model.deck.trackId == track.id
    }

    private var cues: [EditableCue] {
        if isInDeck {
            return model.deckWorkingCues
        }
        return inspectionMarks.map {
            EditableCue(kind: $0.kind, inMsec: $0.ms, outMsec: $0.endMs, color: nil, comment: nil)
        }
    }

    var body: some View {
        if !cues.isEmpty {
            SectionBox(title: "Cues (\(cues.count))") {
                VStack(spacing: 4) {
                    ForEach(cues) { cue in
                        HStack(spacing: 8) {
                            let badgeColor = cue.displayColor
                            let badgeText = cue.slotLetter ?? "MEM"
                            Text(badgeText)
                                .font(.caption2.weight(.bold).monospacedDigit())
                                .foregroundStyle(cue.badgeForeground)
                                .frame(minWidth: 26, minHeight: 16)
                                .padding(.horizontal, 3)
                                .background(badgeColor, in: RoundedRectangle(cornerRadius: 4))

                            Button {
                                model.jumpToCueInDeck(trackId: track.id, sec: cue.timeSec, play: cue.isHot)
                            } label: {
                                HStack(spacing: 6) {
                                    Text(cue.formattedTime)
                                        .font(.callout.monospacedDigit())
                                    if let comment = cue.comment, !comment.isEmpty {
                                        Text(comment)
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                            .lineLimit(1)
                                    }
                                    Spacer()
                                }
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .help(cue.isHot ? "Jump & play Hot Cue \(badgeText)" : "Jump to Memory Cue")

                            if isInDeck {
                                Button {
                                    model.deleteCue(cue)
                                } label: {
                                    Image(systemName: "xmark")
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                .buttonStyle(.borderless)
                                .help("Remove cue")
                            }
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(.quaternary.opacity(0.45), in: RoundedRectangle(cornerRadius: 6))
                    }
                }
            }
        }
    }
}

struct BeatGridSection: View {
    @Environment(SessionModel.self) private var model
    let track: Track

    private var canAnalyze: Bool {
        track.origin != .stream && !track.missing
    }

    var body: some View {
        SectionBox(title: "Beat Grid") {
            Menu {
                ForEach(PhaseItMode.allCases) { mode in
                    Button(mode.description) {
                        model.analyzeTracks([track.id], mode: mode)
                    }
                }
            } label: {
                Text("Analyze Beat Grid…")
            } primaryAction: {
                model.analyzeTracks([track.id])
            }
            .disabled(!canAnalyze || model.analyze.busy)

            if !canAnalyze {
                Text(
                    track.origin == .stream
                        ? "Beat-grid analysis requires a local or cloud-synced audio file."
                        : "Audio file is missing on disk."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
            }
        }
    }
}

struct CoverArtSection: View {
    @Environment(SessionModel.self) private var model
    let track: Track
    let suggestions: [Suggestion]?

    private var canFetch: Bool {
        track.origin != .stream && !track.missing
    }

    private var busy: Bool {
        model.coverStatus.busy || model.coverCopyBusy
    }

    var body: some View {
        let twins = (suggestions ?? []).compactMap { model.track($0.id) }
        let twinsWithArt = twins.filter { $0.artworkPath != nil }
        let twinsWithoutArt = twins.filter { $0.artworkPath == nil }

        SectionBox(title: "Cover Art") {
            HStack(spacing: 8) {
                Button(track.artworkPath == nil ? "Fetch Cover Art…" : "Replace Cover Art…") {
                    model.fetchCovers(for: [track.id], includeExisting: true)
                }
                .disabled(!canFetch || busy)

                if track.artworkPath != nil {
                    let isCopied = model.copiedArtworkTrackId == track.id
                    Button {
                        model.rememberCoverArtSource(track.id)
                    } label: {
                        if isCopied {
                            Label("Copied", systemImage: "checkmark")
                        } else {
                            Text("Copy Art")
                        }
                    }
                    .help("Copy this track’s cover art to paste onto other tracks")
                }
            }

            if let copied = model.copiedArtworkTrack, copied.id != track.id {
                HStack(spacing: 8) {
                    ArtworkView(path: copied.artworkPath, size: 24)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(copied.displayTitle).font(.caption.weight(.medium)).lineLimit(1)
                        Text("Copied cover art").font(.caption2).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Paste") {
                        model.copyCoverArt(from: copied.id, to: [track.id])
                    }
                    .controlSize(.small)
                    .disabled(busy || !model.deckCanWrite)
                }
            }

            if !twinsWithArt.isEmpty {
                ForEach(twinsWithArt) { twin in
                    HStack(spacing: 8) {
                        ArtworkView(path: twin.artworkPath, size: 24)
                        VStack(alignment: .leading, spacing: 1) {
                            Text(twin.displayTitle).font(.caption.weight(.medium)).lineLimit(1)
                            HStack(spacing: 5) {
                                SourceBadge(track: twin)
                                Text("matching track").font(.caption2).foregroundStyle(.secondary)
                            }
                        }
                        Spacer()
                        Button("Copy From") {
                            model.copyCoverArt(from: twin.id, to: [track.id])
                        }
                        .controlSize(.small)
                        .disabled(busy || !model.deckCanWrite)
                    }
                }
            }

            if track.artworkPath != nil, !twinsWithoutArt.isEmpty {
                Button(
                    twinsWithoutArt.count == 1
                        ? "Copy Art to Matching Track"
                        : "Copy Art to \(twinsWithoutArt.count) Matching Tracks"
                ) {
                    model.copyCoverArt(from: track.id, to: twinsWithoutArt.map(\.id))
                }
                .controlSize(.small)
                .disabled(busy || !model.deckCanWrite)
            }

            if !canFetch {
                Text(
                    track.origin == .stream
                        ? "Online cover fetch requires a local or cloud-synced audio file. You can still copy art from another track."
                        : "Audio file is missing on disk."
                )
                .font(.caption)
                .foregroundStyle(.secondary)
            }
        }
    }
}

struct BetterCopiesSection: View {
    @Environment(SessionModel.self) private var model
    let track: Track
    @State private var showAll = false

    /// Rows shown before "Show More".
    private let fold = 4

    var body: some View {
        let offers = model.offers(for: track.id)
        let state = model.upgrade(for: track.id)
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Better Copies").font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
                Spacer()
                if state == .searching {
                    ProgressView().controlSize(.small)
                } else if state != nil || !offers.isEmpty {
                    Button("Search Again", systemImage: "arrow.clockwise") { model.research(track.id) }
                        .labelStyle(.iconOnly)
                        .controlSize(.small)
                        .help("Search Again")
                }
            }
            if offers.isEmpty {
                switch state {
                case .searching?:
                    Text("Searching…").foregroundStyle(.secondary)
                case .notFound?:
                    Text("No better copies found.").foregroundStyle(.secondary)
                default:
                    Button("Find Better Copies") { model.findBetterCopies([track.id]) }
                }
            } else {
                VStack(spacing: 0) {
                    let shown = showAll ? offers[...] : offers.prefix(fold)
                    ForEach(Array(shown.enumerated()), id: \.element.id) { i, offer in
                        // Starts under the text, past the format badge.
                        if i > 0 { Divider().padding(.leading, 8 + FormatBadge.width + 8) }
                        OfferRow(offer: offer)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 6)
                    }
                }
                .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 6))
                if offers.count > fold {
                    Button(showAll ? "Show Fewer" : "Show \(offers.count - fold) More") {
                        withAnimation(.snappy) { showAll.toggle() }
                    }
                    .controlSize(.small)
                }
            }
            let answers = model.answers(for: track.id)
            if !answers.isEmpty {
                BackendAnswers(answers: answers)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// "Bandcamp 0 · SoundCloud 1 · Soulseek failed", with the failure on hover.
private struct BackendAnswers: View {
    let answers: [BackendAnswer]

    var body: some View {
        HStack(spacing: 4) {
            ForEach(Array(answers.enumerated()), id: \.element) { i, a in
                if i > 0 { Text("·") }
                if a.error.isEmpty {
                    Text("\(a.backend) \(a.offers)")
                } else {
                    Label("\(a.backend) failed", systemImage: "exclamationmark.triangle.fill")
                        .labelStyle(.titleAndIcon)
                        .foregroundStyle(.orange)
                        .help(a.error)
                }
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
    }
}

struct OfferRow: View {
    @Environment(SessionModel.self) private var model
    let offer: Offer

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            FormatBadge(offer: offer)
            VStack(alignment: .leading, spacing: 1) {
                Text("\(offer.artist) — \(offer.title)")
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help("\(offer.artist) — \(offer.title)")
                Text(details)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .help(details)
                if offer.matchScore < 100 {
                    Text("\(offer.matchScore)% match")
                        .font(.caption2)
                        .foregroundStyle(offer.matchScore < 60 ? AnyShapeStyle(.orange) : AnyShapeStyle(.secondary))
                }
                if !offer.note.isEmpty {
                    Text(offer.note).font(.caption2).foregroundStyle(.orange).lineLimit(2)
                }
            }
            // On the text only, so it never sits over the button.
            .contextMenu {
                Button("Open Store Page") { model.openPage(offer) }
                Button("Copy Link") { copy(offer.url) }
                    .disabled(offer.url.isEmpty)
                Button("Copy Artist and Title") { copy("\(offer.artist) - \(offer.title)") }
            }
            Spacer(minLength: 4)
            switch offer.fetch {
            case .none:
                if offer.requiresPurchase {
                    Button("Buy") { model.openPage(offer) }
                        .help("Open store page")
                } else if offer.fetchable {
                    Button("Download") { model.download(offer) }
                }
            case .queued:
                Image(systemName: "clock").foregroundStyle(.secondary).help("Queued")
                CancelDownloadButton(itemRef: offer.itemRef)
            case .running:
                ProgressView().controlSize(.small)
                CancelDownloadButton(itemRef: offer.itemRef)
            case .done:
                Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).help("Downloaded")
            }
        }
        .controlSize(.small)
    }

    /// "Soulseek · free · album name"
    private var details: String {
        var parts = [offer.backend, offer.price]
        if !offer.ownership.isEmpty, offer.ownership != "n/a" { parts.append(offer.ownership) }
        if !offer.album.isEmpty, offer.album != offer.title { parts.append(offer.album) }
        return parts.filter { !$0.isEmpty }.joined(separator: " · ")
    }

    private func copy(_ text: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }
}

/// The best format on offer, green when lossless.
private struct FormatBadge: View {
    static let width: CGFloat = 52
    let offer: Offer

    var body: some View {
        let best = offer.formats.split(separator: " ").first.map(String.init) ?? "?"
        let colour: Color = offer.lossless == true ? .green : .secondary
        Text(best)
            .font(.caption2.weight(.semibold).monospaced())
            .lineLimit(1)
            .fixedSize()
            .frame(minWidth: Self.width)
            .padding(.vertical, 2)
            .foregroundStyle(colour)
            .background(colour.opacity(0.12), in: RoundedRectangle(cornerRadius: 4))
            .help(offer.formats.isEmpty ? "Formats not checked" : offer.formats)
    }
}

struct CopyAnalysisSection: View {
    @Environment(SessionModel.self) private var model
    let track: Track
    let suggestions: [Suggestion]?
    @State private var checked = Set<Track.ID>()

    var body: some View {
        SectionBox(title: "Copy Analysis") {
            if let suggestions {
                let outgoing = suggestions.filter(\.outgoing)
                let incoming = suggestions.filter { !$0.outgoing }
                if suggestions.isEmpty {
                    Text("No matching track found. Select two tracks to copy manually.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                ForEach(incoming) { s in
                    if let twin = model.track(s.id) {
                        HStack {
                            TwinLabel(track: twin)
                            Spacer()
                            Button("Copy From…") { model.reviewTransfer(from: twin.id, to: [track.id]) }
                                .controlSize(.small)
                        }
                    }
                }
                if !outgoing.isEmpty {
                    ForEach(outgoing) { s in
                        if let twin = model.track(s.id) {
                            Toggle(
                                isOn: Binding(
                                    get: { checked.contains(s.id) },
                                    set: { if $0 { checked.insert(s.id) } else { checked.remove(s.id) } }
                                )
                            ) {
                                TwinLabel(track: twin)
                            }
                        }
                    }
                    Button(checked.count == 1 ? "Copy to 1 Track…" : "Copy to \(checked.count) Tracks…") {
                        model.reviewTransfer(from: track.id, to: checked)
                    }
                    .disabled(checked.isEmpty)
                    .onAppear { checked = Set(outgoing.map(\.id)) }
                }
            } else {
                ProgressView().controlSize(.small)
            }
        }
    }
}

private struct TwinLabel: View {
    let track: Track

    var body: some View {
        VStack(alignment: .leading, spacing: 1) {
            Text(track.displayTitle).lineLimit(1)
            HStack(spacing: 6) {
                SourceBadge(track: track)
                Text(track.cueCount > 0 ? "\(track.cueCount) cues" : "no cues")
                Text(track.bpmText)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }
}

struct PipelineSection: View {
    @Environment(SessionModel.self) private var model
    let entries: [QueueEntry]

    var body: some View {
        SectionBox(title: "Downloads") {
            ForEach(entries) { e in
                EntryRow(entry: e)
            }
        }
    }
}

struct EntryRow: View {
    @Environment(SessionModel.self) private var model
    let entry: QueueEntry

    var body: some View {
        HStack(alignment: .firstTextBaseline) {
            VStack(alignment: .leading, spacing: 1) {
                Text(entry.fileName).lineLimit(1).truncationMode(.middle)
                HStack(spacing: 4) {
                    if entry.inFlight { ProgressView().controlSize(.mini) }
                    Text(entry.state).foregroundStyle(entry.tone.color)
                }
                .font(.caption)
            }
            Spacer(minLength: 4)
            switch entry.step {
            case .importDownloads:
                Button("Import") { model.importDownloads() }
            case .checkDownloads:
                Button("Check") { model.checkDownloads() }
            default:
                EmptyView()
            }
            Menu {
                Button("Retry") { model.retry(entry.id) }
                Button("Apply Without Checking…") { model.force(entry.id) }
                Divider()
                Button("Forget", role: .destructive) { model.forget(entry.id) }
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
        }
        .controlSize(.small)
        .disabled(entry.inFlight)
    }
}

struct MultiInspector: View {
    @Environment(SessionModel.self) private var model
    let tracks: [Track]
    @State private var source: Track.ID?
    @State private var artSource: Track.ID?
    @State private var analyzeMode = PhaseItMode.auto
    @State private var lockAnalyzed = false

    private var tracksWithArt: [Track] {
        tracks.filter { $0.artworkPath != nil }
    }

    var body: some View {
        let artBusy = model.coverStatus.busy || model.coverCopyBusy
        InspectorScroll {
            VStack(alignment: .leading, spacing: 18) {
                Text("\(tracks.count) Tracks").font(.headline)
                SectionBox(title: "Beat Grid Analysis (PhaseIt)") {
                    Picker("Mode", selection: $analyzeMode) {
                        ForEach(PhaseItMode.allCases) { mode in
                            Text(mode.label).tag(mode)
                        }
                    }
                    .pickerStyle(.segmented)
                    .controlSize(.small)
                    Toggle("Lock beat grids after analysis", isOn: $lockAnalyzed)
                        .controlSize(.small)
                    Button("Analyze \(tracks.count) Tracks with PhaseIt…") {
                        model.analyzeTracks(
                            Set(tracks.map(\.id)),
                            mode: analyzeMode,
                            lock: lockAnalyzed
                        )
                    }
                    .disabled(model.analyze.busy)
                }
                SectionBox(title: "Cover Art") {
                    Button("Fetch Cover Art for \(tracks.count) Tracks…") {
                        model.fetchCovers(for: Set(tracks.map(\.id)), includeExisting: false)
                    }
                    .disabled(artBusy)

                    if !tracksWithArt.isEmpty {
                        Divider()
                        Picker("Copy From", selection: $artSource) {
                            ForEach(tracksWithArt) { t in
                                Text(t.displayTitle).tag(Optional(t.id))
                            }
                        }
                        if let srcTrack = tracksWithArt.first(where: { $0.id == artSource }) {
                            HStack(spacing: 8) {
                                ArtworkView(path: srcTrack.artworkPath, size: 32)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(srcTrack.displayTitle)
                                        .font(.caption.weight(.medium))
                                        .lineLimit(1)
                                    Text(
                                        "Copies to \(tracks.count - 1) other \(tracks.count == 2 ? "track" : "tracks")"
                                    )
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                }
                            }
                        }
                        Button(
                            tracks.count == 2
                                ? "Copy Cover Art to Other Track"
                                : "Copy Cover Art to \(tracks.count - 1) Other Tracks"
                        ) {
                            if let artSource {
                                model.copyCoverArt(from: artSource, to: tracks.map(\.id))
                            }
                        }
                        .disabled(artSource == nil || artBusy || !model.deckCanWrite)
                    }

                    if let copied = model.copiedArtworkTrack {
                        let targets = tracks.map(\.id).filter { $0 != copied.id }
                        if !targets.isEmpty {
                            Divider()
                            HStack(spacing: 8) {
                                ArtworkView(path: copied.artworkPath, size: 24)
                                Text(copied.displayTitle).font(.caption).lineLimit(1)
                                Spacer()
                                Button("Paste to \(targets.count)") {
                                    model.copyCoverArt(from: copied.id, to: targets)
                                }
                                .controlSize(.small)
                                .disabled(artBusy || !model.deckCanWrite)
                            }
                        }
                    }
                }
                SectionBox(title: "Better Copies") {
                    Button("Find Better Copies for \(tracks.count) Tracks") {
                        model.findBetterCopies(Set(tracks.map(\.id)))
                    }
                }
                SectionBox(title: "Copy Analysis") {
                    Picker("From", selection: $source) {
                        ForEach(tracks) { t in
                            Text("\(t.displayTitle) (\(t.cueCount) cues)").tag(Optional(t.id))
                        }
                    }
                    Button(tracks.count == 2 ? "Copy to Other Track…" : "Copy to \(tracks.count - 1) Other Tracks…") {
                        if let source { model.reviewTransfer(from: source, to: tracks.map(\.id)) }
                    }
                    .disabled(source == nil)
                }
            }
            .padding()
        }
        .onAppear {
            source = tracks.max { ($0.analysed ? 1 : 0, $0.cueCount) < ($1.analysed ? 1 : 0, $1.cueCount) }?.id
            artSource = tracksWithArt.first?.id
        }
    }
}
