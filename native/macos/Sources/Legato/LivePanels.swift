import AppKit
import SwiftUI

struct AudioPanel: Decodable, Equatable {
    struct Speaker: Decodable, Identifiable, Equatable {
        let id: String
        let name: String
        let remote: Bool
        let available: Bool
    }

    struct Source: Decodable, Identifiable, Equatable {
        let id: String
        let name: String
        let local: Bool
        let selectable: Bool
        let enabled: Bool
        let volume: Int
        let muted: Bool
        let level: Int
        let active: Bool
    }

    let selected: String?
    let outputs: [Speaker]
    let sources: [Source]
    let status: String

    var output: Speaker? { outputs.first { $0.id == selected } }
    var hasEnabledPeerSource: Bool { sources.contains { !$0.local && $0.enabled } }
    var needsSourceSelection: Bool {
        guard let output, output.available, !output.remote else { return false }
        return !hasEnabledPeerSource && sources.contains { !$0.local && $0.selectable }
    }
}

struct Dashboard: Decodable, Equatable {
    struct Metric: Decodable, Equatable {
        let section: String
        let label: String
        let value: String
    }

    struct Group: Identifiable {
        let id: String
        var metrics: [Metric]
    }

    let metrics: [Metric]

    // Preserve the engine's order, including duplicate labels within a section.
    var groups: [Group] {
        var groups = [Group]()
        for metric in metrics {
            if let index = groups.firstIndex(where: { $0.id == metric.section }) {
                groups[index].metrics.append(metric)
            } else {
                groups.append(Group(id: metric.section, metrics: [metric]))
            }
        }
        return groups
    }
}

/// SwiftUI can retain a closed window's content. Stop requesting live data
/// when the window is closed, minimized, hidden, or completely covered.
struct WindowVisibility: NSViewRepresentable {
    var changed: (Bool) -> Void

    func makeNSView(context: Context) -> ObserverView {
        let view = ObserverView()
        view.changed = changed
        return view
    }

    func updateNSView(_ view: ObserverView, context: Context) {}

    final class ObserverView: NSView {
        var changed: ((Bool) -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self)
            if let window {
                NotificationCenter.default.addObserver(
                    self, selector: #selector(update), name: NSWindow.didChangeOcclusionStateNotification, object: window)
            }
            // AppKit can attach a view in the middle of a SwiftUI update.
            Task { @MainActor in update() }
        }

        @objc private func update() {
            changed?(window?.occlusionState.contains(.visible) == true)
        }
    }
}
