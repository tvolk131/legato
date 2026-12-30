import AppKit
import Foundation
import LegatoBridge
import Observation

// The JSON contract with `crates/legato-swift-bridge`. Rust writes a sample of it to
// Tests/LegatoTests/Fixtures/snapshot.json, which the tests decode.

struct DeskRect: Decodable, Equatable {
    var x: Double, y: Double, width: Double, height: Double
    var cg: CGRect { CGRect(x: x, y: y, width: width, height: height) }
}

struct Device: Decodable, Identifiable, Equatable {
    var id: String
    var name: String
    /// "macOS" or "Windows", when known.
    var os: String?
    var connected = false
    /// How it's connected, e.g. "direct · 2 ms".
    var path: String?
    /// Actionable reason this device couldn't connect, when disconnected.
    var issue: String?
    /// Input is flowing between this Mac and the device.
    var active = false
}

struct Pairing: Decodable, Identifiable, Equatable {
    enum Stage: String, Decodable { case connecting, confirm, waiting }
    var id: String
    var name: String
    var code: String
    var incoming: Bool
    var stage: Stage
}

struct Notice: Decodable, Equatable {
    var id: UInt64
    var text: String
}

struct Reveal: Decodable, Equatable {
    var sequence: UInt64
    var paths: [String]
}

struct ArrangedPeer: Decodable, Identifiable, Equatable {
    var id: String
    var name: String
    var placed: Bool
    var displays: [DeskRect]
    var primary: Int?
    var bounds: CGRect { displays.reduce(CGRect.null) { $0.union($1.cg) } }
}

struct Arrangement: Decodable, Equatable {
    var local: [DeskRect] = []
    var localPrimary: Int?
    var peers: [ArrangedPeer] = []
    var problems: [String] = []
}

enum KeyMappingTarget: String, CaseIterable, Identifiable, Decodable {
    case windows = "windows"
    case mac = "mac"

    var id: Self { self }
    var title: String { self == .windows ? "On Windows PCs" : "On Macs" }
    var place: String { self == .windows ? "on Windows PCs" : "on Macs" }
}

struct KeyMapping: Decodable, Identifiable, Equatable {
    var target: KeyMappingTarget
    var from: String
    var fromLabel: String
    var to: String
    var toLabel: String

    var id: String { "\(target.rawValue):\(from):\(to)" }
}

struct KeyOption: Decodable, Identifiable, Equatable, Hashable {
    var code: String
    var label: String

    var id: String { code }
}

struct KeyTargets: Decodable, Equatable {
    var mac: [KeyOption] = []
    var windows: [KeyOption] = []

    func options(for target: KeyMappingTarget) -> [KeyOption] {
        target == .mac ? mac : windows
    }

    static let current: KeyTargets = {
        guard let data = takeBridgeJSON(legato_key_targets()),
              let decoded = try? JSONDecoder().decode(KeyTargets.self, from: data)
        else { return KeyTargets() }
        return decoded
    }()

    static func macKey(for keyCode: UInt16) -> KeyOption? {
        guard let data = takeBridgeJSON(legato_mac_key(keyCode)) else { return nil }
        return try? JSONDecoder().decode(KeyOption?.self, from: data)
    }
}

private func takeBridgeJSON(_ pointer: UnsafeMutablePointer<CChar>?) -> Data? {
    guard let pointer else { return nil }
    defer { legato_free(pointer) }
    return Data(bytes: pointer, count: strlen(pointer))
}

struct Preferences: Decodable, Equatable {
    var clipboard = true
    /// Swap Command and Control when this Mac's keyboard drives Windows.
    var remap = true
    var invertWheel = false
    var pushDistance = 30.0
    /// The controlling device's full ID, if only one device may control.
    var controller: String?
    /// This Mac keyboard's own key mappings.
    var keyMappings: [KeyMapping] = []
}

