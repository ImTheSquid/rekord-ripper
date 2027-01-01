import AVFAudio
import AudioToolbox
import Foundation
import Observation
import QuartzCore
import os

/// Transparent soft-knee bus limiter: bit-exact linear up to `0.90`, then a
/// C¹-continuous `tanh` knee approaching `0.995` so track + click sums never
/// hard-clip.
@inline(__always)
private func softLimit(_ x: Float) -> Float {
    let knee: Float = 0.90
    let headroom: Float = 0.095
    let ax = abs(x)
    if ax <= knee {
        return x
    }
    let over = (ax - knee) / headroom
    let limited = knee + headroom * tanh(over)
    return x < 0 ? -limited : limited
}

/// Audio-thread-safe state for sample-accurate metronome synthesis and
/// sidechain ducking compression.
private struct MetronomeState: Sendable {
    static let duckAttackSec: Double = 0.0008
    static let duckReleaseSec: Double = 0.055
    static let duckHoldDownbeatSec: Double = 0.026
    static let duckHoldBeatSec: Double = 0.020

    var enabled = false
    var isPlaying = false
    var volume: Float = 0.85
    var sampleRate: Double = 48000
    /// Anchored hardware host-time <-> track-time mapping synced to `AVAudioPlayerNode`.
    var anchorHostSec: Double = 0
    var anchorTrackSec: Double = 0
    var hasHostAnchor: Bool = false
    var lastTriggeredIndex: Int = -1
    /// Sorted beat timestamps + downbeat flag.
    var beats: [(timeSec: Double, isDownbeat: Bool)] = []
    /// Active synthesized click envelope state.
    var clickPhase: Double = 0
    var clickFreq: Double = 1100
    var clickSamplesRemaining: Int = 0
    var clickTotalSamples: Int = 1
    var clickGain: Float = 0
    /// Sidechain ducker gain multiplier applied to the track audio `(0.0, 1.0]`.
    var duckGain: Float = 1.0
    var duckTarget: Float = 1.0
    var duckHoldSamples: Int = 0

    mutating func resetClickAndDucker() {
        clickSamplesRemaining = 0
        duckHoldSamples = 0
        duckGain = 1.0
        duckTarget = 1.0
    }
}

/// In-process CoreAudio `AUAudioUnit` inserted inline after `playerMixerNode`
/// (`playerNode -> playerMixerNode -> duckerNode -> mainMixerNode`).
/// Synthesizes the phase-locked woodblock click, sidechain-ducks the track
/// audio on each tick so it cuts cleanly through loud masters, and soft-limits
/// the summed mix.
private final class MetronomeDuckerAudioUnit: AUAudioUnit, @unchecked Sendable {
    static let componentDescription = AudioComponentDescription(
        componentType: kAudioUnitType_Effect,
        componentSubType: 0x6D64_756B, // 'mduk'
        componentManufacturer: 0x726B_6472, // 'rkdr'
        componentFlags: 0,
        componentFlagsMask: 0
    )

    static let registerOnce: Void = {
        AUAudioUnit.registerSubclass(
            MetronomeDuckerAudioUnit.self,
            as: componentDescription,
            name: "RekordRipper Metronome Ducker",
            version: 1
        )
    }()

    private var _inputBus: AUAudioUnitBus!
    private var _outputBus: AUAudioUnitBus!
    private var _inputBusses: AUAudioUnitBusArray!
    private var _outputBusses: AUAudioUnitBusArray!
    private var inputBuffer: AVAudioPCMBuffer?

    var metronomeLock: OSAllocatedUnfairLock<MetronomeState>?

