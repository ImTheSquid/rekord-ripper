import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct AppCommands: Commands {
    let model: SessionModel
    let updater: UpdaterController

    var body: some Commands {
        CommandGroup(after: .appInfo) {
            Button("Check for Updates…") { updater.checkForUpdates() }
                .disabled(!updater.canCheckForUpdates)
            Button("Acknowledgments…") {
                if let url = Bundle.main.url(forResource: "THIRD_PARTY_NOTICES", withExtension: "md") {
                    NSWorkspace.shared.open(url)
                }
            }
        }

        CommandGroup(replacing: .newItem) {
            Button("New Playlist…") { promptNewPlaylist(model, in: nil) }
                .keyboardShortcut("n", modifiers: .command)
            Button("Import Local Files…") { promptImportLocalFiles(model, into: nil) }
                .keyboardShortcut("o", modifiers: .command)
        }

        CommandGroup(after: .sidebar) {
            Button(model.deckShown ? "Hide Beat Grid Deck" : "Show Beat Grid Deck") { model.toggleDeck() }
                .keyboardShortcut("e", modifiers: .command)
            Button(model.inspectorShown ? "Hide Inspector" : "Show Inspector") { model.inspectorShown.toggle() }
                .keyboardShortcut("i", modifiers: [.command, .option])
            Button("Activity") { model.activityShown.toggle() }
                .keyboardShortcut("0", modifiers: .command)
        }

        CommandMenu("Library") {
            Button("Reload") { model.reload() }
                .keyboardShortcut("r", modifiers: .command)
            Divider()
            Button("Find Better Copies") { model.findBetterCopies(model.selection) }
                .keyboardShortcut("f", modifiers: [.command, .shift])
                .disabled(model.selection.isEmpty)
            Button("Analyze Beat Grids (PhaseIt)…") { model.analyzeTracks(model.selection) }
                .keyboardShortcut("a", modifiers: [.command, .shift])
                .disabled(model.selection.isEmpty || model.analyze.busy)
            Menu("Analysis Lock") {
                let selected = model.selectedTracks
                Button("Lock") { model.setTracksLocked(model.selection, locked: true) }
                    .disabled(!selected.contains { !$0.locked })
                Button("Unlock") { model.setTracksLocked(model.selection, locked: false) }
                    .disabled(!selected.contains { $0.locked })
            }
            .disabled(model.selection.isEmpty)
            Button("Fetch Cover Art…") {
                model.fetchCovers(for: model.selection, includeExisting: model.selection.count == 1)
            }
            .disabled(model.selection.isEmpty || model.coverStatus.busy)
            Button("Fetch Missing Cover Art…") {
                model.fetchMissingCovers()
            }
            .disabled(model.coverStatus.busy)
            let singleArtSource = model.selectedTracks.count == 1 ? model.selectedTracks.first : nil
            Button("Copy Cover Art") {
                if let src = singleArtSource { model.rememberCoverArtSource(src.id) }
            }
            .disabled(singleArtSource?.artworkPath == nil)
            Button(model.copiedArtworkTrack.map { "Paste Cover Art from “\($0.displayTitle)”" } ?? "Paste Cover Art") {
                if let copied = model.copiedArtworkTrack {
                    model.copyCoverArt(from: copied.id, to: model.selection)
                }
            }
            .disabled(
                model.copiedArtworkTrack == nil
                    || !model.selection.contains { $0 != model.copiedArtworkTrackId }
                    || !model.deckCanWrite
                    || model.coverCopyBusy
            )
            if model.deckShown {
                Button("Undo Deck Edit") { model.undoDeckEdit() }
                    .disabled(!model.deckCanUndo)
                Button("Redo Deck Edit") { model.redoDeckEdit() }
                    .disabled(!model.deckCanRedo)
            }
            Divider()
            Button("Import Local Files…") { promptImportLocalFiles(model, into: nil) }
            Button("Auto Relocate Missing Files…") { promptAutoRelocate(model, ids: []) }
            Button("Import Downloads…") { model.importDownloads() }
            Button("Check Downloads") { model.checkDownloads() }
            Divider()
            Group {
                Button("Move Up") { model.move(.up) }
                    .keyboardShortcut(.upArrow, modifiers: [.command, .option])
                Button("Move Down") { model.move(.down) }
                    .keyboardShortcut(.downArrow, modifiers: [.command, .option])
                Button("Move to Top") { model.move(.top) }
                    .keyboardShortcut(.upArrow, modifiers: [.command, .option, .shift])
                Button("Move to Bottom") { model.move(.bottom) }
                    .keyboardShortcut(.downArrow, modifiers: [.command, .option, .shift])
            }
            .disabled(!model.canReorder)
            Divider()
            Toggle(
                "Replace Existing Cues",
                isOn: Binding(
                    get: { model.copyReplace }, set: { model.setCopyOptions(replace: $0, lock: model.copyLock) }))
            Toggle(
                "Lock After Copying",
                isOn: Binding(
                    get: { model.copyLock }, set: { model.setCopyOptions(replace: model.copyReplace, lock: $0) }))
            Divider()
            Toggle(
                "Allow Writes While Rekordbox Is Running",
                isOn: Binding(
                    get: { model.bypassRekordboxCheck },
                    set: { $0 ? confirmBypassRekordboxCheck(model) : model.setBypassRekordboxCheck(false) }))
        }

        CommandGroup(replacing: .help) {
            Button("Search Syntax…") { showSearchHelp() }
                .keyboardShortcut("?", modifiers: .command)
        }
    }

    @MainActor
    private func showSearchHelp() {
        let alert = NSAlert()
        alert.messageText = "Search Syntax"
        alert.informativeText = """
            burial untrue            both words
            "burial untrue"          exact phrase
            burial -remix            exclude term
            burial OR zomby          either term
            p:"jack night"           playlist or folder
            is:stream  is:missing    source or file status
            is:lossless  type:flac   format
            has:cues  is:locked      cues or lock status
            bpm:120-130  len:>6m     BPM or duration

            Terms match substrings. Numbers alone match a track ID.
            """
        alert.runModal()
    }
}

