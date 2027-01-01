import RekordRipperBridge
import SwiftUI

// Plain Swift copies of what the session reports, so views never hold a Rust
// pointer and SwiftUI can diff them.

enum Tone: UInt8 {
    case plain, strong, active, warn, good, bad, muted

    var color: Color {
        switch self {
        case .plain, .strong: .primary
        case .active: .blue
        case .warn: .orange
        case .good: .green
        case .bad: .red
        case .muted: .secondary
        }
    }
}

struct Track: Identifiable, Hashable {
    enum Origin: UInt8 { case local, cloud, stream }

    let id: String
    let uuid: String
    let title: String
    let artist: String
    /// Hundredths of a beat per minute.
    let bpm: Int64?
    let key: String
    let lengthSecs: Int64?
    let cueCount: Int64
    let locked: Bool
    let fileType: String
    let artworkPath: String?
    let origin: Origin
    /// nil for a stream, or a file rekordbox cannot open.
    let lossless: Bool?
    /// nil when it cannot be told.
    let present: Bool?

    init(_ v: TrackRowViewRef) {
        id = v.id().toString()
        uuid = v.uuid().toString()
        title = v.title().toString()
        artist = v.artist().toString()
        bpm = v.bpm()
        key = v.key().toString()
        lengthSecs = v.length_secs()
        cueCount = v.cue_count()
        locked = v.locked()
        fileType = v.file_type().toString()
        let art = v.artwork_path().toString()
        artworkPath = art.isEmpty ? nil : art
        origin = Origin(rawValue: v.origin()) ?? .local
        lossless =
            switch v.lossless() {
            case 1: true
            case 0: false
            default: nil
            }
        present =
            switch v.present() {
            case 1: true
            case 0: false
            default: nil
            }
    }

    var displayTitle: String { title.isEmpty ? "(untitled)" : title }
    var bpmValue: Double { bpm.map { Double($0) / 100 } ?? 0 }
    var bpmText: String { bpm.map { String(format: "%.2f", Double($0) / 100) } ?? "—" }
    var lengthText: String {
        guard let s = lengthSecs else { return "—" }
        return String(format: "%d:%02d", s / 60, s % 60)
    }
    var missing: Bool { present == false }
    var analysed: Bool { locked || cueCount > 0 }
}

struct StatusMessage: Equatable {
    enum Level: UInt8 { case info, warn, error, ok }
    var text = ""
    var level = Level.info

    init() {}

    init(_ s: StatusFfi) {
        text = s.text.toString()
        level = Level(rawValue: s.level) ?? .info
    }
}

extension StatusMessage.Level {
    var tone: Tone {
        switch self {
        case .info: .plain
        case .warn: .warn
        case .error: .bad
        case .ok: .good
        }
    }

    var symbol: String {
        switch self {
        case .info: "info.circle"
        case .warn: "exclamationmark.triangle"
        case .error: "xmark.octagon"
        case .ok: "checkmark.circle"
        }
    }
}

/// The step a notice or queue entry points at.
enum Step: UInt8 {
    case none, openBuyPage, research, fillBasket, nextBasketBatch, importDownloads, checkDownloads, force,
        forget, review, allowWrites, undo

    /// A button title, or nil where the app has nothing to offer: it never
    /// searches an empty selection, so an empty basket cannot come up.
    var title: String? {
        switch self {
        case .none, .fillBasket: nil
        case .nextBasketBatch: "Search Next Batch"
        case .allowWrites: "Allow Writes…"
        case .openBuyPage: "Open Buy Page"
        case .research: "Search Again"
        case .importDownloads: "Import"
        case .checkDownloads: "Check"
        case .force: "Force…"
        case .forget: "Forget"
        case .review: "Review…"
        case .undo: "Undo"
        }
    }
}

struct Notice: Identifiable, Equatable {
    let id: UInt64
    let level: StatusMessage.Level
    let text: String
    let step: Step

    init(id: UInt64, level: StatusMessage.Level, text: String, step: Step) {
        self.id = id
        self.level = level
        self.text = text
        self.step = step
    }

