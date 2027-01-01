import AppKit
import SwiftUI

/// Collapsible Rekordbox Export-mode Beat Grid Deck tailored to Rekord Ripper & PhaseIt v1.0.
///
/// Header, waveform, cue bar, and grid-edit bar live in isolated child views so
/// changes in one row (playback ticks, cue edits, save status, metronome) never
/// trigger re-evaluation or relayout in sibling rows.
struct GridDeckView: View {
    @Environment(SessionModel.self) private var model
    @State private var keyMonitor: Any?

    var body: some View {
        // Fixed outer layout footprint so `NavigationSplitView`'s
        // `SplitViewChildController` never sees minSize/maxSize mutations when
        // internal deck pills, compare controls, or loading overlays toggle
        // (avoids macOS 27 `_postWindowNeedsUpdateConstraints` crash).
        Color.clear
            .frame(minWidth: 0, maxWidth: .infinity, minHeight: 246, maxHeight: 246)
            .overlay {
                GeometryReader { geo in
                    let innerWidth = max(0, geo.size.width - 24)
                    VStack(spacing: 8) {
                        ScrollView(.horizontal, showsIndicators: false) {
                            DeckHeaderRow(model: model)
                                .frame(minWidth: innerWidth, alignment: .leading)
                        }
                        .frame(maxWidth: .infinity, maxHeight: 36)
                        DeckWaveformArea(model: model)
                        ScrollView(.horizontal, showsIndicators: false) {
                            DeckCueToolbar(model: model)
                                .frame(minWidth: innerWidth, alignment: .leading)
                        }
                        .frame(maxWidth: .infinity, maxHeight: 24)
                        ScrollView(.horizontal, showsIndicators: false) {
                            DeckGridEditToolbar(model: model)
                                .frame(minWidth: innerWidth, alignment: .leading)
                        }
                        .frame(maxWidth: .infinity, maxHeight: 24)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 10)
                    .frame(width: geo.size.width, height: geo.size.height)
                }
            }
            .background(.regularMaterial)
            .clipped()
            .onAppear {
                guard keyMonitor == nil else { return }
                keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [model] event in
                    // Deck shortcuts whenever no text editor has focus.
                    if let responder = NSApp.keyWindow?.firstResponder, responder is NSText {
                        return event
                    }
                    guard model.deckShown, !model.deck.audioPath.isEmpty else { return event }

                    let mods = event.modifierFlags.intersection([.command, .option, .control, .shift])
                    if event.type == .keyDown && event.keyCode == 6 { // Z -> Undo / Redo
                        if mods == .command {
                            if model.deckCanUndo { model.undoDeckEdit() }
                            return nil
                        }
                        if mods == [.command, .shift] {
                            if model.deckCanRedo { model.redoDeckEdit() }
                            return nil
                        }
                    }

                    if event.type == .keyDown && (event.keyCode == 123 || event.keyCode == 124) {
                        let dir = event.keyCode == 123 ? -1 : 1
                        if mods.isEmpty {
                            model.jumpBeats(dir)
                            return nil
                        }
                        if mods == .shift {
                            model.jumpBeats(dir * 8)
                            return nil
                        }
                    }

                    guard mods.isEmpty else { return event }

                    if event.keyCode == 49 { // Space
                        if event.type == .keyDown {
                            if !event.isARepeat {
                                model.audioDeck.togglePlay()
                            }
                            return nil
                        }
                        return event
                    }
                    if event.keyCode == 8 { // C -> CDJ Cue
                        if event.type == .keyDown {
                            if !event.isARepeat {
                                model.audioDeck.cuePressDown()
                            }
                            return nil
                        } else if event.type == .keyUp {
                            if model.audioDeck.isCuePreviewing {
                                model.audioDeck.cuePressUp()
                                return nil
                            }
                        }
                    }
                    if event.type == .keyDown && !event.isARepeat {
                        // Number keys 1..8 -> Hot Cues A..H (Rekordbox Export mode)
                        let hotSlot: Int64? =
                            switch event.keyCode {
                            case 18: 1 // 1 -> A
                            case 19: 2 // 2 -> B
                            case 20: 3 // 3 -> C
                            case 21: 4 // 4 -> D
                            case 23: 5 // 5 -> E
                            case 22: 6 // 6 -> F
                            case 26: 7 // 7 -> G
                            case 28: 8 // 8 -> H
                            default: nil
                            }
                        if let slot = hotSlot {
                            model.pressHotCue(slot: slot)
                            return nil
                        }
                        if event.keyCode == 46 { // M -> Add Memory Cue
                            model.addMemoryCue()
                            return nil
                        }
                        if event.keyCode == 12 { // Q -> Toggle Quantize
                            model.deckQuantize.toggle()
                            return nil
                        }
                    }
                    return event
                }
            }
            .onDisappear {
                if let monitor = keyMonitor {
                    NSEvent.removeMonitor(monitor)
                    keyMonitor = nil
                }
            }
    }
}