struct Snapshot: Decodable, Equatable {
    var ready = false
    /// Why the engine isn't running.
    var error: String?
    var version = ""
    var id = ""
    var name = ""
    var stateDir = ""
    var sharing = false
    var settings = Preferences()
    var paired: [Device] = []
    var nearby: [Device] = []
    var pairing: Pairing?
    var notice: Notice?
    var failures: [String] = []
    var reveal: Reveal?
    var arrangement = Arrangement()

    private static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    static func decode(_ data: Data) throws -> Snapshot {
        try decoder.decode(Snapshot.self, from: data)
    }
}

enum Page: String, CaseIterable, Identifiable {
    case devices = "Devices", arrangement = "Arrangement"
    case audio = "Audio", diagnostics = "Diagnostics"
    var id: Self { self }
    var symbol: String {
        switch self {
        case .devices: "desktopcomputer"
        case .arrangement: "rectangle.3.group"
        case .audio: "speaker.wave.2"
        case .diagnostics: "waveform.path.ecg"
        }
    }
}

/// Owns calls into the Rust engine, off the main thread. Some calls block briefly
/// (starting, turning sharing off, quitting) while input is handed back.
actor Bridge {
    private let replyDecoder = JSONDecoder()
    private let send: @Sendable (String) throws -> Data

    init(send: @escaping @Sendable (String) throws -> Data = { json in
        try Bridge.take(json.withCString { legato_command($0) })
    }) {
        self.send = send
    }

    func start() -> Bool { legato_start() }

    func snapshot() throws -> Snapshot {
        try Snapshot.decode(Self.take(legato_snapshot()))
    }

    func audio() throws -> AudioPanel? {
        try replyDecoder.decode(AudioPanel?.self, from: Self.take(legato_audio_snapshot()))
    }

    func diagnostics() throws -> Dashboard? {
        try replyDecoder.decode(Dashboard?.self, from: Self.take(legato_diagnostics_snapshot()))
    }

    func command(_ json: String) throws -> String? {
        struct Reply: Decodable { var ok: Bool; var error: String?; var path: String? }
        let data = try send(json)
        let reply = try replyDecoder.decode(Reply.self, from: data)
        if !reply.ok { throw LegatoError(reply.error ?? "The operation failed.") }
        return reply.path
    }

    func shutdown() { legato_shutdown() }

    private static func take(_ pointer: UnsafeMutablePointer<CChar>?) throws -> Data {
        guard let data = takeBridgeJSON(pointer) else { throw LegatoError("Legato returned no data.") }
        return data
    }
}

struct LegatoError: LocalizedError {
    var errorDescription: String?
    init(_ message: String) { errorDescription = message }
}

/// Called by the engine whenever its state may have changed, from any thread: an engine
/// thread, or the bridge's while it starts. A closure written inside `AppModel` would be
/// main-actor isolated, and Swift stops the app when one is called on another thread, so
/// this is a `nonisolated` function. Rust coalesces calls until the next snapshot.
nonisolated func engineChanged() {
    Task { @MainActor in AppModel.observed?.refresh() }
}

nonisolated func audioChanged() {
    Task { @MainActor in await AppModel.observed?.readAudio() }
}

nonisolated func diagnosticsChanged() {
    Task { @MainActor in await AppModel.observed?.readDiagnostics() }
}

@MainActor @Observable final class AppModel {
    /// The model the engine's change callback refreshes.
    fileprivate static weak var observed: AppModel?

