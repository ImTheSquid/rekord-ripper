import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// Native visual Cover Art Picker & Batch Review sheet.
///
/// Supports:
/// - Single-track mode: large 112x112 cover grid across Bandcamp & SoundCloud
///   results, local embedded/sidecar option, and "Choose Image File…".
/// - Batch mode: per-track cards with inline clickable candidate thumbnails,
///   strong-match (>= 80%) auto-selection, and quick Select Strong / All / Clear.
struct CoverReviewSheet: View {
    @Environment(SessionModel.self) private var model
    let review: CoverReviewPayload

    enum Choice: Equatable {
        case local
        case candidate(Int)
        case file(String)
    }

    @State private var selections: [String: Choice] = [:]

    private var selectedCount: Int { selections.count }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            header

            if model.rekordboxRunning && !model.bypassRekordboxCheck {
                Callout(
                    tone: .warn,
                    text: "Rekordbox is running. Quit rekordbox before applying cover art to master.db."
                )
            }

            if !review.singleTrack {
                batchControls
            }

            ScrollView {
                if review.singleTrack, let item = review.tracks.first {
                    singleTrackBody(item)
                } else {
                    LazyVStack(alignment: .leading, spacing: 10) {
                        ForEach(review.tracks) { item in
                            batchRow(item)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }

            footerNotes
            buttons
        }
        .padding(20)
        .frame(
            minWidth: 660,
            idealWidth: review.singleTrack ? 700 : 780,
            minHeight: 420,
            idealHeight: review.singleTrack ? 520 : 600
        )
        .onAppear {
            initializeSelections()
        }
        .onChange(of: review.revision) { _, _ in
            initializeSelections()
        }
    }

    // MARK: - Header & Batch Controls

    private var header: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "photo.on.rectangle.angled")
                .font(.title2)
                .foregroundStyle(Color.accentColor)
            VStack(alignment: .leading, spacing: 2) {
                if review.singleTrack, let item = review.tracks.first {
                    let fullTrack =
                        "\(item.title.isEmpty ? "(untitled)" : item.title)\(item.artist.isEmpty ? "" : " — \(item.artist)")"
                    Text("Choose Cover Art").font(.headline)
                    Text(fullTrack)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .help(fullTrack)
                } else {
                    Text("Review Cover Art (\(review.tracks.count) track\(review.tracks.count == 1 ? "" : "s"))")
                        .font(.headline)
                    let localCount = review.tracks.filter { $0.localSource != nil }.count
                    let strongCount = review.tracks.filter {
                        $0.localSource == nil && ($0.candidates.first?.score ?? 0) >= 80
                    }.count
                    let weakCount = review.tracks.count - localCount - strongCount
                    Text("\(localCount) local · \(strongCount) strong match · \(weakCount) to review")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer()
        }
    }

    private var batchControls: some View {
        HStack(spacing: 8) {
            Button("Select Strong (≥80%)") {
                var next: [String: Choice] = [:]
                for item in review.tracks {
                    if item.localSource != nil {
                        next[item.contentId] = .local
                    } else if let top = item.candidates.first, top.score >= 80 {
                        next[item.contentId] = .candidate(0)
                    }
                }
                selections = next
            }
            Button("Select All") {
                var next: [String: Choice] = [:]
                for item in review.tracks {
                    if item.localSource != nil {
                        next[item.contentId] = .local
                    } else if !item.candidates.isEmpty {
                        next[item.contentId] = .candidate(0)
                    }
                }
                selections = next
            }
            Button("Clear") {
                selections.removeAll()
            }
            Spacer()
            Text("\(selectedCount) selected")
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
        }
        .controlSize(.small)
    }

    // MARK: - Single Track Picker

