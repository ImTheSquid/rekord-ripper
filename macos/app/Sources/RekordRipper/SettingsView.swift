import AppKit
import SwiftUI

enum SettingsTab: Hashable {
    case general, analysis, search, sources, matching, discovery
}

struct SettingsView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        @Bindable var model = model
        TabView(selection: $model.settingsTab) {
            GeneralSettings()
                .tabItem { Label("General", systemImage: "gearshape") }
                .tag(SettingsTab.general)
            AnalysisSettings()
                .tabItem { Label("Analysis", systemImage: "waveform.path.ecg") }
                .tag(SettingsTab.analysis)
            SettingsPage(groups: ["Search"])
                .tabItem { Label("Search", systemImage: "magnifyingglass") }
                .tag(SettingsTab.search)
            SettingsPage(
                groups: ["Bandcamp", "SoundCloud", "Soulseek"],
                footer: "Saved to credentials.toml (mode 0600). Secrets are write-only."
            )
            .tabItem { Label("Sources", systemImage: "network") }
            .tag(SettingsTab.sources)
            SettingsPage(
                groups: ["Fingerprint Gate"],
                footer: "Thresholds for matching downloads to existing tracks."
            )
            .tabItem { Label("Matching", systemImage: "waveform") }
            .tag(SettingsTab.matching)
            Group {
                if let discovery = model.discovery.state {
                    DiscoverySettings(model: model.discovery, settings: discovery.settings)
                } else if model.discovery.error.isEmpty {
                    ProgressView("Opening Discovery")
                } else {
                    ContentUnavailableView(
                        "Discovery Unavailable", systemImage: "exclamationmark.triangle",
                        description: Text(model.discovery.error))
                }
            }
            .tabItem { Label("Discovery", systemImage: "binoculars") }
            .tag(SettingsTab.discovery)
        }
        .frame(width: 560, height: 540)
    }
}

private struct GeneralSettings: View {
    @Environment(SessionModel.self) private var model
    @Environment(UpdaterController.self) private var updater

    var body: some View {
        @Bindable var updater = updater
        Form {
            Section("Copying Analysis") {
                Toggle(
                    "Replace existing cues",
                    isOn: Binding(
                        get: { model.copyReplace }, set: { model.setCopyOptions(replace: $0, lock: model.copyLock) }))
                Toggle(
                    "Lock analysis after copying",
                    isOn: Binding(
                        get: { model.copyLock }, set: { model.setCopyOptions(replace: model.copyReplace, lock: $0) }))
            }
            Section {
                Toggle(
                    "Auto-import and check downloads",
                    isOn: Binding(
                        get: { model.autoAdvance }, set: { model.setAutoAdvance($0) }))
                ForEach(model.settings.filter { $0.group == "Downloads" }) { SettingRow(setting: $0) }
            } header: {
                Text("Downloads")
            } footer: {
                Text("Automatically imports and fingerprints downloads. Library writes require confirmation.")
                    .foregroundStyle(.secondary)
            }
            Section {
                ForEach(model.settings.filter { $0.group == "Tools" }) { SettingRow(setting: $0) }
            } header: {
                Text("Tools")
            } footer: {
                Text("Leave empty to search PATH, Homebrew, and Nix.")
                    .foregroundStyle(.secondary)
            }
            Section("Updates") {
                Toggle("Automatically check for updates", isOn: $updater.automaticallyChecksForUpdates)
                    .disabled(!updater.isAvailable)
                LabeledContent("Version \(updater.currentVersion)") {
                    Button("Check for Updates…") { updater.checkForUpdates() }
                        .disabled(!updater.canCheckForUpdates)
                }
            }
            Section {
                LabeledContent("Config file") {
                    Button("Open config.toml") { openConfig() }
                }
            }
        }
        .formStyle(.grouped)
    }

    private func openConfig() {
        let url = URL(fileURLWithPath: model.configPath)
        if !NSWorkspace.shared.open(url) {
            NSWorkspace.shared.activateFileViewerSelecting([url.deletingLastPathComponent()])
        }
    }
}