    init(_ v: NoticeViewRef) {
        id = v.id()
        level = StatusMessage.Level(rawValue: v.level()) ?? .info
        text = v.text().toString()
        step = Step(rawValue: v.action()) ?? .none
    }
}

/// What the library table shows.
enum Scope: Hashable {
    case discovery
    /// A `CollectionCount.code`.
    case collection(UInt8)
    case playlist(String)

    static let library = Scope.collection(0)
}

struct CollectionCount: Identifiable, Equatable {
    let code: UInt8
    let title: String
    let count: UInt32

    var id: UInt8 { code }

    init(_ v: CollectionViewRef, count: UInt32) {
        code = v.code()
        title = v.title().toString()
        self.count = count
    }

    var symbol: String {
        switch code {
        case 0: "music.note.list"
        case 1: "arrow.up.circle"
        case 2: "waveform.badge.exclamationmark"
        case 3: "questionmark.folder"
        default: "wand.and.stars"
        }
    }
}

struct PlaylistNode: Identifiable, Hashable {
    let id: String
    let name: String
    /// `nil` at the top level, otherwise the enclosing folder's id.
    let parent: String?
    let folder: Bool
    let smart: Bool
    /// nil for a playlist, so an outline shows no disclosure triangle.
    var children: [PlaylistNode]?

    /// Holds tracks the app can add, remove and reorder.
    var editable: Bool { !folder && !smart }

    /// Nests the flat, parent-first list the session reports.
    static func tree(_ list: RustVec<PlaylistView>) -> [PlaylistNode] {
        var byParent: [String: [(String, String, Bool, Bool)]] = [:]
        for v in list {
            let entry = (v.id().toString(), v.name().toString(), v.folder(), v.smart())
            byParent[v.parent().toString(), default: []].append(entry)
        }
        func build(_ parent: String) -> [PlaylistNode] {
            (byParent[parent] ?? []).map { id, name, folder, smart in
                PlaylistNode(
                    id: id,
                    name: name,
                    parent: parent.isEmpty ? nil : parent,
                    folder: folder,
                    smart: smart,
                    children: folder ? build(id) : nil
                )
            }
        }
        // Top-level nodes report an empty parent.
        return build("")
    }
}

/// One `config.toml` key, as the core describes it.
struct Setting: Identifiable, Equatable {
    enum Kind: UInt8 {
        case bool, integer, number, text, path, list, choice
    }

    struct Choice: Hashable {
        let value: String
        let label: String
    }

    /// `section.key`, as in the file.
    let id: String
    let group: String
    let label: String
    let help: String
    let kind: Kind
    let range: ClosedRange<Double>
    let choices: [Choice]
    let value: String

    init(_ v: SettingViewRef) {
        id = v.key().toString()
        group = v.group().toString()
        label = v.label().toString()
        help = v.help().toString()
        kind = Kind(rawValue: v.kind()) ?? .text
        range = v.min()...max(v.min(), v.max())
        choices = zip(v.choices(), v.choice_labels()).map {
            Choice(value: $0.as_str().toString(), label: $1.as_str().toString())
        }
        value = v.value().toString()
    }
}

/// One `credentials.toml` key. A secret's value never leaves the core.
struct CredentialSetting: Identifiable, Equatable {
    let id: String
    let group: String
    let label: String
    let secret: Bool
    let set: Bool
    /// An environment variable or a file is used instead of what is saved.
    let overridden: Bool
    let note: String
    let value: String

    init(_ v: CredentialViewRef) {
        id = v.key().toString()
        group = v.group().toString()
        label = v.label().toString()
        secret = v.secret()
        set = v.set()
        overridden = v.overridden()
        note = v.note().toString()
        value = v.value().toString()
    }
}

struct Suggestion: Identifiable, Equatable {
    let id: String
    /// Analysis would go from the inspected track to this one.
    let outgoing: Bool
}

struct CueMark: Equatable {
    let ms: Int64
    let endMs: Int64?
    /// 0 for a memory cue, otherwise a hot cue slot.
    let kind: Int64

    init(ms: Int64, endMs: Int64?, kind: Int64) {
        self.ms = ms
        self.endMs = endMs
        self.kind = kind
    }

