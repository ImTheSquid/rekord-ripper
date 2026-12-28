import SwiftUI

/// Zoomed, scrolling 3-band RGB detail waveform + baked-in beat grid, Bar-1
/// pills, anchors, cues, and playhead rendered in a single 120Hz Metal pass.
struct DetailWaveformView: View {
    let audioDeck: AudioDeckController
    let detailRGB: [UInt8]
    let waveformFPS: Double
    let durationSec: Double
    let pointsPerSec: Double
    let beats: [DecodedBeat]
    let anchorsSec: [Double]
    let cues: [CueMark]
    let onScrub: (Double) -> Void
    let onZoom: (Double) -> Void

    var body: some View {
        MetalWaveformView(
            audioDeck: audioDeck,
            rgbData: detailRGB,
            waveformFPS: waveformFPS,
            durationSec: durationSec,
            pointsPerSec: pointsPerSec,
            beats: beats,
            anchorsSec: anchorsSec,
            cues: cues,
            topRailPt: 16,
            isOverview: false,
            isPlaying: audioDeck.isPlaying,
            onScrub: onScrub,
            onZoom: onZoom
        )
        .overlay(RoundedRectangle(cornerRadius: 6).strokeBorder(Color.white.opacity(0.10), lineWidth: 0.5))
        .clipShape(RoundedRectangle(cornerRadius: 6))
    }
}

/// Full-track 1,200-column 3-band RGB overview strip + baked-in cues, anchors,
/// zoomed viewport highlight, and playhead rendered in a single Metal pass.
struct OverviewWaveformView: View {
    let audioDeck: AudioDeckController
    let overviewRGB: [UInt8]
    let durationSec: Double
    let pointsPerSec: Double
    let anchorsSec: [Double]
    let cues: [CueMark]
    let onSeek: (Double) -> Void

    var body: some View {
        MetalWaveformView(
            audioDeck: audioDeck,
            rgbData: overviewRGB,
            waveformFPS: 0,
            durationSec: durationSec,
            pointsPerSec: pointsPerSec,
            beats: [],
            anchorsSec: anchorsSec,
            cues: cues,
            topRailPt: 0,
            isOverview: true,
            isPlaying: audioDeck.isPlaying,
            onScrub: onSeek,
            onZoom: nil
        )
        .overlay(RoundedRectangle(cornerRadius: 4).strokeBorder(Color.white.opacity(0.10), lineWidth: 0.5))
        .clipShape(RoundedRectangle(cornerRadius: 4))
    }
}