// MARK: - Isolated Deck Rows

private struct DeckDivider: View {
    var height: CGFloat = 16
    var body: some View {
        Rectangle()
            .fill(.separator)
            .frame(width: 1, height: height)
    }
}

private struct DeckHeaderRow: View {
    @Bindable var model: SessionModel

    private var track: Track? { model.deckTrack }

    var body: some View {
        HStack(spacing: 10) {
            // Track summary
            ArtworkView(path: track?.artworkPath, size: 34)
            VStack(alignment: .leading, spacing: 1) {
                Text(track?.displayTitle ?? "Select a track to inspect its beat grid")
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                HStack(spacing: 6) {
                    if let artist = track?.artist, !artist.isEmpty {
                        Text(artist).foregroundStyle(.secondary).lineLimit(1)
                    }
                    if !model.deckRegime.isEmpty {
                        pill(model.deckRegime.capitalized, color: model.deckRegime == "constant" ? .blue : .purple)
                    }
                    if !model.activeDeckBeats.isEmpty {
                        pill("\(model.deckDominantMeter)/4", color: .secondary)
                    }
                    if !model.activeDeckAnchors.isEmpty {
                        pill(
                            "\(model.activeDeckAnchors.count) anchor\(model.activeDeckAnchors.count == 1 ? "" : "s")",
                            color: .purple)
                    }
                    DeckSavePill(model: model)
                }
                .font(.caption)
            }
            .frame(minWidth: 40, maxWidth: .infinity, alignment: .leading)

            // Transport & Metronome controls
            HStack(spacing: 6) {
                DeckPlayButton(audioDeck: model.audioDeck, disabled: !model.deckHasAudio)

                DeckCueButton(audioDeck: model.audioDeck, disabled: !model.deckHasAudio)

                DeckMetronomeControls(
                    audioDeck: model.audioDeck,
                    disabled: model.activeDeckBeats.isEmpty
                )

                DeckTimecodeLabel(
                    audioDeck: model.audioDeck,
                    fallbackDuration: model.deck.durationSec
                )

                DeckDivider(height: 16).padding(.horizontal, 1)

                Button {
                    model.deckPointsPerSec = max(25.0, model.deckPointsPerSec / 1.35)
                } label: {
                    Image(systemName: "minus.magnifyingglass")
                }
                .buttonStyle(.borderless)
                .help("Zoom Out")

                Button {
                    model.deckPointsPerSec = min(400.0, model.deckPointsPerSec * 1.35)
                } label: {
                    Image(systemName: "plus.magnifyingglass")
                }
                .buttonStyle(.borderless)
                .help("Zoom In")
            }
            .fixedSize()

            Spacer(minLength: 4)

            // Before / After A/B toggle (when grid differs from pre-edit baseline)
            if model.deckHasComparison {
                Picker("Grid", selection: $model.deckCompareMode) {
                    Text("Original").tag(SessionModel.DeckCompareMode.original)
                    Text(model.deckHasPhaseItResult ? "PhaseIt" : "Edited")
                        .tag(SessionModel.DeckCompareMode.edited)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(width: 142)
                .controlSize(.small)
                .help("A/B compare pre-edit Rekordbox grid against PhaseIt / edited grid while listening")
            }

            DeckHeaderActions(model: model, track: track)
        }
        .frame(height: 36)
    }

    private func pill(_ text: String, color: Color) -> some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 5)
            .padding(.vertical, 1)
            .foregroundStyle(color)
            .background(color.opacity(0.14), in: Capsule())
    }
}

private struct DeckHeaderActions: View {
    let model: SessionModel
    let track: Track?