    init(_ v: CueMarkViewRef) {
        ms = v.ms()
        let end = v.end_ms()
        endMs = end >= 0 ? end : nil
        kind = v.kind()
    }

    var hot: Bool { Self.hotCueSlot(forKind: kind) != nil }

    /// Map 1-based hot cue slot (1..=8 → A..H) to Rekordbox `djmdCue.Kind`
    /// (1..=3 = A..C, 5..=9 = D..H; Rekordbox skips Kind 4).
    static func hotCueKind(forSlot slot: Int64) -> Int64 {
        switch slot {
        case 1...3: return slot
        case 4...8: return slot + 1
        default: return 0
        }
    }

    /// Map Rekordbox `djmdCue.Kind` (1..=3, 5..=9) back to 1-based hot cue slot (1..=8 → A..H).
    static func hotCueSlot(forKind kind: Int64) -> Int64? {
        switch kind {
        case 1...3: return kind
        case 5...9: return kind - 1
        default: return nil
        }
    }

    /// Exact Rekordbox 7 "Colorful" palette for Hot Cues A–H (`djmdCue.Kind` 1..3, 5..9),
    /// classic red for Memory Cues (`kind == 0`), and orange for Loops.
    static func rekordboxColor(kind: Int64, isLoop: Bool = false) -> Color {
        if isLoop { return Color(red: 1.0, green: 0.58, blue: 0.12) }
        switch kind {
        case 1: return Color(red: 235 / 255, green: 75 / 255, blue: 113 / 255) // A #EB4B71
        case 2: return Color(red: 98 / 255, green: 170 / 255, blue: 215 / 255) // B #62AAD7
        case 3: return Color(red: 140 / 255, green: 191 / 255, blue: 82 / 255) // C #8CBF52
        case 5: return Color(red: 162 / 255, green: 116 / 255, blue: 247 / 255) // D #A274F7
        case 6: return Color(red: 104 / 255, green: 207 / 255, blue: 120 / 255) // E #68CF78
        case 7: return Color(red: 209 / 255, green: 107 / 255, blue: 50 / 255) // F #D16B32
        case 8: return Color(red: 58 / 255, green: 89 / 255, blue: 246 / 255) // G #3A59F6
        case 9: return Color(red: 192 / 255, green: 176 / 255, blue: 57 / 255) // H #C0B039
        default: return Color(red: 1.0, green: 0.24, blue: 0.20) // Memory cue red
        }
    }

    /// High-contrast foreground (black on bright Rekordbox pads, white on deep blue/red).
    static func rekordboxForeground(kind: Int64, isLoop: Bool = false) -> Color {
        if isLoop { return .black.opacity(0.88) }
        switch kind {
        case 1, 2, 3, 5, 6, 7, 9: return .black.opacity(0.88)
        default: return .white
        }
    }

    var displayColor: Color {
        Self.rekordboxColor(kind: kind, isLoop: endMs != nil)
    }
}

/// What the inspector shows about one track beyond its row.
struct Inspection: Equatable {
    let trackId: String
    var suggestions: [Suggestion] = []
    var cueMarks: [CueMark] = []
}

struct ShopStatus: Equatable {
    enum Kind: UInt8 { case idle, searching, results, failed }
    var kind = Kind.idle
    var text = ""
    var done: UInt32 = 0
    var total: UInt32 = 0
    var searchesOutstanding: UInt32 = 0
    var elapsedSecs: UInt64 = 0

    init() {}

    init(_ s: ShopStatusFfi) {
        kind = Kind(rawValue: s.kind) ?? .idle
        text = s.text.toString()
        done = s.done
        total = s.total
        searchesOutstanding = s.searches_outstanding
        elapsedSecs = s.elapsed_secs
    }

    var busy: Bool { kind == .searching || searchesOutstanding > 0 }
}

struct FetchStatus: Equatable {
    enum Kind: UInt8 { case idle, running, done, failed }
    var kind = Kind.idle
    var text = ""
    var note = ""
    var queuedEntry: Int64 = -1
    var elapsedSecs: UInt64 = 0

    init() {}

