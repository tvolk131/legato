import SwiftUI

struct DiagnosticsView: View {
    var model: AppModel

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Label("Live metrics", systemImage: "waveform.path.ecg").font(.headline)
                        Spacer()
                        Button(model.savingDiagnostics ? "Saving…" : "Save last 30 seconds", systemImage: "square.and.arrow.down") {
                            model.saveDiagnostics()
                        }
                        .disabled(!model.state.ready || model.savingDiagnostics)
                    }
                    if let path = model.savedDiagnostics {
                        Label(path, systemImage: "checkmark.circle.fill")
                            .textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                        Button("Show in Finder") {
                            NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
                        }
                        .controlSize(.small)
                    }
                    if let error = model.diagnosticsError {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.red).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                    }
                }
                if let dashboard = model.diagnostics, !dashboard.metrics.isEmpty {
                    ForEach(dashboard.groups) { group in
                        VStack(alignment: .leading, spacing: 8) {
                            Text(group.id).font(.headline)
                            GroupBox {
                                VStack(spacing: 10) {
                                    ForEach(Array(group.metrics.enumerated()), id: \.offset) { index, metric in
                                        if index > 0 { Divider() }
                                        HStack(alignment: .firstTextBaseline, spacing: 16) {
                                            Text(metric.label).foregroundStyle(.secondary)
                                            Spacer(minLength: 0)
                                            Text(metric.value).monospacedDigit().multilineTextAlignment(.trailing)
                                                .textSelection(.enabled)
                                        }
                                        .fixedSize(horizontal: false, vertical: true)
                                    }
                                }
                                .padding(8)
                            }
                        }
                    }
                } else {
                    Text(model.state.ready ? "Waiting for measurements…" : "Diagnostics are unavailable until Legato starts.")
                        .foregroundStyle(.secondary)
                }
            }
            .padding(24).frame(maxWidth: 760, alignment: .leading).frame(maxWidth: .infinity)
        }
    }
}
