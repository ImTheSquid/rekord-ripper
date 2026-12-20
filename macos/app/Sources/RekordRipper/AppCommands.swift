import AppKit
import SwiftUI

struct AppCommands: Commands {
    let model: SessionModel

    var body: some Commands {
        CommandGroup(replacing: .newItem) {
            Button("New Playlist…") { promptNewPlaylist(model, in: nil) }
                .keyboardShortcut("n", modifiers: .command)
        }

        CommandGroup(after: .sidebar) {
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
            Divider()
            Button("Import Downloads") { model.importDownloads() }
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
            Toggle("Replace Existing Cues", isOn: Binding(
                get: { model.copyReplace }, set: { model.setCopyOptions(replace: $0, lock: model.copyLock) }))
            Toggle("Lock After Copying", isOn: Binding(
                get: { model.copyLock }, set: { model.setCopyOptions(replace: model.copyReplace, lock: $0) }))
            Divider()
            Toggle("Allow Writes While Rekordbox Is Running", isOn: Binding(
                get: { model.bypassRekordboxCheck },
                set: { $0 ? confirmBypassRekordboxCheck(model) : model.setBypassRekordboxCheck(false) }))
        }

        CommandGroup(replacing: .help) {
            Button("Search Syntax") { showSearchHelp() }
                .keyboardShortcut("?", modifiers: .command)
        }
    }

    @MainActor
    private func showSearchHelp() {
        let alert = NSAlert()
        alert.messageText = "Search Syntax"
        alert.informativeText = """
        burial untrue            both words, in any order
        "burial untrue"          adjacent, in that order
        burial -remix            excludes remix
        burial OR zomby          either one
        p:"jack night"           tracks in a playlist or folder
        is:stream  is:missing    where the audio lives
        is:lossless  type:flac   what you have
        has:cues  is:locked      what the track carries
        bpm:120-130  len:>6m     numbers, comparisons and spans

        Every term matches as a substring. A numeric query is an exact track ID.
        """
        alert.runModal()
    }
}

/// Asks for a name, then makes the playlist in `folder`, or at the top level.
@MainActor
func promptNewPlaylist(_ model: SessionModel, in folder: PlaylistNode?) {
    let alert = NSAlert()
    alert.messageText = "New Playlist"
    alert.informativeText = folder.map { "In \($0.name)." } ?? "At the top level."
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
func confirmDeletePlaylist(_ model: SessionModel, _ node: PlaylistNode) {
    let alert = NSAlert()
    alert.messageText = "Delete the playlist “\(node.name)”?"
    alert.informativeText = "Its tracks stay in your library. The notice afterwards can undo it."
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
    alert.informativeText = "Use search syntax to set a default for this view. "
        + "Apply to All replaces the default in every Library view. Leave the field empty to clear the filter."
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
    alert.messageText = tracks.count == 1
        ? "Delete “\(first.displayTitle)” from the library?"
        : "Delete \(tracks.count) tracks from the library?"
    alert.informativeText = "This removes the tracks from the rekordbox collection and its playlists. "
        + "The removal can sync to other devices. Audio files used by other tracks stay where they are."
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
    alert.informativeText = "Rekordbox keeps its own copy of the database in memory and may overwrite "
        + "or corrupt these changes. This lasts until you quit Rekord Ripper."
    alert.addButton(withTitle: "Cancel")
    alert.addButton(withTitle: "Allow Writes")
    if alert.runModal() == .alertSecondButtonReturn {
        model.setBypassRekordboxCheck(true)
    }
}