    override init(
        componentDescription: AudioComponentDescription,
        options: AudioComponentInstantiationOptions = []
    ) throws {
        try super.init(componentDescription: componentDescription, options: options)
        guard let defaultFormat = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2) else {
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(kAudioUnitErr_FormatNotSupported))
        }
        _inputBus = try AUAudioUnitBus(format: defaultFormat)
        _outputBus = try AUAudioUnitBus(format: defaultFormat)
        _inputBusses = AUAudioUnitBusArray(audioUnit: self, busType: .input, busses: [_inputBus])
        _outputBusses = AUAudioUnitBusArray(audioUnit: self, busType: .output, busses: [_outputBus])
        maximumFramesToRender = 4096
        inputBuffer = AVAudioPCMBuffer(
            pcmFormat: defaultFormat,
            frameCapacity: maximumFramesToRender
        )
    }

    override var inputBusses: AUAudioUnitBusArray { _inputBusses }
    override var outputBusses: AUAudioUnitBusArray { _outputBusses }

    override func allocateRenderResources() throws {
        if _inputBus.format.channelCount != _outputBus.format.channelCount {
            throw NSError(domain: NSOSStatusErrorDomain, code: Int(kAudioUnitErr_FormatNotSupported))
        }
        // Allocate scratch buffer BEFORE `super.allocateRenderResources()` because
        // `AUAudioUnit` caches `internalRenderBlock` inside `super.allocateRenderResources()`.
        inputBuffer = AVAudioPCMBuffer(
            pcmFormat: _inputBus.format,
            frameCapacity: maximumFramesToRender
        )
        try super.allocateRenderResources()
    }

    override func deallocateRenderResources() {
        inputBuffer = nil
        super.deallocateRenderResources()
    }

    override var internalRenderBlock: AUInternalRenderBlock {
        let lock = self.metronomeLock
        let scratchBuf = self.inputBuffer
        let maxFrames = Int(self.maximumFramesToRender)

        return { actionFlags, timestamp, frameCount, _, outputData, _, pullInputBlock in
            let count = Int(frameCount)
            guard count > 0, let pullInputBlock, let scratchBuf, count <= maxFrames else {
                return kAudioUnitErr_NoConnection
            }

            let inABL = scratchBuf.mutableAudioBufferList
            let inList = UnsafeMutableAudioBufferListPointer(inABL)
            let byteSize = UInt32(count * MemoryLayout<Float>.size)
            for idx in 0..<inList.count {
                inList[idx].mDataByteSize = byteSize
            }

            var pullFlags = AudioUnitRenderActionFlags()
            let err = pullInputBlock(&pullFlags, timestamp, frameCount, 0, inABL)
            guard err == noErr else { return err }

            let inputIsSilent = pullFlags.contains(.unitRenderAction_OutputIsSilence)
            let outList = UnsafeMutableAudioBufferListPointer(outputData)
            let channels = min(inList.count, outList.count)
            guard channels > 0 else { return noErr }

            for ch in 0..<channels {
                if outList[ch].mData == nil {
                    outList[ch].mData = inList[ch].mData
                }
                outList[ch].mDataByteSize = byteSize
            }

            guard let lock else {
                for ch in 0..<channels {
                    guard let dst = outList[ch].mData?.assumingMemoryBound(to: Float.self) else { continue }
                    if inputIsSilent {
                        for i in 0..<count { dst[i] = 0 }
                    } else if let src = inList[ch].mData?.assumingMemoryBound(to: Float.self), src != dst {
                        dst.update(from: src, count: count)
                    }
                }
                return noErr
            }

            let ts = timestamp.pointee
            let hostValid = (ts.mFlags.rawValue & AudioTimeStampFlags.hostTimeValid.rawValue) != 0
            let bufHostSec = hostValid ? AVAudioTime.seconds(forHostTime: ts.mHostTime) : CACurrentMediaTime()

            var emittedClick = false
            lock.withLockUnchecked { st in
                let sr = max(st.sampleRate, 1.0)
                let dt = 1.0 / sr
                guard st.isPlaying else {
                    st.resetClickAndDucker()
                    for ch in 0..<channels {
                        guard let dst = outList[ch].mData?.assumingMemoryBound(to: Float.self) else { continue }
                        if inputIsSilent {
                            for i in 0..<count { dst[i] = 0 }
                        } else if let src = inList[ch].mData?.assumingMemoryBound(to: Float.self), src != dst {
                            dst.update(from: src, count: count)
                        }
                    }
                    return
                }

                let startSec: Double
                if st.hasHostAnchor {
                    startSec = st.anchorTrackSec + (bufHostSec - st.anchorHostSec)
                } else {
                    startSec = st.anchorTrackSec
                    st.anchorTrackSec += Double(count) * dt
                }
                let endSec = startSec + Double(count) * dt

                var triggerIdx = -1
                var triggerDownbeat = false
                if st.enabled, !st.beats.isEmpty, endSec >= 0 {
                    var lo = 0
                    var hi = st.beats.count
                    while lo < hi {
                        let mid = (lo + hi) / 2
                        if st.beats[mid].timeSec < startSec {
                            lo = mid + 1
                        } else {
                            hi = mid
                        }
                    }
                    if lo < st.beats.count, lo != st.lastTriggeredIndex {
                        let b = st.beats[lo]
                        if b.timeSec < endSec {
                            let sampleOff = Int(((b.timeSec - startSec) * sr).rounded())
                            triggerIdx = max(0, min(count - 1, sampleOff))
                            triggerDownbeat = b.isDownbeat
                            st.lastTriggeredIndex = lo
                        }
                    }
                }

                let attackCoeff = Float(1.0 - exp(-1.0 / max(1.0, MetronomeState.duckAttackSec * sr)))
                let releaseCoeff = Float(1.0 - exp(-1.0 / max(1.0, MetronomeState.duckReleaseSec * sr)))

                let in0 = inList[0].mData?.assumingMemoryBound(to: Float.self)
                let out0 = outList[0].mData?.assumingMemoryBound(to: Float.self)
                let in1 = channels >= 2 ? inList[1].mData?.assumingMemoryBound(to: Float.self) : nil
                let out1 = channels >= 2 ? outList[1].mData?.assumingMemoryBound(to: Float.self) : nil

                for i in 0..<count {
                    if i == triggerIdx {
                        st.clickFreq = triggerDownbeat ? 1950.0 : 1180.0
                        let durSec = triggerDownbeat ? 0.032 : 0.024
                        st.clickTotalSamples = max(1, Int(durSec * sr))
                        st.clickSamplesRemaining = st.clickTotalSamples
                        st.clickPhase = 0
                        st.clickGain = st.volume * (triggerDownbeat ? 1.55 : 1.05)

                        let depth = min(0.80, max(0.0, st.volume * (triggerDownbeat ? 0.72 : 0.62)))
                        if depth > 0.001 {
                            let holdSec =
                                triggerDownbeat
                                ? MetronomeState.duckHoldDownbeatSec
                                : MetronomeState.duckHoldBeatSec
                            st.duckTarget = 1.0 - depth
                            st.duckHoldSamples = max(1, Int(holdSec * sr))
                        }
                    }

                    let clickSample: Float
                    if st.clickSamplesRemaining > 0 {
                        let elapsed = Double(st.clickTotalSamples - st.clickSamplesRemaining)
                        let progress = elapsed / Double(st.clickTotalSamples)
                        let attack = min(1.0, elapsed / max(1.0, 0.0008 * sr))
                        let decay = exp(-6.2 * progress)
                        let transient = elapsed < (0.0018 * sr) ? 0.45 * sin(3.5 * st.clickPhase) : 0.0
                        let tone =
                            0.62 * sin(st.clickPhase) + 0.28 * sin(2.0 * st.clickPhase) + 0.14
                            * sin(3.0 * st.clickPhase) + transient
                        let raw = Float(tone * attack * decay) * st.clickGain
                        clickSample = tanh(raw) * 0.96
                        st.clickPhase += 2.0 * Double.pi * st.clickFreq * dt
                        st.clickSamplesRemaining -= 1
                        emittedClick = true
                    } else {
                        clickSample = 0
                    }

                    if st.enabled, st.duckHoldSamples > 0 {
                        st.duckGain += (st.duckTarget - st.duckGain) * attackCoeff
                        st.duckHoldSamples -= 1
                    } else {
                        st.duckHoldSamples = 0
                        if abs(1.0 - st.duckGain) > 1e-5 {
                            st.duckGain += (1.0 - st.duckGain) * releaseCoeff
                        } else {
                            st.duckGain = 1.0
                        }
                    }

                    let duck = st.duckGain
                    if let out0 {
                        let dry0: Float = if !inputIsSilent, let in0 { in0[i] } else { 0 }
                        out0[i] = softLimit(dry0 * duck + clickSample)
                    }
                    if let out1 {
                        let dry1: Float = if !inputIsSilent, let in1 { in1[i] } else { 0 }
                        out1[i] = softLimit(dry1 * duck + clickSample)
                    }
                }

                // Handle >2 channels if ever negotiated.
                if channels > 2 {
                    for ch in 2..<channels {
                        guard let dst = outList[ch].mData?.assumingMemoryBound(to: Float.self) else { continue }
                        if inputIsSilent {
                            for i in 0..<count { dst[i] = 0 }
                        } else if let src = inList[ch].mData?.assumingMemoryBound(to: Float.self), src != dst {
                            dst.update(from: src, count: count)
                        }
                    }
                }
            }

            if emittedClick {
                actionFlags.pointee.remove(.unitRenderAction_OutputIsSilence)
            } else if inputIsSilent {
                actionFlags.pointee.insert(.unitRenderAction_OutputIsSilence)
            }
            return noErr
        }
    }
}