    var body: some View {
        HStack(spacing: 6) {
            Button {
                model.undoDeckEdit()
            } label: {
                Image(systemName: "arrow.uturn.backward")
            }
            .buttonStyle(.borderless)
            .disabled(!model.deckCanUndo)
            .help("Undo Deck Edit (⌘Z)")

            Button {
                model.redoDeckEdit()
            } label: {
                Image(systemName: "arrow.uturn.forward")
            }
            .buttonStyle(.borderless)
            .disabled(!model.deckCanRedo)
            .help("Redo Deck Edit (⇧⌘Z)")

            let isLocked = track?.locked ?? false
            Button {
                model.toggleDeckTrackLock()
            } label: {
                // Anchor `lock.open` to `lock.fill`'s leading edge so the lock body
                // stays dead-center and the button width never changes.
                Image(systemName: "lock.fill")
                    .hidden()
                    .overlay(alignment: .leading) {
                        Image(systemName: isLocked ? "lock.fill" : "lock.open")
                            .foregroundStyle(isLocked ? Color.accentColor : .secondary)
                    }
                    .frame(width: 20, height: 14)
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .disabled(track == nil || !model.deckCanWrite)
            .help(
                isLocked
                    ? "Analysis Locked in Rekordbox (click to unlock)"
                    : "Analysis Unlocked (click to lock beat grid & cues in Rekordbox)")

            Button {
                model.closeDeck()
            } label: {
                Image(systemName: "xmark")
            }
            .buttonStyle(.borderless)
            .help("Close Beat Grid Deck")
        }
        .fixedSize()
    }
}

/// Calm status pill next to the left-side beat characteristics. Normal 250 ms
/// auto-saves stay silent (zero layout shift or flicker); only Rekordbox-blocked
/// or failed saves surface a pill.
private struct DeckSavePill: View {
    let model: SessionModel

    var body: some View {
        switch model.deckSaveStatus {
        case .idle, .saving, .saved:
            EmptyView()
        case .pendingRekordbox:
            Text("Pending")
                .font(.caption2.weight(.medium))
                .padding(.horizontal, 5)
                .padding(.vertical, 1)
                .foregroundStyle(.orange)
                .background(Color.orange.opacity(0.14), in: Capsule())
                .help("Changes will save automatically once Rekordbox is closed")
        case .failed:
            Button {
                model.retryDeckSave()
            } label: {
                Text("Retry Save")
                    .font(.caption2.weight(.medium))
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .foregroundStyle(.red)
                    .background(Color.red.opacity(0.14), in: Capsule())
            }
            .buttonStyle(.plain)
            .help("Auto-save failed — click to retry")
        }
    }
}

private struct DeckWaveformArea: View {
    let model: SessionModel

    var body: some View {
        VStack(spacing: 4) {
            ZStack {
                DetailWaveformView(
                    audioDeck: model.audioDeck,
                    detailRGB: model.deck.detailRGB,
                    waveformFPS: model.deck.waveformFPS,
                    durationSec: max(model.audioDeck.durationSec, model.deck.durationSec),
                    pointsPerSec: model.deckPointsPerSec,
                    beats: model.activeDeckBeats,
                    anchorsSec: model.activeDeckAnchors,
                    cues: model.deckCues,
                    onScrub: { target in
                        model.audioDeck.seek(to: target)
                    },
                    onZoom: { nextPps in
                        model.deckPointsPerSec = nextPps
                    }
                )
                .frame(height: 86)

                if model.deck.loading {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text("Loading 3-band waveform…").font(.caption)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(.ultraThinMaterial, in: Capsule())
                } else if model.deck.phaseItBusy {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text(model.analyze.kind == .downloading ? model.analyze.text : "Analyzing with PhaseIt v1.0…")
                            .font(.caption)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .background(.ultraThinMaterial, in: Capsule())
                } else if !model.deck.error.isEmpty {
                    Label(model.deck.error, systemImage: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(.ultraThinMaterial, in: Capsule())
                } else if let audioErr = model.audioDeck.audioError {
                    Label(audioErr, systemImage: "speaker.slash")
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 5)
                        .background(.ultraThinMaterial, in: Capsule())
                }
            }

            OverviewWaveformView(
                audioDeck: model.audioDeck,
                overviewRGB: model.deck.overviewRGB,
                durationSec: max(model.audioDeck.durationSec, model.deck.durationSec),
                pointsPerSec: model.deckPointsPerSec,
                anchorsSec: model.activeDeckAnchors,
                cues: model.deckCues
            ) { target in
                model.audioDeck.seek(to: target)
            }
            .frame(height: 28)
        }
    }
}

private struct DeckCueToolbar: View {
    let model: SessionModel

