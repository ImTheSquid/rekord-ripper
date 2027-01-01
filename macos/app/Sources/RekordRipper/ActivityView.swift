import SwiftUI

/// The toolbar's window onto background work: a ring while anything runs, and
/// a badge for confirmations nobody has looked at.
struct ActivityButton: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        @Bindable var model = model
        Button {
            model.activityShown.toggle()
        } label: {
            ZStack(alignment: .topTrailing) {
                if model.busy {
                    ProgressView().controlSize(.small).frame(width: 18, height: 18)
                } else {
                    Image(systemName: "tray.full")
                }
                if !model.waiting.isEmpty
                    || (model.coverReview != nil && !model.coverReviewPresented)
                    || model.discovery.hasError
                {
                    Circle().fill(.red).frame(width: 8, height: 8).offset(x: 3, y: -3)
                }
            }
        }
        .help("Activity")
        .accessibilityLabel("Activity")
        .popover(isPresented: $model.activityShown, arrowEdge: .bottom) {
            ActivityView().environment(model)
        }
    }
}

struct ActivityView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let discovery = model.discovery.state, discovery.configured {
                    group("Discovery") {
                        Text(discovery.downloads).font(.callout)
                        if !model.discovery.error.isEmpty {
                            Text(model.discovery.error).font(.callout).foregroundStyle(.red)
                                .textSelection(.enabled)
                        } else if let err = discovery.error {
                            Text(err.message).font(.callout).foregroundStyle(.red)
                                .textSelection(.enabled)
                        } else if !discovery.status.isEmpty {
                            Text(discovery.status).font(.callout)
                        }
                        if let libErr = discovery.library_error, !libErr.isEmpty {
                            Text(libErr).font(.callout).foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        } else if !discovery.library_status.isEmpty {
                            Text(discovery.library_status).foregroundStyle(.secondary)
                        }
                        if let issues = discovery.sync_issues, !issues.isEmpty {
                            DisclosureGroup("Sync history (\(issues.count))") {
                                ForEach(Array(issues.enumerated()), id: \.offset) { _, message in
                                    Text(message).font(.caption).foregroundStyle(.secondary)
                                        .textSelection(.enabled)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .padding(.vertical, 4)
                                }
                            }
                        }
                        if !discovery.cart_status.isEmpty {
                            Text("Bandcamp · \(discovery.cart_status)").font(.callout)
                        }
                        HStack {
                            Button("Open Discovery") {
                                model.scope = .discovery
                                model.activityShown = false
                            }
                            Link(destination: URL(string: "https://bandcamp.com/cart")!) {
                                Label("View Cart", systemImage: "cart")
                            }
                            .buttonStyle(.bordered)
                            if discovery.cart_busy {
                                Spacer()
                                Button("Stop") { model.discovery.send("stop_cart") }
                                    .help("Stop adding releases to Bandcamp")
                            }
                        }
                        .controlSize(.small)
                    }
                }
                let waitingCover = model.coverReview != nil && !model.coverReviewPresented
                if !model.waiting.isEmpty || waitingCover {
                    group("Needs Review") {
                        ForEach(model.waiting) { c in
                            HStack {
                                Label(c.waitingLabel, systemImage: "exclamationmark.bubble")
                                Spacer()
                                Button("Review…") { model.present(c.kind) }
                            }
                        }
                        if waitingCover {
                            HStack {
                                Label("Review cover art", systemImage: "photo.on.rectangle.angled")
                                Spacer()
                                Button("Review…") {
                                    model.coverReviewPresented = true
                                    model.activityShown = false
                                }
                            }
                        }
                    }
                }
                if model.coverStatus.busy {
                    group(model.coverStatus.kind == "applying" ? "Downloading Cover Art" : "Searching Cover Art") {
                        if model.coverStatus.total > 1 {
                            ProgressView(
                                value: Double(model.coverStatus.done),
                                total: Double(model.coverStatus.total)
                            ) {
                                Text(model.coverStatus.text).lineLimit(1)
                            }
                        } else {
                            Label {
                                Text(model.coverStatus.text).lineLimit(1)
                            } icon: {
                                ProgressView().controlSize(.small)
                            }
                        }
                    }
                }
                if model.analyze.busy {
                    group(model.analyze.kind == .downloading ? "PhaseIt Model" : "Analyzing Beat Grids") {
                        if model.analyze.total > 0 {
                            ProgressView(value: Double(model.analyze.done), total: Double(model.analyze.total)) {
                                Text(model.analyze.text).lineLimit(1)
                            }
                        } else {
                            Label {
                                Text(model.analyze.text).lineLimit(1)
                            } icon: {
                                ProgressView().controlSize(.small)
                            }
                        }
                    }
                }
                if model.shop.busy {
                    group("Searching") {
                        if model.shop.total > 1 {
                            ProgressView(value: Double(model.shop.done), total: Double(model.shop.total)) {
                                Text(model.shop.text).lineLimit(1)
                            }
                        } else {
                            Label {
                                Text(model.shop.text).lineLimit(1)
                            } icon: {
                                ProgressView().controlSize(.small)
                            }
                        }
                    }
                }
                if !model.downloads.isEmpty {
                    group("Downloading") {
                        ForEach(model.downloads) { DownloadRow(download: $0) }
                    }
                }
                if !model.entries.isEmpty {
                    group("Downloads") {
                        ForEach(model.entries) { e in
                            VStack(alignment: .leading, spacing: 0) {
                                Text(e.title.isEmpty ? e.fileName : e.title).font(.caption.weight(.medium))
                                EntryRow(entry: e)
                            }
                        }
                        HStack {
                            Button("Import") { model.importDownloads() }
                            Button("Check") { model.checkDownloads() }
                            Spacer()
                            Button("Clear…", role: .destructive) { model.clearQueue() }
                        }
                        .controlSize(.small)
                    }
                }
                group("Recent") {
                    if model.notices.isEmpty {
                        Text("No recent activity").foregroundStyle(.secondary)
                    }
                    ForEach(model.notices.reversed()) { n in
                        NoticeRow(notice: n)
                    }
                }
            }
            .padding()
        }
        .frame(width: 400, height: 480)
        .onDisappear { resetStuckTextCursor() }
    }

    private func group(_ title: String, @ViewBuilder _ content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
            content()
        }
    }
}

