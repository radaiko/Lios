import SwiftUI

/// Token usage pushed by machines (T3 Code, Hermes Agent), shown below the
/// subscription limits on the AI Usage tab.
struct PushedUsageSection: View {
    let t3Usage: T3UsageResponse?
    let hermesUsage: T3UsageResponse?
    let t3Error: String?
    let hermesError: String?

    @State private var period = "today"
    @State private var chosenSource: UsageSource?
    @State private var showAllModels = false

    enum UsageSource: String, CaseIterable, Identifiable, Hashable {
        case total
        case t3
        case hermes

        var id: String { rawValue }

        var title: String {
            switch self {
            case .total: return "Total"
            case .t3: return "T3"
            case .hermes: return "Hermes"
            }
        }

        var sectionTitle: String {
            switch self {
            case .total: return "Total usage"
            case .t3: return "T3 usage"
            case .hermes: return "Hermes usage"
            }
        }
    }

    private var hasT3Data: Bool {
        !(t3Usage?.machines ?? []).isEmpty
    }

    private var hasHermesData: Bool {
        !(hermesUsage?.machines ?? []).isEmpty
    }

    private var totalAvailable: Bool {
        hasT3Data && hasHermesData
            // After a failed refresh across midnight the days differ.
            && t3Usage?.periods?.today?.untilDay == hermesUsage?.periods?.today?.untilDay
    }

    private var availableSources: [UsageSource] {
        var sources: [UsageSource] = []
        if totalAvailable {
            sources.append(.total)
        }
        if hasT3Data {
            sources.append(.t3)
        }
        if hasHermesData {
            sources.append(.hermes)
        }
        return sources
    }

    private var defaultSource: UsageSource {
        if availableSources.contains(.total) {
            return .total
        }
        if let first = availableSources.first {
            return first
        }
        if hermesUsage != nil && t3Usage == nil {
            return .hermes
        }
        return .t3
    }

    private var selectedSource: UsageSource {
        if let chosenSource, availableSources.contains(chosenSource) {
            return chosenSource
        }
        return defaultSource
    }

    private var sourceBinding: Binding<UsageSource> {
        Binding(
            get: { selectedSource },
            set: { value in
                chosenSource = value
                showAllModels = false
            })
    }

    private var periodBinding: Binding<String> {
        Binding(
            get: { period },
            set: { value in
                period = value
                showAllModels = false
            })
    }

    private var sectionTitle: String {
        if availableSources.count > 1 {
            return "Usage"
        }
        if let only = availableSources.first {
            return only.sectionTitle
        }
        if t3Usage != nil && hermesUsage != nil {
            return "Usage"
        }
        if t3Usage != nil {
            return "T3 usage"
        }
        if hermesUsage != nil {
            return "Hermes usage"
        }
        return "Usage"
    }

    private var selectedResponse: T3UsageResponse? {
        switch selectedSource {
        case .total:
            guard let t3Usage, let hermesUsage else { return nil }
            return T3UsageResponse.total(t3: t3Usage, hermes: hermesUsage)
        case .t3:
            return t3Usage
        case .hermes:
            return hermesUsage
        }
    }

    private var selectedPeriod: T3UsagePeriod? {
        let response = selectedResponse
        switch period {
        case "7_days":
            return response?.periods?.sevenDays
        case "30_days":
            return response?.periods?.thirtyDays
        default:
            return response?.periods?.today
        }
    }