/// Sample-accurate `AVAudioEngine` deck player with a phase-locked synthesized
/// metronome (accented high click on Bar 1, softer click on beats 2..M) and a
/// host-time interpolated clock for butter-smooth 120Hz Metal waveform scrolling.
@MainActor
@Observable
final class AudioDeckController {
    private(set) var isPlaying = false
    /// True while holding CUE for temporary CDJ-style elastic playback.
    private(set) var isCuePreviewing = false
    /// Coarsely updated (~15 Hz) for SwiftUI text readouts; Metal views sample
    /// `interpolatedPlayheadSec(at:)` directly on every `CADisplayLink` VSync.
    private(set) var playheadSec: Double = 0
    private(set) var durationSec: Double = 0
    private(set) var cueSec: Double = 0
    private(set) var loadedPath: String?
    private(set) var audioError: String?

    var metronomeEnabled = false {
        didSet {
            let enabled = metronomeEnabled
            metronome.withLock {
                $0.enabled = enabled
                $0.lastTriggeredIndex = -1
            }
            applyPlayerVolume()
        }
    }

    var metronomeVolume: Float = 0.85 {
        didSet {
            let vol = metronomeVolume
            metronome.withLock { $0.volume = vol }
            applyPlayerVolume()
        }
    }

    var volume: Float = 0.9 {
        didSet { applyPlayerVolume() }
    }

    private func applyPlayerVolume() {
        // Sidechain ducker compresses the track right on each beat tick when
        // using the inline ducker AU; fall back to gentle static headroom only
        // if the fallback standalone source node is active.
        let duck: Float = (!usesInlineDucker && metronomeEnabled) ? (1.0 - 0.28 * metronomeVolume) : 1.0
        playerNode.volume = volume * duck
    }

    @ObservationIgnored private let engine = AVAudioEngine()
    @ObservationIgnored private let playerNode = AVAudioPlayerNode()
    @ObservationIgnored private let playerMixerNode = AVAudioMixerNode()
    @ObservationIgnored private var duckerNode: AVAudioUnitEffect?
    @ObservationIgnored private var usesInlineDucker = false
    @ObservationIgnored private var metronomeNode: AVAudioSourceNode?
    @ObservationIgnored private var scrubNode: AVAudioSourceNode?
    @ObservationIgnored private var scrubDecodeTask: Task<Void, Never>?
    @ObservationIgnored private var loadGeneration: UInt64 = 0
    @ObservationIgnored private var isScrubbingActive = false
    @ObservationIgnored private var wasPlayingBeforeScrub = false
    @ObservationIgnored private var audioFile: AVAudioFile?
    @ObservationIgnored private var fileSampleRate: Double = 44100
    @ObservationIgnored private var fileLengthFrames: AVAudioFramePosition = 0
    @ObservationIgnored private var scheduleStartFrame: AVAudioFramePosition = 0
    @ObservationIgnored private var scheduleStartSec: Double = 0
    @ObservationIgnored private var playStartHostSec: CFTimeInterval = 0
    /// PLL-smoothed monotonic display clock origin (eliminates CoreAudio IO jitter).
    @ObservationIgnored private var smoothOriginHostSec: CFTimeInterval = 0
    @ObservationIgnored private var smoothOriginTrackSec: Double = 0
    @ObservationIgnored private var hasSmoothOrigin = false
    @ObservationIgnored private var hasAudioAnchor = false
    @ObservationIgnored private var lastSeenRenderHostTime: UInt64 = 0
    @ObservationIgnored private var playbackToken: UInt64 = 0
    @ObservationIgnored private var ticker: Task<Void, Never>?
    /// Lightweight synchronous listeners notified on seek/scrub so both Metal
    /// views (detail + overview) repaint on the exact same frame when paused.
    @ObservationIgnored private var scrubListeners: [ObjectIdentifier: () -> Void] = [:]

    /// Lock-protected snapshot of the playback clock so off-main-thread Metal
    /// render threads can sample sub-millisecond playhead time at 120Hz with
    /// zero `@MainActor` or AppKit main-runloop contention.
    struct DisplayClockState: Sendable {
        var isPlaying = false
        var durationSec: Double = 0
        var playheadSec: Double = 0
        var cueSec: Double = 0
        var smoothOriginHostSec: CFTimeInterval = 0
        var smoothOriginTrackSec: Double = 0
        var hasSmoothOrigin = false
    }

    @ObservationIgnored nonisolated let displayClock = OSAllocatedUnfairLock(initialState: DisplayClockState())

    /// Thread-safe, non-blocking playhead sample for dedicated Metal render threads.
    nonisolated func threadSafePlayheadSec(at targetTimestamp: CFTimeInterval? = nil) -> Double {
        let nowSec = targetTimestamp ?? CACurrentMediaTime()
        return displayClock.withLock { st in
            guard st.isPlaying, st.hasSmoothOrigin else { return st.playheadSec }
            let pos = st.smoothOriginTrackSec + (nowSec - st.smoothOriginHostSec)
            return max(0, min(pos, st.durationSec))
        }
    }