struct NoticeRow: View {
    @Environment(SessionModel.self) private var model
    let notice: Notice
    var selectable: Bool = true
    var showCopyButton: Bool = false
    @State private var copied = false

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: notice.level.symbol).foregroundStyle(notice.level.tone.color)
            if selectable {
                Text(notice.text).font(.callout).textSelection(.enabled)
            } else {
                Text(notice.text).font(.callout)
            }
            Spacer(minLength: 4)
            if showCopyButton {
                Button {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(notice.text, forType: .string)
                    copied = true
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .foregroundStyle(copied ? .green : .secondary)
                .help("Copy message")
            }
            if let title = model.stepTitle(notice) {
                Button(title) { model.perform(notice) }.controlSize(.small)
            }
        }
        .contextMenu {
            Button("Copy Message") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(notice.text, forType: .string)
            }
        }
    }
}

struct DownloadRow: View {
    let download: Download

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            VStack(alignment: .leading, spacing: 0) {
                Label {
                    Text(download.what).lineLimit(1).help(download.what)
                } icon: {
                    switch download.stage {
                    case .waiting: Image(systemName: "clock").foregroundStyle(.secondary)
                    case .running, .cancelling: ProgressView().controlSize(.small)
                    }
                }
                if let detail {
                    Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            CancelDownloadButton(itemRef: download.itemRef)
                .disabled(download.stage == .cancelling)
        }
    }

    private var detail: String? {
        switch download.stage {
        case .waiting: "Waiting"
        case .cancelling: "Cancelling…"
        case .running: download.note.isEmpty ? nil : download.note
        }
    }
}

struct CancelDownloadButton: View {
    @Environment(SessionModel.self) private var model
    let itemRef: String

    var body: some View {
        Button {
            model.cancelDownload(itemRef)
        } label: {
            Image(systemName: "xmark.circle.fill")
        }
        .buttonStyle(.borderless)
        .foregroundStyle(.secondary)
        .help("Cancel download")
    }
}

/// The latest notice, briefly, with its step as a button.
///
/// Uses a Copy button + context menu rather than `.textSelection(.enabled)`
/// because dismissing a SwiftUI selectable text overlay while hovered traps
/// macOS AppKit in `NSCursor.iBeam`. Full selectable history remains in Activity.
struct ToastView: View {
    @Environment(SessionModel.self) private var model

    var body: some View {
        ZStack {
            if let toast = model.toast {
                NoticeRow(
                    notice: toast,
                    selectable: false,
                    showCopyButton: toast.level == .error || toast.level == .warn
                )
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .frame(maxWidth: 560)
                .background(.regularMaterial, in: .rect(cornerRadius: 10))
                .shadow(radius: 6, y: 2)
                .padding(.bottom, 16)
                .transition(.move(edge: .bottom).combined(with: .opacity))
                .id(toast.id)
                .onHover { model.setToastHovered($0) }
                .onDisappear {
                    model.setToastHovered(false)
                    resetStuckTextCursor()
                }
            }
        }
        .animation(.easeOut(duration: 0.2), value: model.toast?.id)
    }
}

/// Clears any orphaned I-beam cursor left behind when a SwiftUI `.textSelection`
/// popover or overlay disappears while hovered or focused.
@MainActor
private func resetStuckTextCursor() {
    for window in NSApp.windows {
        if let text = window.firstResponder as? NSText, text.window == nil {
            window.makeFirstResponder(nil)
        }
        window.resetCursorRects()
    }
    NSCursor.arrow.set()
}
