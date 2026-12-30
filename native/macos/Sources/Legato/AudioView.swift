import SwiftUI

struct AudioSharingNotice: View {
    var body: some View {
        Text("With Sharing on, paired computers can start mirroring each other’s system audio, including calls and alerts. Playback continues at the source. Microphones aren’t shared.")
            .font(.callout).foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }
}

struct AudioView: View {
    var model: AppModel

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                GroupBox {
                    VStack(alignment: .leading, spacing: 10) {
                        OutputPicker(model: model)
                        if let panel = model.audio {
                            Divider()
                            Text(panel.output?.remote == true
                                ? "“Mirror to” sends this Mac’s audio to the other computer’s selected output, or its default if none is selected. Legato saves changes automatically."
                                : "“Follow Mac output” switches with macOS, including back to speakers when headphones disconnect. Choose a named device to stay on it. Legato saves changes automatically.")
                                .font(.callout).foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    .padding(8)
                }
                if let panel = model.audio, panel.selected != nil {
                    sources(panel)
                }
            }
            .padding(24).frame(maxWidth: 760, alignment: .leading).frame(maxWidth: .infinity)
        }
    }

    private func sources(_ panel: AudioPanel) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            let sending = panel.output?.remote == true
            Text(sending ? "Sending from" : "Sources").font(.headline)
            if sending {
                Text("Volume and mute affect only the mirrored audio.").foregroundStyle(.secondary)
            } else if panel.sources.allSatisfy(\.local) {
                Text("Pair a computer in Devices to hear its audio here.").foregroundStyle(.secondary)
            }
            if !panel.sources.isEmpty {
                let hasPeerSource = panel.hasEnabledPeerSource
                GroupBox {
                    VStack(spacing: 14) {
                        ForEach(panel.sources) { source in
                            if source.id != panel.sources.first?.id { Divider() }
                            SourceRow(model: model, source: source, hasPeerSource: hasPeerSource)
                        }
                    }
                    .padding(8)
                }
            }
        }
    }
}