    init(_ s: FetchStatusFfi) {
        kind = Kind(rawValue: s.kind) ?? .idle
        text = s.text.toString()
        note = s.note.toString()
        queuedEntry = s.queued_entry
        elapsedSecs = s.elapsed_secs
    }
}

struct Download: Identifiable, Equatable {
    enum Stage: UInt8 { case waiting, running, cancelling }

    var id: String { itemRef }
    let what: String
    let itemRef: String
    let stage: Stage
    let note: String

    init(_ v: DownloadViewRef) {
        what = v.what().toString()
        itemRef = v.item_ref().toString()
        stage = Stage(rawValue: v.stage()) ?? .waiting
        note = v.note().toString()
    }
}

struct Offer: Identifiable, Hashable {
    enum Fetch: UInt8 { case none, queued, running, done }

    /// Track and item together: one offer can answer two tracks' searches.
    var id: String { "\(srcId)|\(itemRef)" }
    let srcId: String
    let itemRef: String
    let backend: String
    let artist: String
    let title: String
    let album: String
    let formats: String
    let price: String
    let ownership: String
    let url: String
    let note: String
    /// nil when its formats have not been checked.
    let lossless: Bool?
    let requiresPurchase: Bool
    let fetchable: Bool
    let fetch: Fetch
    let matchScore: Int64

    init(_ v: OfferViewRef) {
        srcId = v.src_id().toString()
        itemRef = v.item_ref().toString()
        backend = v.backend().toString()
        artist = v.artist().toString()
        title = v.title().toString()
        album = v.album().toString()
        formats = v.formats().toString()
        price = v.price().toString()
        ownership = v.ownership().toString()
        url = v.url().toString()
        note = v.note().toString()
        lossless =
            switch v.lossless() {
            case 1: true
            case 0: false
            default: nil
            }
        requiresPurchase = v.requires_purchase()
        fetchable = v.fetchable()
        fetch = Fetch(rawValue: v.fetch()) ?? .none
        matchScore = v.match_score()
    }

    /// "FLAC · £1.00 · bandcamp"
    var summary: String {
        [formats, price, backend].filter { !$0.isEmpty }.joined(separator: " · ")
    }
}

/// One backend's part in a track's search.
struct BackendAnswer: Hashable {
    let backend: String
    let offers: Int
    /// Why it failed; empty when it answered.
    let error: String

    init(_ v: BackendAnswerViewRef) {
        backend = v.backend().toString()
        offers = Int(v.offers())
        error = v.error().toString()
    }
}

struct QueueEntry: Identifiable, Hashable {
    let id: Int64
    let srcId: String
    let title: String
    let artist: String
    let fileName: String
    let state: String
    let tone: Tone
    let step: Step
    let inFlight: Bool

    init(_ v: QueueEntryViewRef) {
        id = v.id()
        srcId = v.src_id().toString()
        title = v.title().toString()
        artist = v.artist().toString()
        fileName = v.file_name().toString()
        state = v.state().toString()
        tone = Tone(rawValue: v.tone()) ?? .plain
        step = Step(rawValue: v.action()) ?? .none
        inFlight = v.in_flight()
    }
}

/// One track's change under a transfer, as before and after.
struct PlanReview: Identifiable, Equatable {
    struct Change: Identifiable, Equatable {
        let label: String
        let before: String
        let after: String

        var id: String { label }
        var changed: Bool { before != after }
    }

    let srcId: String
    let srcTitle: String
    let srcArtist: String
    let dstId: String
    let dstTitle: String
    let dstArtist: String
    let changes: [Change]
    let warnings: [String]
    let lengthMs: Int64?
    let cuesBefore: [CueMark]
    let cuesAfter: [CueMark]

    var id: String { dstId }

    init(_ v: PlanReviewViewRef) {
        srcId = v.src_id().toString()
        srcTitle = v.src_title().toString()
        srcArtist = v.src_artist().toString()
        dstId = v.dst_id().toString()
        dstTitle = v.dst_title().toString()
        dstArtist = v.dst_artist().toString()
        changes = v.changes().map {
            Change(label: $0.label().toString(), before: $0.before().toString(), after: $0.after().toString())
        }
        warnings = v.warnings().map { $0.as_str().toString() }
        let len = v.length_ms()
        lengthMs = len > 0 ? len : nil
        cuesBefore = v.cues_before().map(CueMark.init)
        cuesAfter = v.cues_after().map(CueMark.init)
    }
}