private struct AnalysisSettings: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        let info = model.phaseItModel
        Form {
            Section {
                ForEach(model.settings.filter { $0.group == "Analysis" }) { SettingRow(setting: $0) }
            } header: {
                Text("PhaseIt Beat-Grid Engine")
            } footer: {
                Text(
                    "This Mac has \(info.availableCores) CPU cores. Setting CPU cores to 0 uses \(info.defaultCores) cores automatically."
                )
                .foregroundStyle(.secondary)
            }

            Section("Model Weights") {
                LabeledContent("PhaseIt \(info.version)") {
                    if info.cached {
                        HStack(spacing: 8) {
                            Label("Ready (\(info.sizeText))", systemImage: "checkmark.circle.fill")
                                .foregroundStyle(.green)
                            Button("Reveal") {
                                let url = URL(fileURLWithPath: info.path)
                                NSWorkspace.shared.activateFileViewerSelecting([url])
                            }
                            .controlSize(.small)
                        }
                    } else if model.analyze.kind == .downloading {
                        HStack(spacing: 8) {
                            ProgressView(value: Double(model.analyze.done), total: 100)
                                .frame(width: 110)
                            Text("\(model.analyze.done)%").monospacedDigit().font(.caption)
                        }
                    } else {
                        Button("Download Model (~82 MB)") {
                            model.downloadPhaseItModel()
                        }
                    }
                }
                if !info.path.isEmpty {
                    Text(info.path)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
            }
        }
        .formStyle(.grouped)
    }
}

private struct DiscoverySettings: View {
    let model: DiscoveryModel
    @State private var settings: DiscoverySnapshot.Settings
    @State private var lastSubmission: [String: String]?
    @FocusState private var focusedField: String?

    init(model: DiscoveryModel, settings: DiscoverySnapshot.Settings) {
        self.model = model
        _settings = State(initialValue: Self.normalized(settings))
    }

    private static func normalized(_ settings: DiscoverySnapshot.Settings) -> DiscoverySnapshot.Settings {
        var copy = settings
        let trimmed = settings.playlist_prefix?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        copy.playlist_prefix = trimmed.isEmpty ? nil : trimmed
        return copy
    }

    var body: some View {
        let live = model.state?.live == true
        Form {
            Section {
                TextField("Likes profile", text: nonNil(\.soundcloud), prompt: Text("@handle"))
                    .focused($focusedField, equals: "profile")
                TextField(
                    "Playlist URL", text: nonNil(\.soundcloud_playlist),
                    prompt: Text("https://soundcloud.com/artist/sets/playlist")
                )
                .focused($focusedField, equals: "playlistURL")
            } header: {
                Text("SoundCloud")
            } footer: {
                Text("Leave blank to use saved links only.")
                    .foregroundStyle(.secondary)
            }

            Section {
                folder("Music URL inbox", path: nonNil(\.link_inbox))
            } footer: {
                Text("Imports one URL per line from .txt files and moves them to Trash in Live mode.")
                    .foregroundStyle(.secondary)
            }

            Section("Folders") {
                folder("Browser downloads", path: $settings.downloads)
                folder("Singles", path: $settings.singles)
                folder("Albums", path: $settings.albums)
            }

            Section {
                TextField("Playlist or prefix", text: nonNil(\.playlist_prefix), prompt: Text("Collection only"))
                    .focused($focusedField, equals: "prefix")
            } header: {
                Text("Rekordbox")
            } footer: {
                Text(
                    "Optional regular playlist or numbered series prefix, such as All or DJ/All. Rolls over to … 2 at 1,000 tracks."
                )
                .foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .disabled(live)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if live {
                HStack {
                    if model.error.isEmpty {
                        Label("Settings are locked while Discovery is Live.", systemImage: "lock")
                            .foregroundStyle(.secondary)
                    } else {
                        Text(model.error).foregroundStyle(.red)
                    }
                    Spacer()
                    Button("Return to Preview", action: model.returnToPreview)
                }
                .padding(.horizontal, 20)
                .padding(.vertical, 12)
                .background(.bar)
            } else {
                let error = model.error.isEmpty ? model.state?.settings_error ?? "" : model.error
                if !error.isEmpty {
                    Text(error).foregroundStyle(.red)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 20)
                        .padding(.vertical, 12)
                        .background(.bar)
                }
            }
        }
        .onSubmit(save)
        .onChange(of: focusedField) { previous, _ in
            if previous != nil { save() }
        }
        .onDisappear(perform: save)
    }