    /// Thread-safe current CDJ temporary cue point for Metal waveform rendering.
    nonisolated func threadSafeCueSec() -> Double {
        displayClock.withLock { $0.cueSec }
    }

    private func publishDisplayClock() {
        let playing = isPlaying
        let dur = durationSec
        let ph = playheadSec
        let cue = cueSec
        let origHost = smoothOriginHostSec
        let origTrack = smoothOriginTrackSec
        let hasOrig = hasSmoothOrigin
        displayClock.withLock { st in
            st.isPlaying = playing
            st.durationSec = dur
            st.playheadSec = ph
            st.cueSec = cue
            st.smoothOriginHostSec = origHost
            st.smoothOriginTrackSec = origTrack
            st.hasSmoothOrigin = hasOrig
        }
    }

    func addScrubListener(_ owner: AnyObject, _ block: @escaping () -> Void) {
        scrubListeners[ObjectIdentifier(owner)] = block
    }

    func removeScrubListener(_ owner: AnyObject) {
        scrubListeners.removeValue(forKey: ObjectIdentifier(owner))
    }

    private func notifyScrubListeners() {
        for fn in scrubListeners.values { fn() }
    }

    /// Returns a PLL-smoothed, hardware-clocked track time (seconds) for the
    /// display VSync `targetTimestamp`. Advances strictly linearly at 1.0x speed
    /// between CoreAudio render ticks, gently correcting sub-millisecond clock
    /// drift ONLY when CoreAudio publishes a fresh `lastRenderTime`.
    func interpolatedPlayheadSec(at targetTimestamp: CFTimeInterval? = nil) -> Double {
        guard isPlaying, fileSampleRate > 0 else { return playheadSec }
        let nowSec = targetTimestamp ?? CACurrentMediaTime()

        if !hasSmoothOrigin {
            smoothOriginHostSec = playStartHostSec
            smoothOriginTrackSec = scheduleStartSec
            hasSmoothOrigin = true
        }

        if let nodeTime = playerNode.lastRenderTime,
            nodeTime.isHostTimeValid,
            nodeTime.hostTime != lastSeenRenderHostTime,
            let playerTime = playerNode.playerTime(forNodeTime: nodeTime),
            playerTime.sampleTime >= 0
        {
            lastSeenRenderHostTime = nodeTime.hostTime
            let sampleSec = Double(scheduleStartFrame + playerTime.sampleTime) / fileSampleRate
            let renderHostSec = AVAudioTime.seconds(forHostTime: nodeTime.hostTime)

            if !hasAudioAnchor {
                // First CoreAudio IO tick after play(): lock directly onto the true
                // hardware audio clock (removes `awaitIOCycle` startup offset in 1 step).
                smoothOriginHostSec = renderHostSec
                smoothOriginTrackSec = sampleSec
                hasAudioAnchor = true
            } else {
                let predictedAtRender = smoothOriginTrackSec + (renderHostSec - smoothOriginHostSec)
                let err = sampleSec - predictedAtRender
                if abs(err) > 0.08 {
                    smoothOriginHostSec = renderHostSec
                    smoothOriginTrackSec = sampleSec
                } else {
                    // Ultra-gentle 0.8% phase-lock once per audio buffer: rock-solid velocity, < 1 ms drift.
                    smoothOriginTrackSec += err * 0.008
                }
            }
            publishDisplayClock()
        }

        let pos = smoothOriginTrackSec + (nowSec - smoothOriginHostSec)
        return max(0, min(pos, durationSec))
    }

    @ObservationIgnored private let metronome = OSAllocatedUnfairLock(initialState: MetronomeState())

    /// Audio-thread-safe state for real-time forward/reverse CDJ/vinyl waveform scrubbing.
    /// Models a critically-damped physical stylus servo (f_n = 45 Hz, zeta = 1.0)
    /// coupled to the pointer position, with a 1-pole DC blocker so a stationary
    /// stylus outputs true 0.0 without any mouse-release fade hack.
    private struct ScrubState: Sendable {
        var samples: ContiguousArray<Float> = []
        var pcmSampleRate: Double = 22050
        var outputSampleRate: Double = 48000
        var isScrubbing = false
        var targetSec: Double = 0
        var pos: Double = 0
        /// Stylus velocity in PCM samples per second.
        var vel: Double = 0
        /// 1-pole DC blocker state (`y[n] = x[n] - x[n-1] + R * y[n-1]`).
        var dcPrevIn: Float = 0
        var dcPrevOut: Float = 0
        var volume: Float = 0.9
    }

    @ObservationIgnored private let scrub = OSAllocatedUnfairLock(initialState: ScrubState())

    init() {
        setupEngine()
    }

    private func setupEngine() {
        engine.attach(playerNode)
        playerNode.volume = volume

        let mixer = engine.mainMixerNode
        let hwFormat = engine.outputNode.outputFormat(forBus: 0)
        let sr = hwFormat.sampleRate > 0 ? hwFormat.sampleRate : 48000
        let ch = max(AVAudioChannelCount(2), min(hwFormat.channelCount, 2))
        let vol = volume
        metronome.withLock { $0.sampleRate = sr }
        scrub.withLock {
            $0.outputSampleRate = sr
            $0.volume = vol
        }

        guard let stereoFormat = AVAudioFormat(standardFormatWithSampleRate: sr, channels: ch) else {
            return
        }
        _ = MetronomeDuckerAudioUnit.registerOnce
        let ducker = AVAudioUnitEffect(audioComponentDescription: MetronomeDuckerAudioUnit.componentDescription)
        if let duckerAU = ducker.auAudioUnit as? MetronomeDuckerAudioUnit {
            duckerAU.metronomeLock = metronome
            duckerNode = ducker
            usesInlineDucker = true
            engine.attach(playerMixerNode)
            engine.attach(ducker)
            engine.connect(playerMixerNode, to: ducker, format: stereoFormat)
            engine.connect(ducker, to: mixer, format: stereoFormat)
        } else {
            let src = Self.makeMetronomeNode(format: stereoFormat, lock: metronome)
            metronomeNode = src
            engine.attach(src)
            engine.connect(src, to: mixer, format: stereoFormat)
        }

        let scrubSrc = Self.makeScrubNode(format: stereoFormat, lock: scrub)
        scrubNode = scrubSrc
        engine.attach(scrubSrc)
        engine.connect(scrubSrc, to: mixer, format: stereoFormat)
    }