    var body: some View {
        let noAudio = !model.deckHasAudio
        HStack(spacing: 6) {
            // Rekordbox-style red Q Quantize toggle
            Button {
                model.deckQuantize.toggle()
            } label: {
                Text("Q")
                    .font(.system(size: 10, weight: .heavy))
                    .foregroundStyle(model.deckQuantize ? .white : .secondary)
                    .frame(width: 22, height: 20)
                    .background(
                        RoundedRectangle(cornerRadius: 4)
                            .fill(model.deckQuantize ? Color.red : Color.secondary.opacity(0.14))
                    )
            }
            .buttonStyle(.plain)
            .fixedSize()
            .help(
                model.deckQuantize
                    ? "Quantize On (Q): new Hot Cues and Memory Cues snap to the nearest beat"
                    : "Quantize Off (Q): cues drop at exact freehand playhead time")

            DeckDivider(height: 16)

            // Hot Cue Pads A–H (keys 1–8) using Rekordbox Colorful palette
            HStack(spacing: 4) {
                ForEach(Int64(1)...Int64(8), id: \.self) { slot in
                    let cue = model.hotCue(slot: slot)
                    let kind = CueMark.hotCueKind(forSlot: slot)
                    let letter = String(UnicodeScalar(UInt8(64 + slot)))
                    let padColor = CueMark.rekordboxColor(kind: kind, isLoop: cue?.isLoop ?? false)
                    let padFg = CueMark.rekordboxForeground(kind: kind, isLoop: cue?.isLoop ?? false)
                    Button {
                        if NSEvent.modifierFlags.contains(.option), cue != nil {
                            model.deleteHotCue(slot: slot)
                        } else {
                            model.pressHotCue(slot: slot)
                        }
                    } label: {
                        HStack(spacing: 3) {
                            Text(letter)
                                .font(.system(size: 10, weight: .bold))
                            if let cue {
                                Text(cue.formattedTime)
                                    .font(.system(size: 9).monospacedDigit())
                                    .opacity(0.88)
                            }
                        }
                        .foregroundStyle(cue != nil ? padFg : .secondary)
                        .padding(.horizontal, cue != nil ? 6 : 0)
                        .frame(minWidth: 26, maxWidth: cue != nil ? 68 : 26, minHeight: 20, maxHeight: 20)
                        .background(
                            RoundedRectangle(cornerRadius: 4)
                                .fill(cue != nil ? padColor : Color.secondary.opacity(0.13))
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 4)
                                .strokeBorder(
                                    cue != nil ? padColor : padColor.opacity(0.35),
                                    lineWidth: cue != nil ? 0.5 : 0.75
                                )
                        )
                    }
                    .buttonStyle(.plain)
                    .disabled(noAudio)
                    .help(
                        cue.map {
                            "Hot Cue \(letter) at \($0.formattedTime) — click or press \(slot) to jump & play (Option-click or right-click to clear)"
                        } ?? "Hot Cue \(letter) (empty) — click or press \(slot) to set here"
                    )
                    .contextMenu {
                        if let cue {
                            Button("Jump & Play (\(cue.formattedTime))") {
                                model.audioDeck.jumpAndPlay(to: cue.timeSec)
                            }
                            Button("Jump & Pause") {
                                model.audioDeck.pause()
                                model.audioDeck.seek(to: cue.timeSec)
                            }
                            Button("Move Hot Cue \(letter) Here") {
                                model.setHotCue(slot: slot)
                            }
                            Divider()
                            Button("Delete Hot Cue \(letter)", role: .destructive) {
                                model.deleteHotCue(slot: slot)
                            }
                        } else {
                            Button("Set Hot Cue \(letter) Here") {
                                model.setHotCue(slot: slot)
                            }
                        }
                    }
                }
            }
            .fixedSize()

            Spacer(minLength: 8)

            // Pioneer CDJ Memory Cue CALL ◀ / ▶ & + / − Memory
            HStack(spacing: 4) {
                ControlGroup {
                    Button {
                        model.callMemoryCue(direction: -1)
                    } label: {
                        Image(systemName: "chevron.left")
                    }
                    .disabled(model.memoryCues.isEmpty)
                    .help("Previous Memory Cue")
                    Button {
                        model.callMemoryCue(direction: 1)
                    } label: {
                        Image(systemName: "chevron.right")
                    }
                    .disabled(model.memoryCues.isEmpty)
                    .help("Next Memory Cue")
                }
                .controlSize(.small)

                Button {
                    model.addMemoryCue()
                } label: {
                    Label("Memory", systemImage: "plus")
                }
                .controlSize(.small)
                .disabled(noAudio)
                .help("Add Memory Cue at playhead (M)")

                DeckDeleteMemoryCueButton(model: model, audioDeck: model.audioDeck)
            }
            .fixedSize()
        }
        .frame(height: 24)
    }
}