    var state = Snapshot()
    /// An error to show in an alert.
    var error: String?
    var starting = false
    /// The Add a Device sheet is open. Only then are other devices' pairing requests accepted.
    var discovering = false {
        didSet {
            if discovering != oldValue, state.ready { command("adding_device", ["open": discovering]) }
        }
    }
    var unpair: Device?
    var page = Page.devices {
        didSet { if page != oldValue { updatePanels(openingAudio: mainVisible && page == .audio) } }
    }
    var audio: AudioPanel?
    var audioError: String?
    var diagnostics: Dashboard?
    var diagnosticsError: String?
    var savedDiagnostics: String?
    var savingDiagnostics = false
    @ObservationIgnored var mainVisible = false {
        didSet { if mainVisible != oldValue { updatePanels(openingAudio: mainVisible && page == .audio) } }
    }
    @ObservationIgnored var menuVisible = false {
        didSet { if menuVisible != oldValue { updatePanels(openingAudio: menuVisible) } }
    }
    @ObservationIgnored private var watchingAudio = false
    @ObservationIgnored private var outputObserver: MacOutputObserver?
    @ObservationIgnored private var pendingOutputRefresh: Task<Void, Never>?
    @ObservationIgnored private var watchingDiagnostics = false
    @ObservationIgnored private var lastCommand: Task<Void, Never>?
    var loginEnabled = false
    /// Renders fixtures without starting the engine (screenshot tests).
    @ObservationIgnored var fixture = false
    /// Shows the main window; set by the scene, which owns `openWindow`.
    @ObservationIgnored var openMainWindow: (() -> Void)?
    @ObservationIgnored private let bridge: Bridge
    @ObservationIgnored private var refreshing = false
    @ObservationIgnored private var refreshAgain = false
    @ObservationIgnored private var stopped = false

    init(bridge: Bridge = Bridge()) { self.bridge = bridge }

    func start() async {
        guard !fixture, !starting, !state.ready else { return }
        Self.observed = self
        legato_set_observer(engineChanged)
        starting = true
        _ = await bridge.start()
        starting = false
        refresh()
    }

    /// Reads the engine's state once more, now or right after a read in progress.
    func refresh() {
        guard !fixture, !stopped else { return }
        if refreshing { refreshAgain = true; return }
        refreshing = true
        Task {
            do { apply(try await bridge.snapshot()) } catch { report(error) }
            refreshing = false
            if refreshAgain { refreshAgain = false; refresh() }
        }
    }

    private func apply(_ next: Snapshot) {
        guard next != state, !stopped else { return }
        let incoming = next.pairing != nil && next.pairing?.id != state.pairing?.id
        let reveal = next.reveal.flatMap { $0.sequence != state.reveal?.sequence ? $0 : nil }
        let readyChanged = next.ready != state.ready
        state = next
        if readyChanged {
            outputObserver = next.ready ? MacOutputObserver { [weak self] in self?.outputsChanged() } : nil
            updatePanels()
            // Warm the menu once at startup, even when launched hidden.
            if next.ready && !watchingAudio { audioCommand("refresh") }
        }
        if let reveal {
            NSWorkspace.shared.activateFileViewerSelecting(reveal.paths.map { URL(fileURLWithPath: $0) })
        }
        if incoming {
            discovering = false
            showMainWindow()
        }
    }

