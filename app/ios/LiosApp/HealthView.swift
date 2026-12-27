import Charts
import SwiftUI
import UIKit

func healthFormatWeight(_ value: Double) -> String {
    let formatter = NumberFormatter()
    formatter.numberStyle = .decimal
    formatter.minimumFractionDigits = 1
    formatter.maximumFractionDigits = 2
    return formatter.string(from: NSNumber(value: value)) ?? String(format: "%.1f", value)
}

struct HealthView: View {
    @ObservedObject var model: HealthModel
    @State private var clock = Date()

    var body: some View {
        NavigationStack {
            List {
                if let errorText = model.errorText {
                    Section {
                        Label {
                            Text("Could not refresh: \(errorText)")
                        } icon: {
                            Image(systemName: "exclamationmark.triangle.fill")
                        }
                        .foregroundStyle(.orange)
                    }
                }

                if model.response?.status != "disabled" {
                    accessSection
                }

                if let response = model.response {
                    if response.status == "disabled" {
                        Section {
                            Text("Apple Health is turned off under Settings → Connectors.")
                                .foregroundStyle(.secondary)
                        }
                    } else {
                        serverSections(response)
                    }
                } else if model.isLoading {
                    Section {
                        HStack {
                            ProgressView()
                            Text("Loading…")
                                .foregroundStyle(.secondary)
                        }
                    }
                } else if model.errorText == nil {
                    Section {
                        Text("No health data yet. Set the server URL and token in Settings, then pull to refresh.")
                            .foregroundStyle(.secondary)
                    }
                }

                if model.response != nil && model.response?.status != "disabled" {
                    uploadSection
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .refreshable {
                await model.syncAndLoad()
            }
            .task {
                await model.syncAndLoad()
            }
            .onReceive(Timer.publish(every: 15, on: .main, in: .common).autoconnect()) { _ in
                clock = Date()
            }
        }
    }

    @ViewBuilder
    private var accessSection: some View {
        switch model.access {
        case .checking, .available:
            EmptyView()
        case .unavailable:
            Section {
                Label("Apple Health is not available on this device.", systemImage: "heart.slash")
                    .foregroundStyle(.secondary)
            }
        case .notAnswered:
            Section {
                Label(
                    "The Apple Health request was closed before it was answered.",
                    systemImage: "heart.text.square"
                )
                .foregroundStyle(.orange)
                Button("Ask again") {
                    Task { await model.syncAndLoad() }
                }
            }
        case .denied:
            Section {
                Label(
                    "Apple Health access is denied. Allow Lios to read weight, steps and sleep in Settings.",
                    systemImage: "heart.slash.fill"
                )
                .foregroundStyle(.orange)
                Button("Open Settings") {
                    openSettings()
                }
            }
        case .noData:
            if model.response?.sleep == nil && model.response?.steps == nil && model.response?.latest == nil {
            Section {
                Label(
                    "No weight data read from Apple Health. Access may be denied or no weight is recorded in Health.",
                    systemImage: "heart.text.square"
                )
                .foregroundStyle(.orange)
                Button("Open Settings") {
                    openSettings()
                }
            } footer: {
                Text("Lios reads body weight, steps and sleep from Apple Health. Grant read access under Settings → Health → Data Access & Devices → Lios.")
            }
            }
        case .failed(let message):
            Section {
                Label("Apple Health error: \(message)", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
            }
        }
    }

    @ViewBuilder
    private var uploadSection: some View {
        if model.isUploading {
            Section {
                HStack(spacing: 8) {
                    ProgressView()
                    Text("Uploading from Apple Health…")
                        .foregroundStyle(.secondary)
                }
            }
        } else if let error = model.uploadErrorText ?? model.activityErrorText {
            Section {
                Label("Upload failed: \(error)", systemImage: "arrow.up.circle.badge.exclamationmark")
                    .foregroundStyle(.orange)
            }
        }
    }

    @ViewBuilder
    private func serverSections(_ response: HealthResponse) -> some View {
        let status = model.effectiveStatus(response, at: clock)
        let empty = response.latest == nil && response.sleep == nil && response.steps == nil
        if empty {
            Section {
                Text("Nothing has been uploaded from Apple Health yet. Keep Lios open with the server reachable.")
                    .foregroundStyle(.secondary)
            }
        } else {
            HeadlineSection(response: response, status: status)
            if let sleep = response.sleep {
                SleepSection(sleep: sleep)
            }
            if let steps = response.steps {
                StepsSection(steps: steps)
            }
            if let latest = response.latest {
                WeightSection(latest: latest, trend: response.weightTrend, points: response.trend)
            }
        }
    }

    private func openSettings() {
        if let url = URL(string: UIApplication.openSettingsURLString) {
            UIApplication.shared.open(url)
        }
    }
}