    private func folder(_ title: String, path: Binding<String>) -> some View {
        LabeledContent(title) {
            HStack {
                TextField(title, text: path, prompt: Text("not set")).labelsHidden()
                    .focused($focusedField, equals: title)
                Button("Choose…") {
                    let panel = NSOpenPanel()
                    panel.canChooseDirectories = true
                    panel.canChooseFiles = false
                    panel.canCreateDirectories = true
                    if panel.runModal() == .OK, let url = panel.url {
                        path.wrappedValue = url.path
                        save()
                    }
                }
            }
        }
    }

    private func save() {
        guard let state = model.state, !state.live else { return }
        if lastSubmission == nil, state.configured, Self.normalized(settings) == Self.normalized(state.settings) {
            return
        }
        let values = [
            "profile": settings.soundcloud ?? "", "soundcloud_playlist": settings.soundcloud_playlist ?? "",
            "link_inbox": settings.link_inbox ?? "",
            "singles": settings.singles, "albums": settings.albums, "downloads": settings.downloads,
            "playlist": settings.playlist_prefix ?? "",
        ]
        guard values != lastSubmission || !state.settings_error.isEmpty || !model.error.isEmpty else { return }
        lastSubmission = values
        model.send("save_settings", values)
    }

    private func nonNil(_ key: WritableKeyPath<DiscoverySnapshot.Settings, String?>) -> Binding<String> {
        Binding(get: { settings[keyPath: key] ?? "" }, set: { settings[keyPath: key] = $0 })
    }
}

private struct SettingsPage: View {
    @Environment(SessionModel.self) private var model
    let groups: [String]
    var footer: String?

    var body: some View {
        Form {
            ForEach(groups, id: \.self) { group in
                Section {
                    ForEach(model.settings.filter { $0.group == group }) { SettingRow(setting: $0) }
                    ForEach(model.credentials.filter { $0.group == group }) { CredentialRow(credential: $0) }
                } header: {
                    Text(group)
                } footer: {
                    if group == groups.last, let footer {
                        Text(footer).foregroundStyle(.secondary)
                    }
                }
            }
        }
        .formStyle(.grouped)
    }
}