    // Bluetooth connections can change the device list and default in a
    // burst. Wait for them to settle, then enumerate on the bridge actor.
    func outputsChanged() {
        pendingOutputRefresh?.cancel()
        pendingOutputRefresh = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(100))
            guard !Task.isCancelled, let self, state.ready, !stopped else { return }
            audioCommand("refresh")
        }
    }

    // The observers only register a watch. All reads, device enumeration,
    // settings writes and diagnostic exports run on the bridge actor.
    private func updatePanels(openingAudio: Bool = false) {
        guard !fixture, !stopped else { return }
        let showAudio = state.ready && (menuVisible || (mainVisible && page == .audio))
        let showDiagnostics = state.ready && mainVisible && page == .diagnostics
        let refreshOutputs = showAudio && (openingAudio || !watchingAudio)
        if watchingAudio != showAudio {
            watchingAudio = showAudio
            legato_watch_audio(showAudio ? audioChanged : nil)
        }
        // Keep the last layout while hidden. Opening still refreshes devices.
        if !state.ready { audio = nil; audioError = nil }
        if refreshOutputs { audioCommand("refresh") }
        if watchingDiagnostics != showDiagnostics {
            watchingDiagnostics = showDiagnostics
            legato_watch_diagnostics(showDiagnostics ? diagnosticsChanged : nil)
            if !showDiagnostics { diagnostics = nil }
        }
    }

    fileprivate func readAudio() async {
        guard state.ready, !stopped else { return }
        do {
            if let next = try await bridge.audio(), state.ready, !stopped, next != audio { audio = next }
        } catch { audioError = error.localizedDescription }
    }

    fileprivate func readDiagnostics() async {
        guard watchingDiagnostics else { return }
        do {
            if let next = try await bridge.diagnostics(), watchingDiagnostics, next != diagnostics {
                diagnostics = next
            }
        } catch { diagnosticsError = error.localizedDescription }
    }

    func showMainWindow() {
        NSApp.setActivationPolicy(.regular)
        openMainWindow?()
        NSApp.activate()
    }

    func command(_ action: String, _ fields: [String: Any] = [:],
                 completion: ((Result<String?, Error>) -> Void)? = nil) {
        guard !fixture, !stopped else { return }
        var object = fields
        object["action"] = action
        // Preserve gesture order even when a slow device refresh is in flight.
        lastCommand = Task { [lastCommand] in
            await lastCommand?.value
            do {
                let json = String(decoding: try JSONSerialization.data(withJSONObject: object), as: UTF8.self)
                let path = try await bridge.command(json)
                completion?(.success(path))
            } catch {
                if let completion { completion(.failure(error)) } else { report(error) }
            }
        }
    }

    func audioCommand(_ action: String, _ fields: [String: Any] = [:]) {
        var request = fields
        request["action"] = action
        command("audio", ["command": request]) { result in
            switch result {
            case .success:
                self.audioError = nil
                // A refresh or a final selection can finish after the menu closes.
                if !self.watchingAudio { Task { await self.readAudio() } }
            case .failure(let error): self.audioError = error.localizedDescription
            }
        }
    }

    func selectOutput(_ id: String?) {
        // Off must always win, even before a pending selection's watch update.
        guard let id else { audioCommand("off"); return }
        guard audio?.outputs.contains(where: { $0.id == id && $0.available }) == true else { return }
        audioCommand("select", ["id": id])
    }

    func saveDiagnostics() {
        guard !savingDiagnostics, !fixture, !stopped else { return }
        savingDiagnostics = true
        savedDiagnostics = nil
        diagnosticsError = nil
        command("save_diagnostics") { result in
            self.savingDiagnostics = false
            switch result {
            case .success(let path?): self.savedDiagnostics = path
            case .success(nil): self.diagnosticsError = "Legato didn’t return a file path."
            case .failure(let error): self.diagnosticsError = error.localizedDescription
            }
        }
    }

    func setting(_ key: String, _ value: Any) { command("setting", ["key": key, "value": value]) }

    func addKeyMapping(target: KeyMappingTarget, from: String, to: String) {
        command("add_key_mapping", ["target": target.rawValue, "from": from, "to": to])
    }

    func removeKeyMapping(_ mapping: KeyMapping) {
        command("remove_key_mapping", ["target": mapping.target.rawValue, "from": mapping.from, "to": mapping.to])
    }

    func setSharing(_ on: Bool) { command("sharing", ["enabled": on]) }

    func send(to device: Device) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = true
        panel.prompt = "Send"
        panel.message = "Choose files or folders to send to \(device.name)."
        panel.begin { result in
            if result == .OK { self.send(panel.urls, to: device.id) }
        }
    }

    func send(_ urls: [URL], to id: String) {
        command("send_files", ["id": id, "paths": urls.filter(\.isFileURL).map(\.path)])
    }

    /// Where dropped files go: the device in use, else the first connected one.
    var dropTarget: Device? {
        state.paired.first { $0.active && $0.connected } ?? state.paired.first(where: \.connected)
    }

    func report(_ error: Error) {
        let text = error.localizedDescription
        if self.error != text { self.error = text }
    }

    /// Stops sharing and networking so input is back to normal before quitting.
    func shutdown() async {
        stopped = true
        outputObserver = nil
        pendingOutputRefresh?.cancel()
        guard !fixture else { return }
        Self.observed = nil
        watchingAudio = false
        watchingDiagnostics = false
        await lastCommand?.value
        await bridge.shutdown()
    }
}