    var body: some View {
        Section {
            if let t3Error {
                errorRow("T3", t3Error)
            }
            if let hermesError {
                errorRow("Hermes", hermesError)
            }

            if availableSources.isEmpty {
                Text("No machine has uploaded yet.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                if availableSources.count > 1 {
                    Picker("Source", selection: sourceBinding) {
                        ForEach(availableSources) { source in
                            Text(source.title).tag(source)
                        }
                    }
                    .pickerStyle(.segmented)
                }

                Picker("Period", selection: periodBinding) {
                    Text("Today").tag("today")
                    Text("7 days").tag("7_days")
                    Text("30 days").tag("30_days")
                }
                .pickerStyle(.segmented)

                staleMachines

                let current = selectedPeriod
                if !hasUsage(current) {
                    Text("No usage in this period.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                } else {
                    row("Tokens", compactTokens(current?.displayTokens))
                    row("Output tokens", compactTokens(current?.outputTokens))
                    row(
                        "Estimated cost",
                        costText(
                            cost: current?.costUsd,
                            unpricedTokens: current?.unpricedTokens
                        )
                    )

                    let models = current?.models ?? []
                    if !models.isEmpty {
                        Text("By model")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        let visibleModels =
                            showAllModels ? models : Array(models.prefix(5))
                        ForEach(visibleModels) { model in
                            modelRow(model)
                        }
                        if models.count > 5 {
                            Button(
                                showAllModels
                                    ? "Show fewer" : "Show all \(models.count) models"
                            ) {
                                showAllModels.toggle()
                            }
                            .font(.footnote)
                            .buttonStyle(.plain)
                            .foregroundStyle(.tint)
                        }
                    }
                }
            }
        } header: {
            Text(sectionTitle)
        } footer: {
            Text("At API prices, not a subscription charge. ≈ estimated.")
        }
        .onChange(of: availableSources) { _, sources in
            if let chosenSource, !sources.contains(chosenSource) {
                self.chosenSource = nil
            }
        }
    }

    @ViewBuilder
    private var staleMachines: some View {
        let stale = (selectedResponse?.machines ?? []).filter { $0.stale == true }
        if stale.count == 1, let machine = stale.first {
            Label(
                "\(machine.name) is stale — last upload \(lastUploadText(machine.lastUploadedAt))",
                systemImage: "exclamationmark.triangle.fill"
            )
            .font(.footnote)
            .foregroundStyle(.orange)
        } else if stale.count > 1 {
            DisclosureGroup {
                ForEach(stale) { machine in
                    Text(
                        "\(machine.name) — last upload \(lastUploadText(machine.lastUploadedAt))"
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            } label: {
                Label(
                    "\(stale.count) machines stale",
                    systemImage: "exclamationmark.triangle.fill"
                )
                .font(.footnote)
                .foregroundStyle(.orange)
            }
            .font(.footnote)
        }
    }

    private func errorRow(_ name: String, _ message: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Label(
                "\(name) is not current — showing the last loaded values.",
                systemImage: "exclamationmark.triangle.fill"
            )
            .font(.footnote)
            .foregroundStyle(.orange)
            DisclosureGroup("Details") {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .font(.caption)
        }
    }

    @ViewBuilder
    private func modelRow(_ model: T3ModelUsage) -> some View {
        HStack(alignment: .firstTextBaseline) {
            VStack(alignment: .leading, spacing: 1) {
                Text(model.model)
                    .lineLimit(1)
                Text(model.provider)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            VStack(alignment: .trailing, spacing: 1) {
                Text(compactTokens(model.tokens))
                    .monospacedDigit()
                Text(
                    (isEstimated(model) ? "≈ " : "")
                        + costText(
                            cost: model.costUsd,
                            unpricedTokens: model.unpricedTokens
                        )
                )
                .font(.caption)
                .foregroundStyle(.secondary)
                .monospacedDigit()
            }
        }
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label)
            Spacer()
            Text(value)
                .monospacedDigit()
        }
    }

    private func hasUsage(_ period: T3UsagePeriod?) -> Bool {
        guard let period else { return false }
        return (period.displayTokens ?? 0) > 0
            || !(period.models ?? []).isEmpty
            || (period.costUsd ?? 0) > 0
    }

    /// Part of the model's cost comes from the server's LiteLLM rates, not from T3.
    private func isEstimated(_ model: T3ModelUsage) -> Bool {
        model.costSource == "litellm_estimated"
    }

    private func lastUploadText(_ date: Date?) -> String {
        guard let date else { return "—" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    private func compactTokens(_ value: Int?) -> String {
        guard let value else { return "—" }
        let amount = Double(value)
        if amount >= 1_000_000_000 {
            return compact(amount / 1_000_000_000, "B")
        }
        if amount >= 1_000_000 {
            return compact(amount / 1_000_000, "M")
        }
        if amount >= 1_000 {
            return compact(amount / 1_000, "K")
        }
        return "\(value)"
    }

    private func compact(_ scaled: Double, _ suffix: String) -> String {
        let text = String(format: "%.1f", scaled)
        let trimmed = text.hasSuffix(".0") ? String(text.dropLast(2)) : text
        return trimmed + suffix
    }

    private func costText(
        cost: Double?,
        unpricedTokens: Int?
    ) -> String {
        guard let cost, cost.isFinite else { return "—" }
        let hasUnpriced = (unpricedTokens ?? 0) > 0
        if cost <= 0 && hasUnpriced {
            return "—"
        }
        let base: String
        if cost > 0 && cost < 0.01 {
            base = String(format: "$%.4f", cost)
        } else {
            base = String(format: "$%.2f", cost)
        }
        return base
    }
}