struct Confirmation: Equatable, Identifiable {
    enum Kind: UInt8 { case transfer = 1, importRows, forceApply, clearQueue, analyze, relocate }
    struct Line: Equatable, Hashable {
        let tone: Tone
        let text: String
    }

    let kind: Kind
    let title: String
    let accept: String
    let lines: [Line]
    /// For a transfer or force-apply: what each track would become.
    var plans: [PlanReview] = []
    /// For a PhaseIt batch analysis: per-track before/after beat-grid summaries.
    var analyzeReviews: [AnalyzeReview] = []

    var id: Kind { kind }
    var isDestructive: Bool { kind == .forceApply || kind == .clearQueue }

    var waitingLabel: String {
        switch kind {
        case .transfer: "Review transfer"
        case .importRows: "Review import"
        case .forceApply: "Review unverified transfer"
        case .clearQueue: "Clear queue"
        case .analyze: "Review beat grids"
        case .relocate: "Review relocate"
        }
    }
}

enum PhaseItMode: UInt8, CaseIterable, Identifiable, Hashable {
    case auto = 0
    case constant = 1
    case elastic = 2

    var id: UInt8 { rawValue }

    var label: String {
        switch self {
        case .auto: "Auto"
        case .constant: "Constant"
        case .elastic: "Elastic"
        }
    }

    var description: String {
        switch self {
        case .auto: "Auto (Constant / Piecewise / Elastic)"
        case .constant: "Constant BPM"
        case .elastic: "Elastic (Dynamic PLL)"
        }
    }
}

enum GridEditScope: String, CaseIterable, Identifiable, Hashable {
    case wholeTrack = "whole_track"
    case fromPosition = "from_position"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .wholeTrack: "Whole Track"
        case .fromPosition: "From Here"
        }
    }
}

struct DecodedBeat: Codable, Equatable, Hashable, Sendable {
    let beatNumber: UInt16
    let tempoX100: UInt16
    let timeMs: UInt32
    let timeSec: Double

    enum CodingKeys: String, CodingKey {
        case beatNumber = "beat_number"
        case tempoX100 = "tempo_x100"
        case timeMs = "time_ms"
        case timeSec = "time_sec"
    }

    var bpm: Double { Double(tempoX100) / 100.0 }
}

struct DecodedGridPayload: Codable, Equatable, Sendable {
    let beats: [DecodedBeat]
    let regime: String
    let anchorsSec: [Double]
    let medianBpm: Double
    let dominantMeter: UInt16

    enum CodingKeys: String, CodingKey {
        case beats
        case regime
        case anchorsSec = "anchors_sec"
        case medianBpm = "median_bpm"
        case dominantMeter = "dominant_meter"
    }
}

struct AnalyzeStatus: Equatable {
    enum Kind: UInt8 { case idle, downloading, running, failed }
    var kind = Kind.idle
    var text = ""
    var done: UInt32 = 0
    var total: UInt32 = 0

    init() {}

    init(_ s: AnalyzeStatusFfi) {
        kind = Kind(rawValue: s.kind) ?? .idle
        text = s.text.toString()
        done = s.done
        total = s.total
    }

    var busy: Bool { kind == .downloading || kind == .running }
}

struct PhaseItModelStatus: Equatable {
    var cached = false
    var sizeBytes: UInt64 = 0
    var path = ""
    var version = "v1.0.0"
    var availableCores: UInt32 = 4
    var defaultCores: UInt32 = 2

    init() {}

    init(_ s: PhaseItModelStatusFfi) {
        cached = s.cached
        sizeBytes = s.size_bytes
        path = s.path.toString()
        version = s.version.toString()
        availableCores = s.available_cores
        defaultCores = s.default_cores
    }

