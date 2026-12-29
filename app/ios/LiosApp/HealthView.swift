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
    @AppStorage(HealthVisibility.weightKey) private var showWeight = true
    @AppStorage(HealthVisibility.sleepKey) private var showSleep = true
    @AppStorage(HealthVisibility.stepsKey) private var showSteps = true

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
            if showWeight && model.response?.sleep == nil && model.response?.steps == nil && model.response?.latest == nil {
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
        let sleep = showSleep ? response.sleep : nil
        let steps = (showSteps ? response.steps : nil).flatMap { summary -> StepsSummary? in
            (summary.today != nil || !summary.todayCurve.isEmpty || !summary.usualCurve.isEmpty)
                ? summary : nil
        }
        let latest = showWeight ? response.latest : nil
        let nothingUploaded = response.latest == nil && response.sleep == nil && response.steps == nil
        if !showWeight && !showSleep && !showSteps {
            hint("Everything on this tab is hidden. Turn sections on under Settings → Connectors → Apple Health (gear on Daily).")
        } else if nothingUploaded {
            hint("Nothing has been uploaded from Apple Health yet. Keep Lios open with the server reachable.")
        } else if sleep == nil && steps == nil && latest == nil {
            hint("Nothing to show for the sections that are on. Others can be turned on under Settings → Connectors → Apple Health (gear on Daily).")
        } else {
            if showsHeadline(response, status: status) {
                HeadlineSection(response: response, status: status)
            }
            if let sleep {
                SleepSection(sleep: sleep)
            }
            if let steps {
                StepsSection(steps: steps)
            }
            if let latest {
                WeightSection(latest: latest, trend: response.weightTrend, points: response.trend)
            }
        }
    }

    private func hint(_ text: String) -> some View {
        Section {
            Text(text)
                .foregroundStyle(.secondary)
        }
    }

    /// The server picks the headline from everything; one about a hidden section is left out.
    private func showsHeadline(_ response: HealthResponse, status: String) -> Bool {
        guard status == "ok" else { return true }
        switch response.headline {
        case "short_night", "long_night": return showSleep
        case "quiet_day", "active_day": return showSteps
        case "weight_down", "weight_up": return showWeight
        case nil: return false
        default: return true
        }
    }

    private func openSettings() {
        if let url = URL(string: UIApplication.openSettingsURLString) {
            UIApplication.shared.open(url)
        }
    }
}
