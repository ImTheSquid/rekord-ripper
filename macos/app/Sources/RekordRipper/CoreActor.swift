import Foundation
import RekordRipperBridge

struct OpenError: Error {
    let message: String
}

/// What the window currently needs read, beyond what it always needs.
struct PollRequest: Equatable {
    var scope = Scope.library
    var query = ""
    var defaultFilters: [String: String] = [:]
    var inspected: String?
    /// Tracks whose search state is worth asking after.
    var searched: Set<String> = []
}

/// One pass over the session, taken off the main thread.
///
/// The large parts are sent only when they changed, so the main actor never
/// compares or copies the whole library on a tick.
struct Snapshot {
    /// Set when the rows were reloaded.
    var tracks: [Track]?
    var playlists: [PlaylistNode]?
    var collections: [CollectionCount]?
    /// Set when the settings changed.
    var settings: [Setting]?
    var credentials: [CredentialSetting]?
    /// Indices into the newest `tracks`; set when they changed.
    var visible: [Int]?
    /// Scope and query that `visible` was computed for.
    var visibleScope: Scope?
    var visibleQuery = ""
    var visibleFilter = ""
    /// Set when the inspected track or its data changed.
    var inspection: Inspection??
    var notices: [Notice] = []
    var status = StatusMessage()
    var rekordboxRunning = false
    var bypassRekordboxCheck = false
    var copyReplace = false
    var copyLock = false
    var confirmations: [Confirmation] = []
    var shop = ShopStatus()
    var offers: [Offer] = []
    /// The inspected track and what each backend answered for it.
    var answers: (trackId: String, list: [BackendAnswer])?
    var shopStates: [String: Int64] = [:]
    var fetch = FetchStatus()
    var downloads: [Download] = []
    var entries: [QueueEntry] = []
    var analyze = AnalyzeStatus()
    var phaseItModel: PhaseItModelStatus?
    /// Set only when `deck_revision` bumped.
    var deck: DeckSnapshot?
    var coverStatus = CoverStatus()
    /// Set only when `cover_review_revision` bumped (`.some(nil)` clears it).
    var coverReview: CoverReviewPayload??
    var unresolvedErrors = false
    var workInFlight = ""
}