    var sizeText: String {
        guard sizeBytes > 0 else { return "" }
        return String(format: "%.1f MB", Double(sizeBytes) / (1024.0 * 1024.0))
    }
}

struct AnalyzeReview: Identifiable, Equatable {
    let trackId: String
    let title: String
    let artist: String
    let oldBpm: Double?
    let newBpm: Double
    let regime: String
    let dominantMeter: UInt16
    let numBeats: UInt32
    let anchorCount: UInt32
    let anlzExists: Bool
    let willLock: Bool

    var id: String { trackId }

    init(_ v: AnalyzeReviewViewRef) {
        trackId = v.track_id().toString()
        title = v.title().toString()
        artist = v.artist().toString()
        let old = v.old_bpm()
        oldBpm = old > 0 ? old : nil
        newBpm = v.new_bpm()
        regime = v.regime().toString()
        dominantMeter = v.dominant_meter()
        numBeats = v.num_beats()
        anchorCount = v.anchor_count()
        anlzExists = v.anlz_exists()
        willLock = v.will_lock()
    }
}

struct EditableCue: Codable, Equatable, Identifiable, Sendable {
    /// Rekordbox `djmdCue.Kind`: `0` = Memory Cue, `1..=3` = A..C, `5..=9` = D..H (4 is skipped).
    var kind: Int64
    var inMsec: Int64
    var outMsec: Int64?
    var color: Int64?
    var comment: String?

    var id: String { "\(kind)-\(inMsec)-\(outMsec ?? -1)" }
    var isHot: Bool { CueMark.hotCueSlot(forKind: kind) != nil }
    var timeSec: Double { Double(inMsec) / 1000.0 }
    var isLoop: Bool { (outMsec ?? -1) > inMsec }

    var slotLetter: String? {
        guard let slot = CueMark.hotCueSlot(forKind: kind) else { return nil }
        return String(UnicodeScalar(UInt8(64 + slot)))
    }

    var asCueMark: CueMark {
        CueMark(ms: inMsec, endMs: outMsec, kind: kind)
    }

    var displayColor: Color {
        CueMark.rekordboxColor(kind: kind, isLoop: isLoop)
    }

    var badgeForeground: Color {
        CueMark.rekordboxForeground(kind: kind, isLoop: isLoop)
    }

    var formattedTime: String {
        let s = max(0, Double(inMsec) / 1000.0)
        let mins = Int(s) / 60
        let rem = s - Double(mins * 60)
        return String(format: "%d:%04.1f", mins, rem)
    }

    enum CodingKeys: String, CodingKey {
        case kind
        case inMsec = "in_msec"
        case outMsec = "out_msec"
        case color
        case comment
    }
}

struct DeckSnapshot: Equatable {
    var revision: UInt64 = 0
    var generation: UInt64 = 0
    var trackId: String = ""
    var audioPath: String = ""
    var durationSec: Double = 0
    var waveformFPS: Double = 150.0
    var detailRGB: [UInt8] = []
    var overviewRGB: [UInt8] = []
    var existingBeats: [DecodedBeat] = []
    var existingCues: [EditableCue] = []
    var stagedGrid: DecodedGridPayload?
    var loading = false
    var phaseItBusy = false
    var error = ""

    init() {}

    init(_ v: DeckSnapshotView) {
        revision = v.revision()
        generation = v.generation()
        trackId = v.track_id().toString()
        audioPath = v.audio_path().toString()
        durationSec = v.duration_sec()
        waveformFPS = Double(v.waveform_fps())
        detailRGB = Array(v.detail_rgb())
        overviewRGB = Array(v.overview_rgb())
        let existingStr = v.existing_beats_json().toString()
        if let data = existingStr.data(using: .utf8),
            let decoded = try? JSONDecoder().decode([DecodedBeat].self, from: data)
        {
            existingBeats = decoded
        }
        let cuesStr = v.existing_cues_json().toString()
        if let data = cuesStr.data(using: .utf8),
            let decoded = try? JSONDecoder().decode([EditableCue].self, from: data)
        {
            existingCues = decoded
        }
        let stagedStr = v.staged_grid_json().toString()
        if !stagedStr.isEmpty,
            let data = stagedStr.data(using: .utf8),
            let decoded = try? JSONDecoder().decode(DecodedGridPayload.self, from: data)
        {
            stagedGrid = decoded
        }
        loading = v.loading()
        phaseItBusy = v.phaseit_busy()
        error = v.error().toString()
    }
}

