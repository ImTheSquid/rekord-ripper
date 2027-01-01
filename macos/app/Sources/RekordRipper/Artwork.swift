import ImageIO
import SwiftUI

/// Observable cache generation bumped whenever cover art files are written or replaced on disk.
@MainActor
@Observable
final class ArtworkClock {
    static let shared = ArtworkClock()
    private(set) var revision: UInt64 = 0

    func bump() {
        revision &+= 1
    }
}

/// Cover art thumbnails, decoded off the main thread and kept for reuse.
enum Artwork {
    /// NSCache is thread-safe.
    nonisolated(unsafe) private static let cache = NSCache<NSString, CGImage>()

    @MainActor
    static func invalidateAll() {
        cache.removeAllObjects()
        ArtworkClock.shared.bump()
    }

    /// Synchronous cache lookup so table cells avoid spawning tasks on cache hits.
    static func cached(_ path: String, pixels: Int) -> CGImage? {
        cache.object(forKey: "\(pixels)|\(path)" as NSString)
    }

    static func thumbnail(_ path: String, pixels: Int) async -> CGImage? {
        let key = "\(pixels)|\(path)" as NSString
        if let hit = cache.object(forKey: key) { return hit }
        let image = await Task.detached(priority: .utility) { () -> CGImage? in
            guard let source = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil) else { return nil }
            let options =
                [
                    kCGImageSourceCreateThumbnailFromImageAlways: true,
                    kCGImageSourceCreateThumbnailWithTransform: true,
                    kCGImageSourceThumbnailMaxPixelSize: pixels,
                ] as CFDictionary
            return CGImageSourceCreateThumbnailAtIndex(source, 0, options)
        }.value
        if let image { cache.setObject(image, forKey: key) }
        return image
    }
}

struct ArtworkView: View {
    let path: String?
    let size: CGFloat
    @State private var image: CGImage?
    @Environment(\.displayScale) private var scale

    var body: some View {
        let rev = ArtworkClock.shared.revision
        ZStack {
            if let image {
                Image(decorative: image, scale: scale)
                    .resizable()
                    .interpolation(.high)
                    .scaledToFill()
            } else {
                Rectangle().fill(.quaternary)
                Image(systemName: "music.note")
                    .font(.system(size: size * 0.4))
                    .foregroundStyle(.secondary)
            }
        }
        .frame(width: size, height: size)
        .clipShape(.rect(cornerRadius: size > 32 ? 6 : 3))
        .task(id: "\(rev)|\(path ?? "")") {
            guard let path else { image = nil; return }
            let pixels = Int(size * scale)
            if let hit = Artwork.cached(path, pixels: pixels) {
                image = hit
                return
            }
            image = nil
            image = await Artwork.thumbnail(path, pixels: pixels)
        }
    }
}