/// The full list is visible on opening either Audio or the menu bar popover.
/// A disconnected output stays visible until the user selects another one.
struct OutputPicker: View {
    var model: AppModel

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label("Audio output", systemImage: "speaker.wave.2").font(.headline)
                Spacer()
                Button("Refresh", systemImage: "arrow.clockwise") { model.audioCommand("refresh") }
                    .controlSize(.small)
                    .disabled(!model.state.ready)
            }
            if let panel = model.audio {
                Text("Paired computers can mirror system audio, including calls. Sound still plays at the source.")
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if panel.selected == nil, panel.outputs.contains(where: { !$0.remote && $0.available }) {
                    let peers = panel.outputs.filter(\.remote)
                    if !peers.isEmpty {
                        Text(peers.count == 1
                            ? "Choose a speaker here to hear your paired computer."
                            : "Choose a speaker here, then pick sources in Audio.")
                            .font(.callout).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                VStack(alignment: .leading, spacing: 4) {
                    choice(nil, selected: panel.selected == nil)
                    ForEach(panel.outputs) { output in
                        choice(output, selected: output.id == panel.selected)
                    }
                }
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Audio output")
                let canRetry = panel.selected != nil && (panel.output?.available != true ||
                    panel.sources.contains { $0.enabled && !$0.active } || model.audioError != nil)
                if !panel.status.isEmpty || canRetry {
                    HStack {
                        Text(panel.status).font(.callout).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        Spacer()
                        if canRetry {
                            Button("Retry") { model.audioCommand("retry") }.controlSize(.small)
                        }
                    }
                }
            } else if model.audioError == nil {
                Text(model.state.ready ? "Loading audio outputs…" : "Audio is unavailable until Legato starts.")
                    .foregroundStyle(.secondary)
            }
            if let error = model.audioError {
                Label(error, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    // Separate buttons keep unavailable choices dimmed and outside the focus order.
    private func choice(_ speaker: AudioPanel.Speaker?, selected: Bool) -> some View {
        let available = speaker?.available ?? true
        let title = speaker.map { $0.remote ? "Mirror to \($0.name)" : $0.name } ?? "Off"
        return Button {
            model.selectOutput(speaker?.id)
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                    .foregroundStyle(selected ? Color.accentColor : .secondary)
                    .accessibilityHidden(true)
                Text(available ? title : "\(title) (unavailable)")
                    .multilineTextAlignment(.leading).fixedSize(horizontal: false, vertical: true)
                if speaker == nil {
                    Text("Clears the saved setup").font(.callout).foregroundStyle(.secondary)
                }
                Spacer(minLength: 0)
            }
            .padding(.vertical, 2)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!available)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct SourceRow: View {
    var model: AppModel
    var source: AudioPanel.Source
    var hasPeerSource: Bool
    @State private var draft: Double?
    @State private var editing = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Image(systemName: source.local ? "laptopcomputer" : "desktopcomputer")
                    .foregroundStyle(.secondary)
                Text(source.local && source.selectable ? "Mirror this Mac" : source.name).fontWeight(.medium)
                Spacer()
                if source.enabled {
                    Text(source.muted ? "Muted" : source.active ? "Active" : "Waiting")
                        .font(.callout).foregroundStyle(.secondary)
                }
                if source.selectable {
                    Toggle(source.local ? "Mirror this Mac" : "Play audio from \(source.name)", isOn: Binding(
                        get: { source.enabled },
                        set: { model.audioCommand("enable", ["id": source.id, "enabled": $0]) }
                    ))
                    .labelsHidden().toggleStyle(.switch).controlSize(.small)
                    .disabled(source.local && !hasPeerSource && !source.enabled)
                }
            }
            if source.local && source.selectable {
                Text(hasPeerSource
                    ? "Leave this off if apps already play on this output, or you’ll hear them twice."
                    : "Choose a paired source first. Then you can add this Mac’s audio to the mix.")
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if source.enabled {
                HStack(spacing: 10) {
                    let action = source.muted ? "Unmute" : "Mute"
                    Button(action, systemImage: source.muted ? "speaker.slash.fill" : "speaker.wave.2.fill") {
                        model.audioCommand("mute", ["id": source.id, "muted": !source.muted])
                    }
                    .labelStyle(.iconOnly).buttonStyle(.borderless)
                    .accessibilityLabel("\(action) \(source.name)").help("\(action) \(source.name)")
                    .frame(width: 24)
                    Slider(value: Binding(get: { volume }, set: { value in
                        if editing { draft = value } else { commit(value) }
                    }), in: 0...100) { dragging in
                        editing = dragging
                        if !dragging, let draft {
                            commit(draft)
                            self.draft = nil
                        }
                    }
                    .accessibilityLabel("Volume for \(source.name)")
                    Text("\(Int(volume.rounded()))%").monospacedDigit().frame(width: 42, alignment: .trailing)
                }
                HStack(spacing: 10) {
                    Image(systemName: "waveform").foregroundStyle(.secondary)
                        .frame(width: 24).accessibilityHidden(true)
                    LevelMeter(level: source.level)
                        .frame(height: 7)
                        .accessibilityLabel("Audio level for \(source.name)")
                        .accessibilityValue("\(source.level)%")
                }
            }
        }
    }

    private var volume: Double { draft ?? Double(source.volume) }

    private func commit(_ value: Double) {
        let volume = Int(value.rounded())
        if volume != source.volume {
            model.audioCommand("volume", ["id": source.id, "volume": volume])
        }
    }
}

private struct LevelMeter: NSViewRepresentable {
    let level: Int

    func makeNSView(context: Context) -> NSLevelIndicator {
        let meter = NSLevelIndicator()
        meter.levelIndicatorStyle = .continuousCapacity
        meter.maxValue = 100
        meter.warningValue = 85
        meter.criticalValue = 98
        return meter
    }

    func updateNSView(_ meter: NSLevelIndicator, context: Context) {
        meter.integerValue = level
    }
}