    /// Real-time CDJ/vinyl scrub synthesizer created in a `nonisolated` context
    /// (zero `@MainActor` assertions on CoreAudio's IO thread).
    nonisolated private static func makeScrubNode(
        format: AVAudioFormat,
        lock: OSAllocatedUnfairLock<ScrubState>
    ) -> AVAudioSourceNode {
        AVAudioSourceNode(format: format) { _, _, frameCount, audioBufferList -> OSStatus in
            let abl = UnsafeMutableAudioBufferListPointer(audioBufferList)
            let count = Int(frameCount)
            guard count > 0, !abl.isEmpty,
                let firstPtr = abl[0].mData?.assumingMemoryBound(to: Float.self)
            else { return noErr }

            lock.withLockUnchecked { st in
                let n = st.samples.count
                let outSR = max(st.outputSampleRate, 1.0)
                let maxPos = Double(max(0, n - 2))
                let targetPos = max(0.0, min(st.targetSec * st.pcmSampleRate, maxPos))

                guard n >= 2, st.isScrubbing || abs(st.vel) > 1.0 || abs(st.dcPrevOut) > 1e-4 else {
                    for buf in abl {
                        if let ptr = buf.mData?.assumingMemoryBound(to: Float.self) {
                            for i in 0..<count { ptr[i] = 0 }
                        }
                    }
                    st.vel = 0
                    st.dcPrevIn = 0
                    st.dcPrevOut = 0
                    return
                }

                // Critically-damped 2nd-order spring-damper (zeta = 1.0, f_n = 45 Hz):
                // - Bridges 60 Hz mouse polling cleanly across 93 Hz audio buffers (no chop)
                // - Tracks targetPos within ~15 ms with ZERO overshoot and ZERO lag buildup
                // - Naturally decelerates vel -> 0 when hand stops (even with mouse held down)
                let dt = 1.0 / outSR
                let omega = 2.0 * Double.pi * 45.0
                let k = omega * omega
                let c = 2.0 * omega
                let maxVel = 16.0 * st.pcmSampleRate
                let minAudibleVel = 0.015 * st.pcmSampleRate
                let fullGainVel = 0.14 * st.pcmSampleRate
                let dcR: Float = 0.992

                st.samples.withUnsafeBufferPointer { buf in
                    guard let base = buf.baseAddress else { return }
                    var pos = st.pos
                    var vel = st.vel
                    var dcIn = st.dcPrevIn
                    var dcOut = st.dcPrevOut

                    // Fast minimap/needle-search drags can move >16x realtime; keep the
                    // stylus within 0.12 s of the cursor so it tracks immediately and
                    // settles in ~15 ms when the hand stops (no multi-second catch-up).
                    let maxLag = 0.40 * st.pcmSampleRate
                    let leapErr = targetPos - pos
                    if abs(leapErr) > maxLag {
                        let keepOffset = 0.12 * st.pcmSampleRate
                        pos = targetPos - (leapErr > 0 ? keepOffset : -keepOffset)
                        pos = max(0.0, min(pos, maxPos))
                    }

                    for i in 0..<count {
                        let err = targetPos - pos
                        let acc = k * err - c * vel
                        vel = max(-maxVel, min(maxVel, vel + acc * dt))
                        pos += vel * dt
                        if pos < 0.0 {
                            pos = 0.0
                            vel = 0.0
                        } else if pos > maxPos {
                            pos = maxPos
                            vel = 0.0
                        }

                        // Physical stylus velocity transducer response: stationary groove = 0.0
                        let speed = abs(vel)
                        let gain: Float
                        if speed <= minAudibleVel {
                            gain = 0.0
                        } else if speed >= fullGainVel {
                            gain = st.volume
                        } else {
                            let t = Float((speed - minAudibleVel) / (fullGainVel - minAudibleVel))
                            gain = st.volume * t
                        }

                        let idx = Int(pos)
                        let frac = Float(pos - Double(idx))
                        let raw = (base[idx] + (base[idx + 1] - base[idx]) * frac) * gain
                        let y = raw - dcIn + dcR * dcOut
                        dcIn = raw
                        dcOut = y
                        firstPtr[i] = y
                    }

                    st.pos = pos
                    st.vel = vel
                    st.dcPrevIn = dcIn
                    st.dcPrevOut = dcOut
                }

                for chIdx in 1..<abl.count {
                    if let chPtr = abl[chIdx].mData?.assumingMemoryBound(to: Float.self) {
                        chPtr.update(from: firstPtr, count: count)
                    }
                }
            }
            return noErr
        }
    }

