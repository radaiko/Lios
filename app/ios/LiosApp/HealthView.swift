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

                    uploadSection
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
            }
            .navigationTitle("Health")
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
                    "Apple Health access is denied. Allow Lios to read weight in Settings.",
                    systemImage: "heart.slash.fill"
                )
                .foregroundStyle(.orange)
                Button("Open Settings") {
                    openSettings()
                }
            }
        case .noData:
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
                Text("Lios only reads body weight from Apple Health. Grant read access under Settings → Health → Data Access & Devices → Lios.")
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
                    Text("Uploading weight from Apple Health…")
                        .foregroundStyle(.secondary)
                }
            }
        } else if let uploadErrorText = model.uploadErrorText {
            Section {
                Label("Weight upload failed: \(uploadErrorText)", systemImage: "arrow.up.circle.badge.exclamationmark")
                    .foregroundStyle(.orange)
            }
        } else if let syncedAt = model.lastSyncAt, model.access == .available {
            Section {
                HStack {
                    Text("Apple Health checked")
                    Spacer()
                    Text(syncedAt.formatted(date: .abbreviated, time: .shortened))
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    @ViewBuilder
    private func serverSections(_ response: HealthResponse) -> some View {
        let status = model.effectiveStatus(response, at: clock)
        Section {
            HStack {
                Text("Status")
                Spacer()
                StatusBadge(status: status)
            }
            if let uploaded = response.lastUploadedAt {
                HStack {
                    Text(status == "stale" ? "Last upload" : "Uploaded")
                    Spacer()
                    Text(uploaded.formatted(date: .abbreviated, time: .shortened))
                        .foregroundStyle(.secondary)
                }
            }
        } footer: {
            if status == "stale" {
                Text("The last upload from the phone is older than the stale limit. Open Lios or pull down to upload weight again.")
            } else {
                Text("Stale after \(staleLimitText(response.staleAfterSeconds)). Weight is uploaded when the app opens and on pull to refresh.")
            }
        }

        if response.latest == nil {
            Section {
                Text("Pending: no weight measurement has been uploaded yet. Keep Lios open with the server reachable so it can upload weight from Apple Health.")
                    .foregroundStyle(.secondary)
            }
        } else if let latest = response.latest {
            Section {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Latest weight")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("\(healthFormatWeight(latest.value)) \(latest.unit)")
                        .font(.system(size: 40, weight: .bold, design: .rounded))
                        .monospacedDigit()
                    Text("Measured \(latest.measuredAt.formatted(date: .abbreviated, time: .shortened))")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }

            if let changes = response.changes {
                Section {
                    changeRow("Today", changes.today)
                    changeRow("7 days", changes.sevenDays)
                    changeRow("30 days", changes.thirtyDays)
                    changeRow("Longer", changes.longer)
                } header: {
                    Text("Changes")
                } footer: {
                    Text("Today compares with the last measurement before today; 7 and 30 days compare with the last measurement at least that old; Longer compares with the earliest measurement.")
                }
            }

            Section("30-day trend (\(response.unit))") {
                if response.trend.isEmpty {
                    Text("No measurements in the last 30 days.")
                        .foregroundStyle(.secondary)
                } else {
                    HealthTrendChart(points: response.trend, unit: response.unit)
                    if response.trend.count == 1 {
                        Text("Only one measurement in the last 30 days; the trend line fills in with more.")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private func changeRow(_ label: String, _ change: HealthChange?) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Text(label)
                Spacer()
                if let change = change {
                    Text(signedWeight(change.delta, unit: change.to.unit))
                        .monospacedDigit()
                        .foregroundStyle(.primary)
                } else {
                    Text("—")
                        .foregroundStyle(.secondary)
                }
            }
            if let change = change {
                Text("from \(healthFormatWeight(change.from.value)) \(change.from.unit) on \(change.from.measuredAt.formatted(date: .abbreviated, time: .omitted))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            } else {
                Text("No earlier measurement")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func signedWeight(_ delta: Double, unit: String) -> String {
        let sign: String
        if delta > 0 {
            sign = "+"
        } else if delta < 0 {
            sign = "−"
        } else {
            sign = ""
        }
        return "\(sign)\(healthFormatWeight(abs(delta))) \(unit)"
    }

    private func staleLimitText(_ seconds: Int) -> String {
        if seconds < 60 {
            return seconds == 1 ? "1 second" : "\(seconds) seconds"
        }
        let minutes = seconds / 60
        let rest = seconds % 60
        let minuteText = minutes == 1 ? "1 minute" : "\(minutes) minutes"
        if rest == 0 {
            return minuteText
        }
        return "\(minuteText) \(rest) s"
    }

    private func openSettings() {
        if let url = URL(string: UIApplication.openSettingsURLString) {
            UIApplication.shared.open(url)
        }
    }
}

struct HealthTrendChart: View {
    let points: [HealthTrendPoint]
    let unit: String

    var body: some View {
        let values = points.map(\.value)
        let lowest = values.min() ?? 0
        let highest = values.max() ?? 0
        let padding = max((highest - lowest) * 0.15, 1.0)
        Chart(points) { point in
            LineMark(
                x: .value("Date", point.measuredAt),
                y: .value("Weight", point.value)
            )
            .interpolationMethod(.monotone)
            .foregroundStyle(.pink)
            PointMark(
                x: .value("Date", point.measuredAt),
                y: .value("Weight", point.value)
            )
            .foregroundStyle(.pink)
        }
        .chartYScale(domain: (lowest - padding)...(highest + padding))
        .chartXAxis {
            AxisMarks(values: .automatic(desiredCount: 4)) { value in
                AxisGridLine()
                AxisValueLabel(format: .dateTime.month(.abbreviated).day())
            }
        }
        .chartYAxis {
            AxisMarks(position: .leading) { value in
                AxisGridLine()
                AxisValueLabel {
                    if let number = value.as(Double.self) {
                        Text(healthFormatWeight(number))
                    }
                }
            }
        }
        .frame(height: 200)
        .accessibilityLabel("30-day weight trend in \(unit)")
    }
}