struct CoverCandidate: Codable, Equatable, Identifiable, Sendable {
    let url: String
    let offerTitle: String
    let offerArtist: String
    let backend: String
    let score: UInt8

    var id: String { url }

    enum CodingKeys: String, CodingKey {
        case url
        case offerTitle = "offer_title"
        case offerArtist = "offer_artist"
        case backend
        case score
    }
}

struct CoverProposalItem: Codable, Equatable, Identifiable, Sendable {
    let contentId: String
    let uuid: String
    let path: String
    let title: String
    let artist: String
    let localSource: String?
    let currentArtwork: String?
    let candidates: [CoverCandidate]
    let defaultSelection: Int?

    var id: String { contentId }

    enum CodingKeys: String, CodingKey {
        case contentId = "content_id"
        case uuid
        case path
        case title
        case artist
        case localSource = "local_source"
        case currentArtwork = "current_artwork"
        case candidates
        case defaultSelection = "default_selection"
    }
}

struct CoverReviewPayload: Codable, Equatable, Identifiable, Sendable {
    let tracks: [CoverProposalItem]
    let skippedAbsent: Int
    let skippedQueued: Int
    let skippedHasCover: Int
    let truncated: Int
    let singleTrack: Bool
    let revision: UInt64

    var id: UInt64 { revision }

    enum CodingKeys: String, CodingKey {
        case tracks
        case skippedAbsent = "skipped_absent"
        case skippedQueued = "skipped_queued"
        case skippedHasCover = "skipped_has_cover"
        case truncated
        case singleTrack = "single_track"
        case revision
    }
}

struct CoverStatus: Codable, Equatable, Sendable {
    var kind: String = "idle"
    var text: String = ""
    var done: Int = 0
    var total: Int = 0

    var busy: Bool { kind == "searching" || kind == "applying" }
}

struct CoverSelectionInput: Encodable, Sendable {
    let content_id: String
    let kind: String
    let value: String
}

/// Where a track has got to in finding and fitting a better copy.
enum Upgrade: Equatable {
    case searching
    case notFound
    case found(Offer, count: Int)
    case downloading
    case entry(QueueEntry)

    var text: String {
        switch self {
        case .searching: "Searching…"
        case .notFound: "None found"
        case let .found(offer, count): count > 1 ? "\(offer.summary) +\(count - 1)" : offer.summary
        case .downloading: "Downloading…"
        case let .entry(e): e.state
        }
    }

    var tone: Tone {
        switch self {
        case .searching, .downloading: .active
        case .notFound: .muted
        case let .found(offer, _): offer.requiresPurchase ? .plain : .good
        case let .entry(e): e.tone
        }
    }
}

/// What can be dropped on a track row or sidebar playlist.
enum TrackDrop: Transferable {
    case track(Track.ID)
    case file(URL)
    case playlist(String)

    /// Marks a dragged track id, so dropped text is not taken for one.
    static let prefix = "rekord-ripper-track:"
    /// Marks a dragged sidebar playlist/folder id.
    static let playlistPrefix = "rekord-ripper-playlist:"

    struct NotATrack: Error {}

    static var transferRepresentation: some TransferRepresentation {
        ProxyRepresentation(importing: { (url: URL) in TrackDrop.file(url) })
        ProxyRepresentation(
            exporting: { item in
                switch item {
                case let .track(id): Self.prefix + id
                case let .playlist(id): Self.playlistPrefix + id
                case let .file(url): url.path
                }
            },
            importing: { (text: String) in
                if text.hasPrefix(prefix) {
                    return TrackDrop.track(String(text.dropFirst(prefix.count)))
                }
                if text.hasPrefix(playlistPrefix) {
                    return TrackDrop.playlist(String(text.dropFirst(playlistPrefix.count)))
                }
                throw NotATrack()
            }
        )
    }
}
