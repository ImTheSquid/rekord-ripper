import Combine
import Foundation
import Sparkle

/// Thin SwiftUI-observable bridge around Sparkle's standard updater controller.
@MainActor @Observable
final class UpdaterController {
    @ObservationIgnored private let controller: SPUStandardUpdaterController?
    @ObservationIgnored private var cancellables = Set<AnyCancellable>()

    private(set) var canCheckForUpdates = false
    var automaticallyChecksForUpdates: Bool {
        didSet {
            guard let updater = controller?.updater,
                updater.automaticallyChecksForUpdates != automaticallyChecksForUpdates
            else { return }
            updater.automaticallyChecksForUpdates = automaticallyChecksForUpdates
        }
    }

    var isAvailable: Bool { controller != nil }

    var currentVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "Dev"
    }

    init() {
        let isBundledApp =
            Bundle.main.bundleURL.pathExtension == "app"
            && Bundle.main.object(forInfoDictionaryKey: "SUFeedURL") != nil
        guard isBundledApp else {
            self.controller = nil
            self.automaticallyChecksForUpdates = false
            return
        }

        let controller = SPUStandardUpdaterController(
            startingUpdater: true,
            updaterDelegate: nil,
            userDriverDelegate: nil
        )
        self.controller = controller
        self.canCheckForUpdates = controller.updater.canCheckForUpdates
        self.automaticallyChecksForUpdates = controller.updater.automaticallyChecksForUpdates

        controller.updater.publisher(for: \.canCheckForUpdates)
            .sink { [weak self] allowed in
                Task { @MainActor [weak self] in
                    self?.canCheckForUpdates = allowed
                }
            }
            .store(in: &cancellables)
    }

    func checkForUpdates() {
        controller?.checkForUpdates(nil)
    }
}
