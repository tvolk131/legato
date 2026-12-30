import Foundation
import SwiftUI
import Synchronization
import Testing
@testable import Legato

/// Exercise the real command queue and JSON decoder with a recording transport.
/// No engine, sharing, device enumeration or filesystem export.
@Suite(.serialized) @MainActor struct LivePanelTests {
    @Test func testMenuReopensAtItsLoadedHeightBeforeRefreshReturns() async {
        _ = NSApplication.shared
        let model = AppModel(bridge: Bridge { _ in Data(#"{"ok":true}"#.utf8) })
        model.state.ready = true
        model.menuVisible = true
        let loaded = AudioPanel(selected: nil, outputs: [
            .init(id: "mac", name: "MacBook Pro · MacBook Pro Speakers", remote: false, available: true),
            .init(id: "pc", name: "Windows desktop · System output", remote: true, available: true)
        ], sources: [], status: "Audio is off.")
        model.audio = loaded
        let height = NSHostingView(rootView: QuickControls(model: model)).fittingSize.height
        model.menuVisible = false
        model.menuVisible = true
        // No await until after SwiftUI has measured the first frame.
        #expect(model.audio == loaded)
        let reopened = NSHostingView(rootView: QuickControls(model: model)).fittingSize.height
        #expect(reopened == height)
        await model.shutdown()
    }

    @Test func testOutputChangesRefreshOnceWithBothPickersClosed() async throws {
        let sent = Mutex<[String]>([])
        let model = AppModel(bridge: Bridge { json in
            #expect(!Thread.isMainThread)
            sent.withLock { $0.append(json) }
            return Data(#"{"ok":true}"#.utf8)
        })
        model.state.ready = true
        model.outputsChanged()
        model.outputsChanged()
        for _ in 0..<100 {
            if sent.withLock({ !$0.isEmpty }) { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        model.outputsChanged() // Shutdown should cancel this last notification.
        await model.shutdown()
        let commands = try sent.withLock { $0 }.map {
            try JSONDecoder().decode(AudioRequest.self, from: Data($0.utf8)).command
        }
        #expect(commands == [["action": "refresh"]])
    }

    @Test func testPickerVisibilityAndOutputSelection() async throws {
        let sent = Mutex<[String]>([])
        let model = AppModel(bridge: Bridge { json in
            #expect(!Thread.isMainThread)
            sent.withLock { $0.append(json) }
            return Data(#"{"ok":true}"#.utf8)
        })
        model.state.ready = true
        model.page = .audio // Still hidden.
        model.mainVisible = true
        model.menuVisible = true // Each picker refreshes even with a shared watch.
        model.menuVisible = true
        let id = "peer: \"Office PC\""
        model.audio = AudioPanel(selected: nil, outputs: [
            .init(id: id, name: "Office PC · Speakers", remote: true, available: true),
            .init(id: "mac", name: "MacBook Pro · Speakers", remote: false, available: true),
            .init(id: "gone", name: "Headphones", remote: false, available: false)
        ], sources: [], status: "")
        model.mainVisible = false
        #expect(model.audio != nil)
        model.selectOutput("gone")
        model.selectOutput("unknown")
        model.selectOutput("mac")
        model.selectOutput(id)
        model.selectOutput(nil) // Clear the route before the watch acknowledges the selection.
        model.menuVisible = false
        #expect(model.audio?.outputs.first?.id == id)
        await model.shutdown()
        let commands = try sent.withLock { $0 }.map { json -> [String: String] in
            let object = try JSONDecoder().decode(AudioRequest.self, from: Data(json.utf8))
            #expect(object.action == "audio")
            return object.command
        }
        #expect(commands == [
            ["action": "refresh"], ["action": "refresh"],
            ["action": "select", "id": "mac"],
            ["action": "select", "id": id], ["action": "off"]
        ])
        #expect(model.audioError == nil)
    }

    @Test func testSaveDiagnosticsReturnsPathAndPreventsDoubleSubmit() async {
        let count = Mutex(0)
        let model = AppModel(bridge: Bridge { json in
            #expect(json == #"{"action":"save_diagnostics"}"#)
            count.withLock { $0 += 1 }
            return Data(#"{"ok":true,"path":"/tmp/Legato Report.json"}"#.utf8)
        })
        model.saveDiagnostics()
        model.saveDiagnostics()
        #expect(model.savingDiagnostics)
        await model.shutdown()
        #expect(count.withLock { $0 } == 1)
        #expect(model.savedDiagnostics == "/tmp/Legato Report.json")
        #expect(!model.savingDiagnostics && model.diagnosticsError == nil)
    }

    @Test func testFailedExportClearsPreviousPath() async {
        let model = AppModel(bridge: Bridge { _ in
            Data(#"{"ok":false,"error":"Disk full"}"#.utf8)
        })
        model.savedDiagnostics = "/tmp/old.json"
        model.saveDiagnostics()
        await model.shutdown()
        #expect(model.savedDiagnostics == nil)
        #expect(!model.savingDiagnostics && model.diagnosticsError == "Disk full")
    }

    private struct AudioRequest: Decodable {
        let action: String
        let command: [String: String]
    }
}