    /// Created in a `nonisolated` context so Swift 6 never attaches a `@MainActor`
    /// runtime isolation assertion to CoreAudio's real-time IO render thread.
    nonisolated private static func makeMetronomeNode(
        format: AVAudioFormat,
        lock: OSAllocatedUnfairLock<MetronomeState>
    ) -> AVAudioSourceNode {
        AVAudioSourceNode(format: format) { _, timestamp, frameCount, audioBufferList -> OSStatus in
            let abl = UnsafeMutableAudioBufferListPointer(audioBufferList)
            let count = Int(frameCount)
            guard count > 0, !abl.isEmpty else { return noErr }

            let ts = timestamp.pointee
            let hostValid = (ts.mFlags.rawValue & AudioTimeStampFlags.hostTimeValid.rawValue) != 0
            let bufHostSec = hostValid ? AVAudioTime.seconds(forHostTime: ts.mHostTime) : CACurrentMediaTime()

            lock.withLockUnchecked { st in
                let dt = 1.0 / max(st.sampleRate, 1.0)
                guard st.isPlaying else {
                    for buf in abl {
                        if let ptr = buf.mData?.assumingMemoryBound(to: Float.self) {
                            for i in 0..<count { ptr[i] = 0 }
                        }
                    }
                    st.clickSamplesRemaining = 0
                    return
                }

                let startSec: Double
                if st.hasHostAnchor {
                    startSec = st.anchorTrackSec + (bufHostSec - st.anchorHostSec)
                } else {
                    startSec = st.anchorTrackSec
                    st.anchorTrackSec += Double(count) * dt
                }
                let endSec = startSec + Double(count) * dt

                var triggerIdx = -1
                var triggerDownbeat = false
                if st.enabled, !st.beats.isEmpty, endSec >= 0 {
                    var lo = 0
                    var hi = st.beats.count
                    while lo < hi {
                        let mid = (lo + hi) / 2
                        if st.beats[mid].timeSec < startSec {
                            lo = mid + 1
                        } else {
                            hi = mid
                        }
                    }
                    if lo < st.beats.count, lo != st.lastTriggeredIndex {
                        let b = st.beats[lo]
                        if b.timeSec < endSec {
                            let sampleOff = Int(((b.timeSec - startSec) * st.sampleRate).rounded())
                            triggerIdx = max(0, min(count - 1, sampleOff))
                            triggerDownbeat = b.isDownbeat
                            st.lastTriggeredIndex = lo
                        }
                    }
                }

                // Synthesize into channel 0, then mirror to all remaining channels (stereo).
                guard let firstPtr = abl[0].mData?.assumingMemoryBound(to: Float.self) else { return }
                for i in 0..<count {
                    if i == triggerIdx {
                        st.clickFreq = triggerDownbeat ? 1950.0 : 1180.0
                        let durSec = triggerDownbeat ? 0.032 : 0.024
                        st.clickTotalSamples = max(1, Int(durSec * st.sampleRate))
                        st.clickSamplesRemaining = st.clickTotalSamples
                        st.clickPhase = 0
                        // Strong, punchy Rekordbox-style woodblock click scaled by user metronomeVolume.
                        st.clickGain = st.volume * (triggerDownbeat ? 1.55 : 1.05)
                    }
                    if st.clickSamplesRemaining > 0 {
                        let elapsed = Double(st.clickTotalSamples - st.clickSamplesRemaining)
                        let progress = elapsed / Double(st.clickTotalSamples)
                        let attack = min(1.0, elapsed / max(1.0, 0.0008 * st.sampleRate))
                        let decay = exp(-6.2 * progress)
                        // Sharp percussive transient + 3-harmonic resonant click, soft-limited with tanh.
                        let transient = elapsed < (0.0018 * st.sampleRate) ? 0.45 * sin(3.5 * st.clickPhase) : 0.0
                        let tone =
                            0.62 * sin(st.clickPhase) + 0.28 * sin(2.0 * st.clickPhase) + 0.14
                            * sin(3.0 * st.clickPhase) + transient
                        let raw = Float(tone * attack * decay) * st.clickGain
                        firstPtr[i] = tanh(raw) * 0.96
                        st.clickPhase += 2.0 * Double.pi * st.clickFreq * dt
                        st.clickSamplesRemaining -= 1
                    } else {
                        firstPtr[i] = 0
                    }
                }
                for chIdx in 1..<abl.count {
                    if let chPtr = abl[chIdx].mData?.assumingMemoryBound(to: Float.self) {
                        chPtr.update(from: firstPtr, count: count)
                    }
                }
            }
            return noErr
        }
    }

    nonisolated private static func scheduleSegmentNonisolated(
        player: AVAudioPlayerNode,
        file: AVAudioFile,
        startingFrame: AVAudioFramePosition,
        frameCount: AVAudioFrameCount,
        onComplete: @escaping @Sendable () -> Void
    ) {
        player.scheduleSegment(
            file,
            startingFrame: startingFrame,
            frameCount: frameCount,
            at: nil,
            completionHandler: onComplete
        )
    }

    func updateBeats(_ beats: [DecodedBeat]) {
        let mapped = beats.map { (timeSec: $0.timeSec, isDownbeat: $0.beatNumber == 1) }
        metronome.withLock {
            $0.beats = mapped
            $0.lastTriggeredIndex = -1
        }
    }

    func load(path: String?, durationHint: Double) {
        if loadedPath == path, audioFile != nil {
            if durationSec <= 0 { durationSec = durationHint }
            return
        }
        stop()
        loadGeneration &+= 1
        let gen = loadGeneration
        scrubDecodeTask?.cancel()
        scrubDecodeTask = nil
        scrub.withLock {
            $0.isScrubbing = false
            $0.samples = []
            $0.pos = 0
            $0.vel = 0
            $0.dcPrevIn = 0
            $0.dcPrevOut = 0
        }

        loadedPath = path
        audioFile = nil
        audioError = nil
        playheadSec = 0
        scheduleStartSec = 0
        hasSmoothOrigin = false
        hasAudioAnchor = false
        lastSeenRenderHostTime = 0
        cueSec = 0
        durationSec = durationHint
        publishDisplayClock()
        notifyScrubListeners()

        guard let path, !path.isEmpty else { return }
        let url = URL(fileURLWithPath: path)
        guard FileManager.default.fileExists(atPath: path) else {
            audioError = "Audio file not found on disk."
            return
        }
        do {
            let file = try AVAudioFile(forReading: url)
            audioFile = file
            fileSampleRate = file.processingFormat.sampleRate
            fileLengthFrames = file.length
            durationSec = fileSampleRate > 0 ? Double(fileLengthFrames) / fileSampleRate : durationHint
            publishDisplayClock()
            engine.disconnectNodeOutput(playerNode)
            engine.connect(
                playerNode,
                to: usesInlineDucker ? playerMixerNode : engine.mainMixerNode,
                format: file.processingFormat
            )
            startScrubBufferDecode(url: url, generation: gen)
        } catch {
            audioError = "Unable to open audio: \(error.localizedDescription)"
        }
    }