/// The one owner of the Rust session.
///
/// Its own serial queue rather than the shared pool: an apply backs up
/// master.db first, and that must not hold a cooperative thread while it runs.
actor CoreActor {
    private let queue = DispatchSerialQueue(label: "rekord-ripper.core", qos: .userInitiated)
    nonisolated var unownedExecutor: UnownedSerialExecutor { queue.asUnownedSerialExecutor() }

    private let core: CoreSession
    private var revision: UInt64 = .max
    private var playlistsRevision: UInt64 = .max
    private var configRevision: UInt64 = .max
    private var deckRevision: UInt64 = .max
    private var coverReviewRevision: UInt64 = .max
    private var lastAnalyzeBusy = false
    private var lastNotice: UInt64 = 0
    private var latestNotice: Notice?
    private var visibleKey: VisibleKey?
    private var visibleCache: [VisibleKey: [Int]] = [:]
    private var countKey: CountKey?
    private var visible: [Int]?
    private var inspectionKey: InspectionKey?
    private var reviews: [UInt8: (lines: [Confirmation.Line], plans: [PlanReview])] = [:]

    private struct VisibleKey: Hashable {
        let revision: UInt64
        let playlists: UInt64
        let scope: Scope
        let query: String
        let defaultFilter: String
    }

    private struct InspectionKey: Equatable {
        let revision: UInt64
        let id: String?
    }

    private struct CountKey: Equatable {
        let revision: UInt64
        let playlists: UInt64
        let query: String
        let defaultFilters: [String: String]
    }

    init() throws {
        do {
            core = try CoreSession.open()
        } catch let e as RustString {
            throw OpenError(message: e.toString())
        }
    }

    /// Runs `body` against the session, between polls.
    func run<T: Sendable>(_ body: @Sendable (CoreSession) -> T) -> T {
        withExtendedLifetime(core.take_library_gate()) { body(core) }
    }

    /// Fast-path visibility filter for typing in the search box or switching
    /// scopes without triggering a full `poll()` (collection counts, offers,
    /// downloads, cover JSON, or `rekordbox_running()` checks).
    func filterVisible(scope: Scope, query: String, defaultFilter: String) -> [Int] {
        let rev = core.rows_revision()
        let prev = core.playlists_revision()
        if rev != revision || prev != playlistsRevision {
            visibleCache.removeAll()
        }
        let vkey = VisibleKey(
            revision: rev,
            playlists: prev,
            scope: scope,
            query: query,
            defaultFilter: defaultFilter
        )
        if let hit = visibleCache[vkey] {
            visibleKey = vkey
            visible = hit
            return hit
        }
        let v: [Int] =
            switch scope {
            case .discovery: []
            case let .collection(code): core.collection_visible(code, query, defaultFilter).map(Int.init)
            case let .playlist(id): core.playlist_visible(id, query).map(Int.init)
            }
        visibleCache[vkey] = v
        visibleKey = vkey
        visible = v
        return v
    }

    func poll(_ req: PollRequest) -> Snapshot {
        let gate = core.take_library_gate()
        defer { withExtendedLifetime(gate) {} }
        core.poll()
        var s = Snapshot()

        let rev = core.rows_revision()
        let prev = core.playlists_revision()
        if rev != revision {
            s.tracks = core.rows().map(Track.init)
        }
        if rev != revision || prev != playlistsRevision {
            s.playlists = PlaylistNode.tree(core.playlists())
            visibleCache.removeAll()
        }
        revision = rev
        playlistsRevision = prev
        let counts = CountKey(revision: rev, playlists: prev, query: req.query, defaultFilters: req.defaultFilters)
        if counts != countKey {
            countKey = counts
            s.collections = core.collections().map { collection in
                let code = collection.code()
                let filter = req.defaultFilters[String(code)] ?? ""
                let count =
                    req.query.isEmpty && filter.isEmpty
                    ? collection.count() : core.collection_visible_count(code, req.query, filter)
                return CollectionCount(collection, count: count)
            }
        }

        let crev = core.config_revision()
        let analyzeStatus = AnalyzeStatus(core.analyze_status())
        if crev != configRevision || (lastAnalyzeBusy && !analyzeStatus.busy) {
            configRevision = crev
            s.settings = core.settings().map(Setting.init)
            s.credentials = core.credentials().map(CredentialSetting.init)
            s.phaseItModel = PhaseItModelStatus(core.phaseit_model_status())
        }
        lastAnalyzeBusy = analyzeStatus.busy
        s.analyze = analyzeStatus

        let drev = core.deck_revision()
        if drev != deckRevision {
            deckRevision = drev
            s.deck = DeckSnapshot(core.deck_snapshot())
        }

        let coverStatusStr = core.cover_status_json().toString()
        if let data = coverStatusStr.data(using: .utf8),
            let decoded = try? JSONDecoder().decode(CoverStatus.self, from: data)
        {
            s.coverStatus = decoded
        }
        let crevCovers = core.cover_review_revision()
        if crevCovers != coverReviewRevision {
            coverReviewRevision = crevCovers
            let reviewStr = core.cover_review_json().toString()
            if reviewStr.isEmpty {
                s.coverReview = .some(nil)
            } else if let data = reviewStr.data(using: .utf8),
                let decoded = try? JSONDecoder().decode(CoverReviewPayload.self, from: data)
            {
                s.coverReview = .some(decoded)
            } else {
                s.coverReview = .some(nil)
            }
        }

        let filter: String
        if case let .collection(code) = req.scope {
            filter = req.defaultFilters[String(code)] ?? ""
        } else {
            filter = ""
        }
        let vkey = VisibleKey(
            revision: rev, playlists: prev, scope: req.scope,
            query: req.query, defaultFilter: filter)
        if vkey != visibleKey {
            visibleKey = vkey
            let v: [Int]
            if let hit = visibleCache[vkey] {
                v = hit
            } else {
                v =
                    switch req.scope {
                    case .discovery: []
                    case let .collection(code): core.collection_visible(code, req.query, filter).map(Int.init)
                    case let .playlist(id): core.playlist_visible(id, req.query).map(Int.init)
                    }
                visibleCache[vkey] = v
            }
            if v != visible || s.tracks != nil {
                visible = v
                s.visible = v
                s.visibleScope = req.scope
                s.visibleQuery = req.query
                s.visibleFilter = filter
            }
        }

        let ikey = InspectionKey(revision: rev, id: req.inspected)
        if ikey != inspectionKey {
            inspectionKey = ikey
            s.inspection = .some(req.inspected.map(inspect))
        }

        s.notices = core.notices(lastNotice).map(Notice.init)
        lastNotice = s.notices.last?.id ?? lastNotice
        // A notice can be reworded in place, which keeps its id.
        if let latest = core.latest_notice().map(Notice.init).first, latest != latestNotice {
            latestNotice = latest
            if s.notices.last?.id != latest.id { s.notices.append(latest) }
        }
        s.status = StatusMessage(core.status())
        s.rekordboxRunning = core.rekordbox_running()
        s.bypassRekordboxCheck = core.bypass_rekordbox_check()
        s.copyReplace = core.copy_replace()
        s.copyLock = core.copy_lock()
        s.confirmations = core.open_confirms().compactMap(confirmation)
        s.shop = ShopStatus(core.shop_status())
        s.offers = core.offers().map(Offer.init)
        if let id = req.inspected {
            s.answers = (id, core.shop_answers(id).map(BackendAnswer.init))
        }
        for id in req.searched {
            s.shopStates[id] = core.shop_track_state(id)
        }
        s.fetch = FetchStatus(core.fetch_status())
        s.downloads = core.downloads().map(Download.init)
        s.entries = core.queue_entries().map(QueueEntry.init)
        s.unresolvedErrors = core.unresolved_errors()
        s.workInFlight = core.work_in_flight().toString()
        return s
    }

    private func inspect(_ id: String) -> Inspection {
        Inspection(
            trackId: id,
            suggestions: core.suggestions(id).map { Suggestion(id: $0.id().toString(), outgoing: $0.outgoing()) },
            cueMarks: core.cue_marks(id).map(CueMark.init)
        )
    }

    private func confirmation(_ code: UInt8) -> Confirmation? {
        let c = core.confirm_for(code)
        guard let kind = Confirmation.Kind(rawValue: c.kind) else { return nil }
        let lines = core.confirm_lines_for(code).map {
            Confirmation.Line(tone: Tone(rawValue: $0.tone()) ?? .plain, text: $0.text().toString())
        }
        // The lines name every track and warning, so equal lines mean the same
        // batch, and its cues need not be read again.
        let plans: [PlanReview]
        let analyzeReviews: [AnalyzeReview]
        if kind == .analyze {
            plans = []
            analyzeReviews = core.analyze_reviews().map(AnalyzeReview.init)
        } else if let cached = reviews[code], cached.lines == lines {
            plans = cached.plans
            analyzeReviews = []
        } else {
            plans = core.plan_reviews(code).map(PlanReview.init)
            reviews[code] = (lines, plans)
            analyzeReviews = []
        }
        return Confirmation(
            kind: kind, title: c.title.toString(), accept: c.accept.toString(), lines: lines,
            plans: plans, analyzeReviews: analyzeReviews)
    }
}