private struct SettingRow: View {
    @Environment(SessionModel.self) private var model
    let setting: Setting

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            control
            if let error = model.settingError, error.key == setting.id {
                Text(error.message).font(.caption).foregroundStyle(.red)
            } else if !setting.help.isEmpty {
                Text(setting.help).font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var control: some View {
        switch setting.kind {
        case .bool:
            Toggle(setting.label, isOn: Binding(get: { setting.value == "true" }, set: set))
        case .integer:
            SettingField(setting: setting) {
                Stepper(
                    "",
                    value: Binding(
                        get: { Double(setting.value) ?? setting.range.lowerBound },
                        set: { model.setSetting(setting.id, String(Int($0))) }),
                    in: setting.range
                )
                .labelsHidden()
            }
        case .path:
            SettingField(setting: setting) {
                Button("Choose…") { choose() }
            }
        case .number, .text, .list:
            SettingField(setting: setting) { EmptyView() }
        case .choice:
            Picker(
                setting.label,
                selection: Binding(
                    get: { setting.value },
                    set: { model.setSetting(setting.id, $0) })
            ) {
                ForEach(setting.choices, id: \.value) { Text($0.label).tag($0.value) }
                // A value written into the file by hand, such as a profile.
                if !setting.choices.contains(where: { $0.value == setting.value }) {
                    Text(setting.value).tag(setting.value)
                }
            }
        }
    }

    private func set(_ on: Bool) {
        if on, setting.id == "import.insert_content_rows", !confirmImporting() { return }
        model.setSetting(setting.id, on ? "true" : "false")
    }

    private func choose() {
        let panel = NSOpenPanel()
        let folder = setting.id.hasSuffix("_dir")
        panel.canChooseDirectories = folder
        panel.canChooseFiles = !folder
        panel.canCreateDirectories = folder
        if panel.runModal() == .OK, let url = panel.url {
            model.setSetting(setting.id, url.path)
        }
    }
}

/// Write-only for a secret: the field starts empty, and what is typed is sent
/// once and dropped.
private struct CredentialRow: View {
    @Environment(SessionModel.self) private var model
    let credential: CredentialSetting
    @State private var draft = ""
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            LabeledContent(credential.label) {
                HStack {
                    field
                        .labelsHidden()
                        .focused($focused)
                        .onSubmit(save)
                    if credential.secret, credential.set, !credential.overridden {
                        Button("Clear") { model.setCredential(credential.id, "") }
                    }
                }
            }
            if let error = model.settingError, error.key == credential.id {
                Text(error.message).font(.caption).foregroundStyle(.red)
            } else if credential.id == "bandcamp.cart_client_id" && !credential.set {
                Text("cart_client_id cookie from the same browser profile as your identity cookie.")
                    .font(.caption).foregroundStyle(.secondary)
            } else if !credential.note.isEmpty {
                Text(credential.note).font(.caption)
                    .foregroundStyle(credential.overridden ? AnyShapeStyle(.orange) : AnyShapeStyle(.secondary))
            }
        }
        .onAppear { if !credential.secret { draft = credential.value } }
        .onChange(of: credential.value) { _, value in
            if !credential.secret, !focused { draft = value }
        }
        .onChange(of: focused) { _, now in
            if !now, !credential.secret || credential.id == "bandcamp.cart_client_id" { save() }
        }
    }

    @ViewBuilder private var field: some View {
        if credential.secret {
            SecureField(
                credential.label, text: $draft,
                prompt: Text(credential.set ? "Saved" : "Not set"))
        } else {
            TextField(credential.label, text: $draft, prompt: Text("Not set"))
        }
    }

    private func save() {
        if credential.secret {
            // Empty means nothing typed here; Clear removes a saved one.
            guard !draft.isEmpty else { return }
            model.setCredential(credential.id, draft)
            draft = ""
        } else if draft != credential.value {
            model.setCredential(credential.id, draft)
        }
    }
}

/// Writes rows into a database rekordbox owns, so turning it on is asked.
@MainActor
private func confirmImporting() -> Bool {
    let alert = NSAlert()
    alert.alertStyle = .warning
    alert.messageText = "Import downloads into rekordbox?"
    alert.informativeText =
        "Adds downloads to master.db after a backup while rekordbox is closed. Each import requires confirmation."
    alert.addButton(withTitle: "Cancel")
    alert.addButton(withTitle: "Turn On")
    return alert.runModal() == .alertSecondButtonReturn
}

/// A text field that saves on Return or on leaving it, and follows the file
/// while it isn't being edited.
private struct SettingField<Accessory: View>: View {
    @Environment(SessionModel.self) private var model
    let setting: Setting
    @ViewBuilder var accessory: Accessory
    @State private var draft = ""
    @FocusState private var focused: Bool

    var body: some View {
        LabeledContent(setting.label) {
            HStack {
                TextField(setting.label, text: $draft, prompt: Text(prompt))
                    .labelsHidden()
                    .multilineTextAlignment(numeric ? .trailing : .leading)
                    .frame(maxWidth: numeric ? 80 : .infinity)
                    .focused($focused)
                    .onSubmit(commit)
                accessory
            }
        }
        .onAppear { draft = setting.value }
        .onChange(of: setting.value) { _, value in
            if !focused { draft = value }
        }
        .onChange(of: focused) { _, now in
            if !now { commit() }
        }
    }

    private var numeric: Bool {
        setting.kind == .integer || setting.kind == .number
    }

    private var prompt: String {
        switch setting.kind {
        case .list: "comma-separated"
        case .path, .text: "not set"
        default: ""
        }
    }

    private func commit() {
        if draft != setting.value { model.setSetting(setting.id, draft) }
    }
}