/// Isolated so `audioDeck.playheadSec` ticks only update this trash button's disabled state.
private struct DeckDeleteMemoryCueButton: View {
    let model: SessionModel
    let audioDeck: AudioDeckController

    var body: some View {
        let curMs = Int64((audioDeck.playheadSec * 1000.0).rounded())
        let near = model.memoryCues.contains { abs($0.inMsec - curMs) <= 250 }
        Button {
            model.deleteMemoryCueNearPlayhead()
        } label: {
            Image(systemName: "trash")
        }
        .controlSize(.small)
        .disabled(!near)
        .help("Delete Memory Cue at playhead")
    }
}

/// Isolated from cues, save status, and playback ticks so `Menu` + `Picker(.segmented)`
/// never relayout when adding/deleting cues or playing audio.
private struct DeckGridEditToolbar: View {
    @Bindable var model: SessionModel

    private var currentPlayheadMs: Double { model.audioDeck.interpolatedPlayheadSec() * 1000.0 }

    var body: some View {
        let noGrid = model.deckWorkingBeats.isEmpty
        HStack(spacing: 8) {
            Menu {
                ForEach(PhaseItMode.allCases) { mode in
                    Button(mode.description) {
                        model.analyzeInDeck(mode: mode)
                    }
                }
            } label: {
                Label("Analyze", systemImage: "waveform.path.ecg")
            } primaryAction: {
                model.analyzeInDeck()
            }
            .controlSize(.small)
            .fixedSize()
            .disabled(!model.deckHasAudio || model.deckPhaseItBusy)
            .help("Run PhaseIt v1.0 on this track (auto-saves; press ⌘Z to undo)")

            DeckDivider(height: 16)

            Picker("Scope", selection: $model.deckEditScope) {
                ForEach(GridEditScope.allCases) { s in
                    Text(s.label).tag(s)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .frame(width: 158)
            .controlSize(.small)
            .help("Edit the whole track, or make adjustments from the current playhead position onward")

            DeckDivider(height: 16)

            Button {
                model.applyDeckEdit([
                    "op": "set_first_beat_here",
                    "playhead_ms": currentPlayheadMs,
                    "meter": Int(model.deckDominantMeter),
                    "scope": model.deckEditScope.rawValue,
                ])
            } label: {
                HStack(spacing: 4) {
                    Text("1")
                        .font(.caption2.weight(.heavy).monospacedDigit())
                        .foregroundStyle(.white)
                        .frame(width: 14, height: 14)
                        .background(Color.red, in: RoundedRectangle(cornerRadius: 3))
                    Text("Bar 1")
                }
            }
            .controlSize(.small)
            .fixedSize()
            .disabled(noGrid)
            .help("Set Bar 1 at the current playhead position")

            DeckDivider(height: 16)

            ControlGroup {
                Button {
                    shiftMs(-10)
                } label: {
                    Image(systemName: "chevron.left.2")
                }
                .help("Shift grid left 10 ms")
                Button {
                    shiftMs(-1)
                } label: {
                    Image(systemName: "chevron.left")
                }
                .help("Shift grid left 1 ms")
                Button {
                    shiftMs(1)
                } label: {
                    Image(systemName: "chevron.right")
                }
                .help("Shift grid right 1 ms")
                Button {
                    shiftMs(10)
                } label: {
                    Image(systemName: "chevron.right.2")
                }
                .help("Shift grid right 10 ms")
            }
            .controlSize(.small)
            .fixedSize()
            .disabled(noGrid)

            ControlGroup {
                Button {
                    shiftBeat(-1)
                } label: {
                    Text("← Beat")
                }
                .help("Shift grid earlier by 1 beat")
                Button {
                    shiftBeat(1)
                } label: {
                    Text("Beat →")
                }
                .help("Shift grid later by 1 beat")
            }
            .controlSize(.small)
            .fixedSize()
            .disabled(noGrid)

            DeckDivider(height: 16)

            HStack(spacing: 3) {
                Button("÷2") { scaleTempo(0.5) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Halve BPM")
                Button("−0.1") { nudgeBpm(-0.1) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Decrease BPM by 0.1")
                Button("−.01") { nudgeBpm(-0.01) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Decrease BPM by 0.01")

                DeckBpmField(model: model, disabled: noGrid) { target in
                    setExactBpm(target)
                }

                Button("+.01") { nudgeBpm(0.01) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Increase BPM by 0.01")
                Button("+0.1") { nudgeBpm(0.1) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Increase BPM by 0.1")
                Button("×2") { scaleTempo(2.0) }
                    .controlSize(.small)
                    .disabled(noGrid)
                    .help("Double BPM")
            }
            .fixedSize()

            Spacer(minLength: 4)

            Button {
                model.applyDeckEdit([
                    "op": "toggle_anchor",
                    "playhead_ms": currentPlayheadMs,
                ])
            } label: {
                Label("Anchor", systemImage: "rhombus")
            }
            .controlSize(.small)
            .fixedSize()
            .disabled(noGrid)
            .help("Add or remove a dynamic split anchor at the playhead")
        }
        .frame(height: 24)
    }

    private func shiftMs(_ delta: Double) {
        model.applyDeckEdit([
            "op": "shift_ms",
            "delta_ms": delta,
            "playhead_ms": currentPlayheadMs,
            "scope": model.deckEditScope.rawValue,
        ])
    }

    private func shiftBeat(_ dir: Int) {
        model.applyDeckEdit([
            "op": "shift_beat",
            "direction": dir,
            "playhead_ms": currentPlayheadMs,
            "scope": model.deckEditScope.rawValue,
        ])
    }

    private func nudgeBpm(_ delta: Double) {
        guard let cur = model.deckLiveBpm else { return }
        setExactBpm(cur + delta)
    }

    private func setExactBpm(_ target: Double) {
        model.applyDeckEdit([
            "op": "adjust_bpm",
            "target_bpm": target,
            "pivot_ms": currentPlayheadMs,
            "scope": model.deckEditScope.rawValue,
        ])
    }

    private func scaleTempo(_ factor: Double) {
        model.applyDeckEdit([
            "op": "scale_tempo",
            "factor": factor,
            "pivot_ms": currentPlayheadMs,
            "scope": model.deckEditScope.rawValue,
        ])
    }
}

// MARK: - Isolated Subviews (Prevent Parent Deck Re-evaluation During Playback)

private struct DeckPlayButton: View {
    let audioDeck: AudioDeckController
    let disabled: Bool

    var body: some View {
        Button {
            audioDeck.togglePlay()
        } label: {
            Image(systemName: audioDeck.isPlaying && !audioDeck.isCuePreviewing ? "pause.fill" : "play.fill")
                .frame(width: 20, height: 18)
        }
        .buttonStyle(.borderedProminent)
        .controlSize(.small)
        .disabled(disabled)
        .help(
            "Play / Pause (Space; press while holding CUE to latch playback) · Beat Jump: ← / → (±1 beat), Shift+← / → (±8 beats)"
        )
    }
}

/// Pioneer CDJ / Rekordbox CUE button:
/// - Paused away from Cue: tap to set Cue at playhead
/// - Paused at Cue: hold for temporary playback (release snaps back; press Play/Space to latch)
/// - Playing: tap to stop and return to Cue
private struct DeckCueButton: View {
    let audioDeck: AudioDeckController
    let disabled: Bool
    @State private var isPressed = false

    var body: some View {
        let active = isPressed || audioDeck.isCuePreviewing
        Text("CUE")
            .font(.system(size: 10, weight: .bold))
            .foregroundStyle(active ? .white : .primary)
            .frame(width: 36, height: 22)
            .background(
                RoundedRectangle(cornerRadius: 5)
                    .fill(active ? Color.orange : Color.secondary.opacity(0.16))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 5)
                    .strokeBorder(
                        active ? Color.orange : Color.secondary.opacity(0.22),
                        lineWidth: 0.5
                    )
            )
            .contentShape(Rectangle())
            .opacity(disabled ? 0.45 : 1.0)
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { _ in
                        guard !disabled, !isPressed else { return }
                        isPressed = true
                        audioDeck.cuePressDown()
                    }
                    .onEnded { _ in
                        guard isPressed else { return }
                        isPressed = false
                        audioDeck.cuePressUp()
                    }
            )
            .help("CDJ Cue (C): tap while paused to set, hold at Cue to preview, tap while playing to return to Cue")
    }
}

/// Solid-blue active metronome toggle + compact Rekordbox-style metronome volume slider.
/// Fixed geometry so toggling never shifts surrounding controls.
private struct DeckMetronomeControls: View {
    @Bindable var audioDeck: AudioDeckController
    let disabled: Bool

    var body: some View {
        HStack(spacing: 5) {
            Button {
                audioDeck.metronomeEnabled.toggle()
            } label: {
                Image(systemName: "metronome.fill")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(audioDeck.metronomeEnabled ? .white : .primary)
                    .frame(width: 28, height: 22)
                    .background(
                        RoundedRectangle(cornerRadius: 5)
                            .fill(audioDeck.metronomeEnabled ? Color.accentColor : Color.secondary.opacity(0.16))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 5)
                            .strokeBorder(
                                audioDeck.metronomeEnabled ? Color.accentColor : Color.secondary.opacity(0.22),
                                lineWidth: 0.5
                            )
                    )
            }
            .buttonStyle(.plain)
            .disabled(disabled)
            .opacity(disabled ? 0.45 : 1.0)
            .help(
                audioDeck.metronomeEnabled
                    ? "Metronome On (click to mute)"
                    : "Metronome Off (high click on Bar 1, soft click on beats 2..M)")

            Slider(
                value: Binding(
                    get: { Double(audioDeck.metronomeVolume) },
                    set: { audioDeck.metronomeVolume = Float($0) }
                ),
                in: 0.0...1.0
            )
            .controlSize(.mini)
            .frame(width: 58)
            .disabled(disabled)
            .opacity(audioDeck.metronomeEnabled ? 1.0 : 0.45)
            .help("Metronome Volume (\(Int((audioDeck.metronomeVolume * 100).rounded()))%)")
        }
        .fixedSize()
    }
}

private struct DeckTimecodeLabel: View {
    let audioDeck: AudioDeckController
    let fallbackDuration: Double

    var body: some View {
        let total = max(audioDeck.durationSec, fallbackDuration)
        Text("\(formatTime(audioDeck.playheadSec)) / \(formatTime(total))")
            .font(.caption.monospacedDigit())
            .foregroundStyle(.secondary)
            .frame(width: 96, alignment: .trailing)
    }

    private func formatTime(_ sec: Double) -> String {
        let s = max(0, sec)
        let mins = Int(s) / 60
        let rem = s - Double(mins * 60)
        return String(format: "%d:%04.1f", mins, rem)
    }
}

private struct DeckBpmField: View {
    let model: SessionModel
    let disabled: Bool
    let onCommit: (Double) -> Void

    @State private var bpmInput = ""
    @State private var editing = false

    var body: some View {
        TextField("BPM", text: $bpmInput, onEditingChanged: { editing = $0 })
            .textFieldStyle(.roundedBorder)
            .font(.caption.monospacedDigit())
            .multilineTextAlignment(.trailing)
            .frame(width: 62)
            .controlSize(.small)
            .disabled(disabled)
            .onSubmit {
                if let v = Double(bpmInput), v >= 40, v <= 240 {
                    onCommit(v)
                } else if let cur = model.deckLiveBpm {
                    bpmInput = String(format: "%.2f", cur)
                }
            }
            .onChange(of: model.deckLiveBpm) { _, newValue in
                if !editing, let bpm = newValue {
                    bpmInput = String(format: "%.2f", bpm)
                }
            }
            .onAppear {
                if let bpm = model.deckLiveBpm {
                    bpmInput = String(format: "%.2f", bpm)
                }
            }
    }
}