/// Opens a multi-file audio picker and imports the chosen local tracks directly
/// into the collection (and into `playlist` or the active editable playlist, if any).
@MainActor
func promptImportLocalFiles(_ model: SessionModel, into playlist: PlaylistNode?) {
    let target = playlist ?? model.editablePlaylist
    let panel = NSOpenPanel()
    panel.title = target.map { "Import Local Audio Files into “\($0.name)”" } ?? "Import Local Audio Files"
    panel.canChooseFiles = true
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = true
    let audioExts = ["flac", "wav", "aiff", "aif", "mp3", "m4a", "alac"]
    panel.allowedContentTypes = audioExts.compactMap { UTType(filenameExtension: $0) } + [.audio]
    if panel.runModal() == .OK, !panel.urls.isEmpty {
        model.importLocalFiles(panel.urls, into: target?.id)
    }
}

/// Opens a single-file audio picker to relocate an existing track row in place.
@MainActor
func promptRelocateTrack(_ model: SessionModel, track: Track) {
    let panel = NSOpenPanel()
    panel.title = "Relocate “\(track.displayTitle)”"
    panel.canChooseFiles = true
    panel.canChooseDirectories = false
    panel.allowsMultipleSelection = false
    let audioExts = ["flac", "wav", "aiff", "aif", "mp3", "m4a", "alac"]
    panel.allowedContentTypes = audioExts.compactMap { UTType(filenameExtension: $0) } + [.audio]
    if panel.runModal() == .OK, let url = panel.url {
        model.relocateTrack(track.id, to: url)
    }
}

/// Opens a folder picker to auto-relocate missing tracks (all missing tracks when `ids` is empty).
@MainActor
func promptAutoRelocate(_ model: SessionModel, ids: [Track.ID]) {
    let panel = NSOpenPanel()
    panel.title =
        ids.isEmpty
        ? "Choose Folder to Auto Relocate Missing Files"
        : "Choose Folder to Auto Relocate \(ids.count) Track(s)"
    panel.canChooseFiles = false
    panel.canChooseDirectories = true
    panel.allowsMultipleSelection = false
    if panel.runModal() == .OK, let url = panel.url {
        model.autoRelocate(ids, in: url)
    }
}

/// Asks for a name, then makes the playlist in `folder`, or at the top level.
@MainActor
func promptNewPlaylist(_ model: SessionModel, in folder: PlaylistNode?) {
    let alert = NSAlert()
    alert.messageText = "New Playlist"
    alert.informativeText = folder.map { "In “\($0.name)”" } ?? ""
    let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 24))
    field.placeholderString = "Name"
    alert.accessoryView = field
    alert.addButton(withTitle: "Create")
    alert.addButton(withTitle: "Cancel")
    alert.window.initialFirstResponder = field
    guard alert.runModal() == .alertFirstButtonReturn else { return }
    let name = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
    if !name.isEmpty { model.newPlaylist(named: name, in: folder) }
}