    private func singleTrackBody(_ item: CoverProposalItem) -> some View {
        let currentChoice = selections[item.contentId]
        let columns = [GridItem(.adaptive(minimum: 138, maximum: 170), spacing: 12)]

        return VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 12) {
                ArtworkView(path: item.currentArtwork, size: 48)
                VStack(alignment: .leading, spacing: 2) {
                    Text(item.currentArtwork == nil ? "Currently has no cover art" : "Current Rekordbox artwork")
                        .font(.callout.weight(.medium))
                    Text(URL(fileURLWithPath: item.path).lastPathComponent)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer()
                Button {
                    pickLocalImageFile(for: item.contentId)
                } label: {
                    Label("Choose Image File…", systemImage: "folder")
                }
                .controlSize(.small)
            }
            .padding(10)
            .background(.quaternary.opacity(0.45), in: RoundedRectangle(cornerRadius: 8))

            if case let .file(filePath) = currentChoice {
                HStack(spacing: 10) {
                    LocalImageThumb(path: filePath, size: 64)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Selected Local Image").font(.callout.weight(.semibold))
                        Text(URL(fileURLWithPath: filePath).lastPathComponent)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Clear") { selections.removeValue(forKey: item.contentId) }
                        .controlSize(.small)
                }
                .padding(10)
                .background(Color.accentColor.opacity(0.10), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Color.accentColor, lineWidth: 1.5))
            }

