import SwiftUI

/// What is wrong first, what is fine folded away, and which sources answered.
struct InfrastructureView: View {
    @ObservedObject var model: InfraModel
    @State private var showHealthy = Self.initialShowHealthy()

    var body: some View {
        List {
            if let error = model.errorText {
                Section { warning("Could not refresh: \(error)") }
            }
            if let response = model.response {
                content(response)
            }
        }
        .navigationTitle("Infrastructure")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable { await model.load() }
    }

    @ViewBuilder
    private func content(_ response: InfraResponse) -> some View {
        let unreached = response.sources.filter(\.unreached)
        if !unreached.isEmpty {
            Section {
                ForEach(unreached) { source in
                    warning("\(source.name): \(source.error ?? reason(source.status))")
                }
            }
        }
        Section {
            if response.problems.isEmpty {
                Text(emptyText(response)).foregroundStyle(.secondary)
            }
            ForEach(response.problems) { finding in
                FindingRow(finding: finding, source: response.sourceName(finding.source))
            }
        } header: {
            Text("Problems")
        }
        if !response.healthy.isEmpty {
            Section {
                DisclosureGroup("Healthy (\(response.healthy.count))", isExpanded: $showHealthy) {
                    ForEach(response.healthy) { finding in
                        FindingRow(finding: finding, source: response.sourceName(finding.source))
                    }
                }
            }
        }
        Section {
            ForEach(response.sources) { source in
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(source.name)
                        if let at = source.fetchedAt {
                            Text("Read \(at.formatted(date: .abbreviated, time: .shortened))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    Spacer()
                    StatusBadge(status: source.status)
                }
                .accessibilityElement(children: .combine)
            }
        } header: {
            Text("Sources")
        } footer: {
            Text("Set up under Settings, Connectors. Lios only reads; it never restarts or changes anything.")
        }
    }

    /// "No problems" only when every source that is set up has answered.
    private func emptyText(_ response: InfraResponse) -> String {
        if response.counts.configured == 0 { return "Nothing is set up yet." }
        if response.counts.unreached > 0 || model.errorText != nil {
            return "No problem known, but not every source was reached."
        }
        return "No problems."
    }

    private func reason(_ status: String) -> String {
        switch status {
        case "pending": return "not read yet"
        case "stale": return "not read recently"
        case "not_connected": return "not connected"
        default: return "not reached"
        }
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }

    private static func initialShowHealthy() -> Bool {
        #if DEBUG
        // Lets simulator runs open the healthy list: -liosHealthy 1.
        return UserDefaults.standard.bool(forKey: "liosHealthy")
        #else
        return false
        #endif
    }
}

private struct FindingRow: View {
    let finding: InfraFinding
    let source: String

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: symbol)
                .foregroundStyle(color)
                .accessibilityLabel(finding.severity)
            VStack(alignment: .leading, spacing: 3) {
                Text(finding.name)
                    .font(.subheadline.weight(finding.severity == "ok" ? .regular : .semibold))
                Text(finding.detail)
                    .font(.footnote)
                    .foregroundStyle(finding.severity == "ok" ? Color.secondary : color)
                Text(footnote)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .combine)
    }

    private var symbol: String {
        switch finding.severity {
        case "failed": return "xmark.octagon.fill"
        case "warning": return "exclamationmark.triangle.fill"
        default: return "checkmark.circle"
        }
    }

    private var color: Color {
        switch finding.severity {
        case "failed": return .red
        case "warning": return .orange
        default: return .green
        }
    }

    private var footnote: String {
        var parts = [source, finding.kind]
        if finding.severity != "ok", let since = finding.since {
            parts.append("since \(since.formatted(date: .abbreviated, time: .shortened))")
        }
        if finding.outdated == true {
            parts.append("last known")
        }
        return parts.joined(separator: " · ")
    }
}