@MainActor
func promptRenamePlaylist(_ model: SessionModel, _ node: PlaylistNode) {
    let kind = node.folder ? "Folder" : "Playlist"
    let alert = NSAlert()
    alert.messageText = "Rename \(kind)"
    alert.informativeText = "Current name: “\(node.name)”"
    let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 260, height: 24))
    field.placeholderString = "\(kind) name"
    field.stringValue = node.name
    alert.accessoryView = field
    alert.addButton(withTitle: "Rename")
    alert.addButton(withTitle: "Cancel")
    alert.window.initialFirstResponder = field
    guard alert.runModal() == .alertFirstButtonReturn else { return }
    let name = field.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
    if !name.isEmpty && name != node.name {
        model.renamePlaylist(node, to: name)
    }
}

@MainActor
func confirmDeletePlaylist(_ model: SessionModel, _ node: PlaylistNode) {
    let alert = NSAlert()
    alert.messageText = "Delete “\(node.name)”?"
    alert.informativeText = "Tracks stay in your library."
    alert.addButton(withTitle: "Delete")
    alert.addButton(withTitle: "Cancel")
    alert.buttons[0].hasDestructiveAction = true
    if alert.runModal() == .alertFirstButtonReturn {
        model.deletePlaylist(node)
    }
}

@MainActor
func promptDefaultFilter(_ model: SessionModel, code: UInt8, title: String) {
    let saved = model.defaultFilter(for: code)
    let alert = NSAlert()
    alert.messageText = "Default Filter for \(title)"
    alert.informativeText = "Default search filter for this view. Leave empty to clear."
    let field = NSTextField(frame: NSRect(x: 0, y: 0, width: 300, height: 24))
    field.placeholderString = "is:local -is:lossless"
    field.stringValue = saved
    alert.accessoryView = field
    alert.window.initialFirstResponder = field
    alert.addButton(withTitle: "Save")
    alert.addButton(withTitle: "Cancel")
    alert.addButton(withTitle: "Apply to All").isEnabled = !model.collections.isEmpty
    let clearTag = saved.isEmpty ? nil : alert.addButton(withTitle: "Clear Filter").tag
    let response = alert.runModal()
    switch response {
    case .alertFirstButtonReturn: model.setDefaultFilter(field.stringValue, for: code)
    case .alertThirdButtonReturn: model.setDefaultFilter(field.stringValue, for: code, applyToAll: true)
    default:
        if response.rawValue == clearTag { model.setDefaultFilter("", for: code) }
    }
}

@MainActor
func confirmDeleteTracks(_ model: SessionModel, _ ids: Set<Track.ID>) {
    let tracks = model.visibleTracks.filter { ids.contains($0.id) }
    guard let first = tracks.first else { return }
    let alert = NSAlert()
    alert.messageText =
        tracks.count == 1
        ? "Delete “\(first.displayTitle)” from the library?"
        : "Delete \(tracks.count) tracks from the library?"
    alert.informativeText = "Removes selected tracks from rekordbox and its playlists. Shared audio files are kept."
    let audio = NSButton(checkboxWithTitle: "Move local audio files to Trash", target: nil, action: nil)
    audio.sizeToFit()
    audio.isEnabled = tracks.contains { $0.origin == .local && $0.present == true }
    alert.accessoryView = audio
    alert.addButton(withTitle: "Cancel")
    alert.addButton(withTitle: "Delete")
    alert.buttons[1].hasDestructiveAction = true
    if alert.runModal() == .alertSecondButtonReturn {
        model.deleteTracks(tracks, withAudio: audio.state == .on)
    }
}

/// Off by default and never remembered: the GUI equivalent of the CLI's
/// deliberately unwieldy override flag.
@MainActor
func confirmBypassRekordboxCheck(_ model: SessionModel) {
    let alert = NSAlert()
    alert.alertStyle = .critical
    alert.messageText = "Write to master.db while rekordbox is open?"
    alert.informativeText = "Rekordbox may overwrite or corrupt changes while open. Resets on quit."
    alert.addButton(withTitle: "Cancel")
    alert.addButton(withTitle: "Allow Writes")
    if alert.runModal() == .alertSecondButtonReturn {
        model.setBypassRekordboxCheck(true)
    }
}