            if item.localSource == nil && item.candidates.isEmpty {
                ContentUnavailableView(
                    "No Online Matches Found",
                    systemImage: "photo.badge.exclamationmark",
                    description: Text(
                        "No cover art was returned by enabled backends. You can still choose an image file from disk.")
                )
                .frame(maxWidth: .infinity, minHeight: 180)
            } else {
                LazyVGrid(columns: columns, alignment: .leading, spacing: 12) {
                    if let localSrc = item.localSource {
                        let isSelected = currentChoice == .local
                        Button {
                            selections[item.contentId] = isSelected ? nil : .local
                        } label: {
                            VStack(alignment: .leading, spacing: 6) {
                                ZStack {
                                    RoundedRectangle(cornerRadius: 8)
                                        .fill(Color.secondary.opacity(0.14))
                                        .frame(height: 118)
                                    VStack(spacing: 6) {
                                        Image(systemName: "doc.richtext")
                                            .font(.title)
                                            .foregroundStyle(Color.accentColor)
                                        Text(localSrc.capitalized)
                                            .font(.caption.weight(.semibold))
                                    }
                                }
                                Text("From Audio File")
                                    .font(.caption.weight(.semibold))
                                    .lineLimit(1)
                                Text("Already on disk · free")
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                            .padding(8)
                            .background(
                                RoundedRectangle(cornerRadius: 10)
                                    .fill(isSelected ? Color.accentColor.opacity(0.12) : Color.secondary.opacity(0.06))
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 10)
                                    .strokeBorder(isSelected ? Color.accentColor : Color.clear, lineWidth: 2)
                            )
                        }
                        .buttonStyle(.plain)
                    }

                    ForEach(Array(item.candidates.enumerated()), id: \.element.id) { idx, cand in
                        let isSelected = currentChoice == .candidate(idx)
                        Button {
                            selections[item.contentId] = isSelected ? nil : .candidate(idx)
                        } label: {
                            VStack(alignment: .leading, spacing: 6) {
                                RemoteCoverThumb(urlString: cand.url, size: 118)
                                    .frame(maxWidth: .infinity)
                                HStack(spacing: 4) {
                                    scoreBadge(cand.score)
                                    Text(cand.backend)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                }
                                Text(cand.offerTitle.isEmpty ? "(untitled)" : cand.offerTitle)
                                    .font(.caption.weight(.semibold))
                                    .lineLimit(1)
                                Text(cand.offerArtist)
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                            .padding(8)
                            .background(
                                RoundedRectangle(cornerRadius: 10)
                                    .fill(isSelected ? Color.accentColor.opacity(0.12) : Color.secondary.opacity(0.06))
                            )
                            .overlay(
                                RoundedRectangle(cornerRadius: 10)
                                    .strokeBorder(isSelected ? Color.accentColor : Color.clear, lineWidth: 2)
                            )
                        }
                        .buttonStyle(.plain)
                        .help(
                            "\(cand.offerArtist.isEmpty ? "" : "\(cand.offerArtist) — ")\(cand.offerTitle.isEmpty ? "(untitled)" : cand.offerTitle) (\(cand.backend), \(cand.score)%)"
                        )
                    }
                }
            }
        }
    }

    // MARK: - Batch Row

    private func batchRow(_ item: CoverProposalItem) -> some View {
        let current = selections[item.contentId]
        let isIncluded = current != nil

        return GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .center, spacing: 10) {
                    Toggle(
                        "",
                        isOn: Binding(
                            get: { isIncluded },
                            set: { on in
                                if on {
                                    if item.localSource != nil {
                                        selections[item.contentId] = .local
                                    } else if !item.candidates.isEmpty {
                                        selections[item.contentId] = .candidate(0)
                                    }
                                } else {
                                    selections.removeValue(forKey: item.contentId)
                                }
                            }
                        )
                    )
                    .labelsHidden()
                    .toggleStyle(.checkbox)

                    VStack(alignment: .leading, spacing: 1) {
                        let fullTitle = item.title.isEmpty ? "(untitled)" : item.title
                        Text(fullTitle)
                            .font(.subheadline.weight(.semibold))
                            .lineLimit(1)
                        HStack(spacing: 6) {
                            if !item.artist.isEmpty {
                                Text(item.artist).foregroundStyle(.secondary).lineLimit(1)
                            }
                            if let summary = selectionSummary(item, choice: current) {
                                Text("· \(summary)")
                                    .foregroundStyle(isIncluded ? Color.accentColor : .secondary)
                                    .lineLimit(1)
                            }
                        }
                        .font(.caption)
                    }
                    .help(
                        item.artist.isEmpty
                            ? (item.title.isEmpty ? "(untitled)" : item.title) : "\(item.title) — \(item.artist)")

                    Spacer(minLength: 8)

                    Button("File…") {
                        pickLocalImageFile(for: item.contentId)
                    }
                    .controlSize(.mini)
                }

                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        if let localSrc = item.localSource {
                            let sel = current == .local
                            Button {
                                selections[item.contentId] = sel ? nil : .local
                            } label: {
                                VStack(spacing: 3) {
                                    ZStack {
                                        RoundedRectangle(cornerRadius: 6)
                                            .fill(Color.secondary.opacity(0.14))
                                            .frame(width: 56, height: 56)
                                        Image(systemName: "doc.richtext")
                                            .foregroundStyle(Color.accentColor)
                                    }
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 6)
                                            .strokeBorder(sel ? Color.accentColor : Color.clear, lineWidth: 2)
                                    )
                                    Text(localSrc.capitalized)
                                        .font(.caption2)
                                        .foregroundStyle(sel ? Color.accentColor : .secondary)
                                }
                            }
                            .buttonStyle(.plain)
                        }

                        if case let .file(path) = current {
                            VStack(spacing: 3) {
                                LocalImageThumb(path: path, size: 56)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: 6)
                                            .strokeBorder(Color.accentColor, lineWidth: 2)
                                    )
                                Text("Local")
                                    .font(.caption2)
                                    .foregroundStyle(Color.accentColor)
                            }
                        }

                        ForEach(Array(item.candidates.enumerated()), id: \.element.id) { idx, cand in
                            let sel = current == .candidate(idx)
                            Button {
                                selections[item.contentId] = sel ? nil : .candidate(idx)
                            } label: {
                                VStack(spacing: 3) {
                                    RemoteCoverThumb(urlString: cand.url, size: 56)
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 6)
                                                .strokeBorder(sel ? Color.accentColor : Color.clear, lineWidth: 2)
                                        )
                                    HStack(spacing: 2) {
                                        Text("\(cand.score)%")
                                            .font(.caption2.monospacedDigit().weight(sel ? .semibold : .regular))
                                            .foregroundStyle(cand.score >= 80 ? .green : .orange)
                                        Text(cand.backend.prefix(2).uppercased())
                                            .font(.caption2)
                                            .foregroundStyle(.secondary)
                                    }
                                }
                                .help("\(cand.offerArtist) — \(cand.offerTitle) (\(cand.backend), \(cand.score)%)")
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.vertical, 2)
                }
            }
        }
    }

    // MARK: - Footer & Actions

    private var skippedSummary: String? {
        var parts: [String] = []
        if review.skippedHasCover > 0 { parts.append("\(review.skippedHasCover) already had art") }
        if review.skippedAbsent > 0 { parts.append("\(review.skippedAbsent) missing on disk") }
        if review.skippedQueued > 0 { parts.append("\(review.skippedQueued) queued for transfer") }
        if review.truncated > 0 { parts.append("\(review.truncated) deferred past 100-track batch cap") }
        return parts.isEmpty ? nil : "Skipped: \(parts.joined(separator: " · "))"
    }

    private var footerNotes: some View {
        VStack(alignment: .leading, spacing: 2) {
            if let skippedSummary {
                Text(skippedSummary)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Text(
                "Embedding cover art modifies audio files (master.db is backed up first). Delete modified tracks from USB sticks in rekordbox before re-exporting."
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }

    private var buttons: some View {
        HStack {
            Button("Later") {
                model.coverReviewPresented = false
            }
            .help("Dismiss for now — reopen from Activity without re-searching")
            Spacer()
            Button("Cancel", role: .cancel) {
                model.cancelCoverReview()
            }
            .keyboardShortcut(.cancelAction)
            Button(selectedCount == 1 ? "Apply Cover" : "Apply \(selectedCount) Covers") {
                applySelections()
            }
            .buttonStyle(.borderedProminent)
            .keyboardShortcut(.defaultAction)
            .disabled(selectedCount == 0 || (model.rekordboxRunning && !model.bypassRekordboxCheck))
        }
    }

    // MARK: - Helpers

    private func initializeSelections() {
        var initial: [String: Choice] = [:]
        for item in review.tracks {
            if let def = item.defaultSelection {
                if def == -1, item.localSource != nil {
                    initial[item.contentId] = .local
                } else if def >= 0, def < item.candidates.count {
                    initial[item.contentId] = .candidate(def)
                }
            }
        }
        selections = initial
    }

    private func selectionSummary(_ item: CoverProposalItem, choice: Choice?) -> String? {
        switch choice {
        case .local:
            return "Embedded / sidecar"
        case let .candidate(idx) where idx < item.candidates.count:
            let c = item.candidates[idx]
            return "\(c.score)% \(c.backend): \(c.offerArtist) — \(c.offerTitle)"
        case let .file(path):
            return URL(fileURLWithPath: path).lastPathComponent
        default:
            return nil
        }
    }

    private func scoreBadge(_ score: UInt8) -> some View {
        let color: Color = score >= 80 ? .green : .orange
        return Text("\(score)%")
            .font(.caption2.monospacedDigit().weight(.semibold))
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .foregroundStyle(color)
            .background(color.opacity(0.14), in: Capsule())
    }

    private func pickLocalImageFile(for contentId: String) {
        let panel = NSOpenPanel()
        panel.title = "Choose Cover Image"
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = false
        panel.allowedContentTypes = [.jpeg, .png, .webP, .image]
        if panel.runModal() == .OK, let url = panel.url {
            selections[contentId] = .file(url.path)
        }
    }

    private func applySelections() {
        var out: [CoverSelectionInput] = []
        for item in review.tracks {
            guard let choice = selections[item.contentId] else { continue }
            switch choice {
            case .local:
                out.append(CoverSelectionInput(content_id: item.contentId, kind: "local", value: ""))
            case let .candidate(idx) where idx < item.candidates.count:
                out.append(
                    CoverSelectionInput(
                        content_id: item.contentId,
                        kind: "url",
                        value: item.candidates[idx].url
                    ))
            case let .file(path):
                out.append(CoverSelectionInput(content_id: item.contentId, kind: "file", value: path))
            default:
                break
            }
        }
        model.applyCoverSelections(out)
    }
}

private struct RemoteCoverThumb: View {
    let urlString: String
    let size: CGFloat

    var body: some View {
        Group {
            if let url = URL(string: urlString) {
                AsyncImage(url: url) { phase in
                    switch phase {
                    case let .success(image):
                        image
                            .resizable()
                            .scaledToFill()
                    case .failure:
                        placeholder("exclamationmark.triangle")
                    default:
                        ZStack {
                            Color.secondary.opacity(0.12)
                            ProgressView().controlSize(.small)
                        }
                    }
                }
            } else {
                placeholder("photo")
            }
        }
        .frame(width: size, height: size)
        .clipShape(RoundedRectangle(cornerRadius: 6))
    }

    private func placeholder(_ symbol: String) -> some View {
        ZStack {
            Color.secondary.opacity(0.12)
            Image(systemName: symbol).foregroundStyle(.secondary)
        }
    }
}

private struct LocalImageThumb: View {
    let path: String
    let size: CGFloat

    var body: some View {
        Group {
            if let nsImg = NSImage(contentsOfFile: path) {
                Image(nsImage: nsImg)
                    .resizable()
                    .scaledToFill()
            } else {
                ZStack {
                    Color.secondary.opacity(0.12)
                    Image(systemName: "photo").foregroundStyle(.secondary)
                }
            }
        }
        .frame(width: size, height: size)
        .clipShape(RoundedRectangle(cornerRadius: 6))
    }
}