    /// Decodes a compact mono Float32 buffer (~22-24 kHz) in the background so
    /// dragging the detail waveform produces immediate CDJ-style vinyl scrub audio.
    private func startScrubBufferDecode(url: URL, generation: UInt64) {
        scrubDecodeTask = Task.detached(priority: .utility) { [weak self] in
            guard let file = try? AVAudioFile(forReading: url) else { return }
            let fmt = file.processingFormat
            let sr = fmt.sampleRate
            let chCount = Int(fmt.channelCount)
            guard sr > 0, chCount > 0 else { return }

            let strideStep = max(1, Int((sr / 24000.0).rounded(.down)))
            let effSR = sr / Double(strideStep)
            // Cap scrub PCM to 20 minutes (~115 MB max) for huge mixes.
            let maxOutSamples = Int(20.0 * 60.0 * effSR)
            let estSamples = min(maxOutSamples, Int(file.length) / strideStep + 64)

            var mono = ContiguousArray<Float>()
            mono.reserveCapacity(max(0, estSamples))

            let chunkFrames: AVAudioFrameCount = 16384
            guard let buf = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: chunkFrames) else { return }

            while !Task.isCancelled && mono.count < maxOutSamples {
                buf.frameLength = 0
                do {
                    try file.read(into: buf, frameCount: chunkFrames)
                } catch {
                    break
                }
                let n = Int(buf.frameLength)
                guard n > 0 else { break }
                if let channels = buf.floatChannelData {
                    let invCh = 1.0 / Float(chCount)
                    var i = 0
                    while i < n && mono.count < maxOutSamples {
                        var sum: Float = 0
                        for c in 0..<chCount {
                            sum += channels[c][i]
                        }
                        mono.append(sum * invCh)
                        i += strideStep
                    }
                } else {
                    break
                }
            }

            guard !Task.isCancelled, !mono.isEmpty else { return }
            let pcm = mono
            await MainActor.run { [weak self] in
                guard let self, self.loadGeneration == generation else { return }
                let curSec = self.playheadSec
                self.scrub.withLock {
                    $0.samples = pcm
                    $0.pcmSampleRate = effSR
                    $0.pos = max(0, min(curSec * effSR, Double(max(0, pcm.count - 2))))
                    $0.vel = 0
                }
            }
        }
    }

    // MARK: - Rekordbox-Style Waveform Scrubbing

    func beginScrub(at sec: Double) {
        let clamped = max(0, min(sec, max(durationSec, 0)))
        isScrubbingActive = true
        wasPlayingBeforeScrub = isPlaying
        if isPlaying {
            pause()
        }
        do {
            if !engine.isRunning {
                try engine.start()
            }
        } catch {
            // Fall back to silent visual scrub if audio hardware fails to start.
        }
        let liveSR = engine.mainMixerNode.outputFormat(forBus: 0).sampleRate
        let vol = volume
        scrub.withLock {
            if liveSR > 0 { $0.outputSampleRate = liveSR }
            $0.volume = vol
            $0.targetSec = clamped
            $0.pos = max(0, min(clamped * $0.pcmSampleRate, Double(max(0, $0.samples.count - 2))))
            $0.vel = 0
            $0.dcPrevIn = 0
            $0.dcPrevOut = 0
            $0.isScrubbing = true
        }
    }

    func updateScrub(to sec: Double) {
        let clamped = max(0, min(sec, max(durationSec, 0)))
        let nowHost = CACurrentMediaTime()
        playheadSec = clamped
        scheduleStartSec = clamped
        playStartHostSec = nowHost
        smoothOriginHostSec = nowHost
        smoothOriginTrackSec = clamped
        hasSmoothOrigin = true
        hasAudioAnchor = false
        lastSeenRenderHostTime = 0
        scrub.withLock {
            $0.targetSec = clamped
            $0.isScrubbing = true
        }
        metronome.withLock {
            $0.anchorTrackSec = clamped
            $0.anchorHostSec = nowHost
            $0.hasHostAnchor = true
            $0.lastTriggeredIndex = -1
        }
        publishDisplayClock()
        notifyScrubListeners()
    }

    func endScrub() {
        guard isScrubbingActive else { return }
        isScrubbingActive = false
        scrub.withLock { $0.isScrubbing = false }
        let resume = wasPlayingBeforeScrub
        wasPlayingBeforeScrub = false
        if resume {
            play()
        }
    }

    func togglePlay() {
        // Pioneer CDJ latch: pressing PLAY while holding CUE keeps playing
        // seamlessly after CUE is released.
        if isCuePreviewing {
            isCuePreviewing = false
            return
        }
        if isPlaying { pause() } else { play() }
    }

    func play() {
        if isCuePreviewing {
            isCuePreviewing = false
            return
        }
        guard let file = audioFile else { return }
        let startSec = playheadSec >= durationSec - 0.05 ? 0 : playheadSec
        scheduleAndPlay(file: file, fromSec: startSec)
    }

    func pause() {
        guard isPlaying else { return }
        syncPlayheadFromPlayer()
        playbackToken &+= 1
        playerNode.stop()
        isPlaying = false
        isCuePreviewing = false
        metronome.withLock {
            $0.isPlaying = false
            $0.resetClickAndDucker()
        }
        ticker?.cancel()
        ticker = nil
        publishDisplayClock()
        notifyScrubListeners()
    }

    func stop() {
        isScrubbingActive = false
        wasPlayingBeforeScrub = false
        isCuePreviewing = false
        scrub.withLock { $0.isScrubbing = false }
        playbackToken &+= 1
        playerNode.stop()
        isPlaying = false
        metronome.withLock {
            $0.isPlaying = false
            $0.resetClickAndDucker()
        }
        ticker?.cancel()
        ticker = nil
        publishDisplayClock()
        notifyScrubListeners()
    }

    func seek(to sec: Double) {
        let clamped = max(0, min(sec, max(durationSec, 0)))
        let nowHost = CACurrentMediaTime()
        playheadSec = clamped
        scheduleStartSec = clamped
        playStartHostSec = nowHost
        smoothOriginHostSec = nowHost
        smoothOriginTrackSec = clamped
        hasSmoothOrigin = true
        hasAudioAnchor = false
        lastSeenRenderHostTime = 0
        metronome.withLock {
            $0.anchorTrackSec = clamped
            $0.anchorHostSec = nowHost
            $0.hasHostAnchor = true
            $0.lastTriggeredIndex = -1
        }
        publishDisplayClock()
        if isPlaying, let file = audioFile {
            scheduleAndPlay(file: file, fromSec: clamped)
        } else {
            notifyScrubListeners()
        }
    }

    /// Pioneer CDJ / Rekordbox CUE press-down behavior:
    /// - While playing: stop and jump back to `cueSec` (back-cue).
    /// - While paused away from `cueSec`: set `cueSec` at the current playhead.
    /// - While paused at `cueSec`: start temporary hold-to-play preview.
    func cuePressDown() {
        guard let file = audioFile else { return }
        if isPlaying {
            if isCuePreviewing { return }
            pause()
            seek(to: cueSec)
        } else if abs(playheadSec - cueSec) > 0.015 {
            setCue(at: playheadSec)
        } else {
            isCuePreviewing = true
            scheduleAndPlay(file: file, fromSec: cueSec)
        }
    }

    /// Pioneer CDJ / Rekordbox CUE release behavior:
    /// If holding temporary cue preview (and not latched via Play), stop and
    /// return cleanly to `cueSec`.
    func cuePressUp() {
        guard isCuePreviewing else { return }
        isCuePreviewing = false
        pause()
        seek(to: cueSec)
    }

    func setCue(at sec: Double? = nil) {
        cueSec = max(0, min(sec ?? playheadSec, max(durationSec, 0)))
        publishDisplayClock()
        notifyScrubListeners()
    }

    func jumpToCue() {
        seek(to: cueSec)
    }

    /// Pioneer CDJ Hot Cue trigger: immediately jumps to `sec` and plays
    /// continuously (whether previously paused or playing).
    func jumpAndPlay(to sec: Double) {
        guard let file = audioFile else { return }
        isCuePreviewing = false
        let clamped = max(0, min(sec, max(durationSec, 0)))
        scheduleAndPlay(file: file, fromSec: clamped)
    }

    func jumpBy(seconds delta: Double) {
        seek(to: playheadSec + delta)
    }

    private func scheduleAndPlay(file: AVAudioFile, fromSec: Double) {
        playbackToken &+= 1
        let token = playbackToken
        playerNode.stop()

        let clampedSec = max(0, min(fromSec, max(durationSec - 0.01, 0)))
        let startFrame = AVAudioFramePosition((clampedSec * fileSampleRate).rounded())
        let remaining = max(AVAudioFramePosition(0), fileLengthFrames - startFrame)
        guard remaining > 0 else {
            isPlaying = false
            return
        }

        let startHost = CACurrentMediaTime()
        scheduleStartFrame = startFrame
        scheduleStartSec = clampedSec
        playStartHostSec = startHost
        smoothOriginHostSec = startHost
        smoothOriginTrackSec = clampedSec
        hasSmoothOrigin = true
        hasAudioAnchor = false
        lastSeenRenderHostTime = 0
        playheadSec = clampedSec

        do {
            if !engine.isRunning {
                try engine.start()
            }
        } catch {
            audioError = "Audio engine failed: \(error.localizedDescription)"
            isPlaying = false
            return
        }

        Self.scheduleSegmentNonisolated(
            player: playerNode,
            file: file,
            startingFrame: startFrame,
            frameCount: AVAudioFrameCount(min(remaining, AVAudioFramePosition(UInt32.max)))
        ) { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, self.playbackToken == token, self.isPlaying else { return }
                self.isPlaying = false
                self.playheadSec = self.durationSec
                self.metronome.withLock {
                    $0.isPlaying = false
                    $0.resetClickAndDucker()
                }
                self.ticker?.cancel()
                self.ticker = nil
                self.publishDisplayClock()
                self.notifyScrubListeners()
            }
        }

        let liveSR = engine.mainMixerNode.outputFormat(forBus: 0).sampleRate
        metronome.withLock {
            if liveSR > 0 { $0.sampleRate = liveSR }
            $0.anchorTrackSec = clampedSec
            $0.anchorHostSec = startHost
            $0.hasHostAnchor = true
            $0.lastTriggeredIndex = -1
            $0.resetClickAndDucker()
            $0.isPlaying = true
        }
        playerNode.play()
        isPlaying = true
        publishDisplayClock()
        notifyScrubListeners()
        startTicker()
    }

    private func startTicker() {
        ticker?.cancel()
        ticker = Task { [weak self] in
            // Quick initial lock onto CoreAudio's first `lastRenderTime` after
            // `awaitIOCycle`, then ~15 Hz updates for timecode / live BPM / PLL drift.
            try? await Task.sleep(for: .milliseconds(20))
            if !Task.isCancelled, let self, self.isPlaying {
                self.syncPlayheadFromPlayer()
            }
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(66))
                guard !Task.isCancelled, let self, self.isPlaying else { break }
                self.syncPlayheadFromPlayer()
            }
        }
    }

    private func syncPlayheadFromPlayer() {
        let sec = interpolatedPlayheadSec()
        playheadSec = sec
        // Anchor metronome directly to AVAudioPlayerNode's exact CoreAudio hostTime <-> sampleTime!
        if let nodeTime = playerNode.lastRenderTime,
            nodeTime.isHostTimeValid,
            let playerTime = playerNode.playerTime(forNodeTime: nodeTime),
            playerTime.sampleTime >= 0,
            fileSampleRate > 0
        {
            let sampleSec = Double(scheduleStartFrame + playerTime.sampleTime) / fileSampleRate
            let renderHostSec = AVAudioTime.seconds(forHostTime: nodeTime.hostTime)
            metronome.withLock {
                $0.anchorTrackSec = sampleSec
                $0.anchorHostSec = renderHostSec
                $0.hasHostAnchor = true
            }
        }
    }
}
