import SwiftUI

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

enum UsageMetric {
    case cost
    case tokens
}

/// Token usage pushed by machines (T3 Code, Hermes Agent), shown on the Cost and Tokens pages.
struct PushedUsagePage: View {
    let metric: UsageMetric
    let t3Usage: T3UsageResponse?
    let hermesUsage: T3UsageResponse?
    let t3Error: String?
    let hermesError: String?
    let isLoading: Bool
    @Binding var period: String
    @Binding var chosenSource: UsageSource?

    @State private var showAllModels = false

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

    private var sectionTitle: String? {
        if availableSources.count > 1 {
            return nil
        }
        if let only = availableSources.first {
            return only.sectionTitle
        }
        if t3Usage != nil && hermesUsage != nil {
            return nil
        }
        if t3Usage != nil {
            return "T3 usage"
        }
        if hermesUsage != nil {
            return "Hermes usage"
        }
        return nil
    }

    private var t3Period: T3UsagePeriod? {
        periodFor(t3Usage)
    }

    private var hermesPeriod: T3UsagePeriod? {
        periodFor(hermesUsage)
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
        periodFor(selectedResponse)
    }

    private func periodFor(_ response: T3UsageResponse?) -> T3UsagePeriod? {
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
        if t3Usage != nil || hermesUsage != nil {
            Section {
                if let t3Error {
                    errorRow("T3", t3Error, hasLoaded: t3Usage != nil)
                }
                if let hermesError {
                    errorRow("Hermes", hermesError, hasLoaded: hermesUsage != nil)
                }

                if availableSources.isEmpty {
                    Text("No machine has uploaded yet.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                } else {
                    VStack(alignment: .leading, spacing: 8) {
                        Picker("Period", selection: periodBinding) {
                            Text("Today").tag("today")
                            Text("7 days").tag("7_days")
                            Text("30 days").tag("30_days")
                        }
                        .pickerStyle(.segmented)

                        if availableSources.count > 1 {
                            Picker("Source", selection: sourceBinding) {
                                ForEach(availableSources) { source in
                                    Text(source.title).tag(source)
                                }
                            }
                            .pickerStyle(.segmented)
                        }
                    }

                    staleMachines

                    let current = selectedPeriod
                    if !hasUsage(current) {
                        Text("No usage in this period.")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    } else {
                        headline(current)
                        if selectedSource == .total {
                            providerBreakdownRow(
                                name: "T3", color: .purple, sourcePeriod: t3Period,
                                totalPeriod: current)
                            providerBreakdownRow(
                                name: "Hermes", color: .green, sourcePeriod: hermesPeriod,
                                totalPeriod: current)
                        }
                        let models = rankedModels
                        if !models.isEmpty {
                            Text("Models")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.secondary)
                            let visible = showAllModels ? models : Array(models.prefix(5))
                            ForEach(Array(visible.indices), id: \.self) { index in
                                modelRow(
                                    rank: index + 1, model: visible[index], totalPeriod: current)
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

                DisclosureGroup("About these numbers") {
                    Text(
                        "Estimated at API prices — not a subscription charge. ≈ marks a LiteLLM estimate. Rows marked LiteLLM spend are what LiteLLM charged. Reasoning tokens are already part of output tokens."
                    )
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
                .font(.footnote)
            } header: {
                if let sectionTitle {
                    Text(sectionTitle)
                }
            }
            .onChange(of: availableSources) { _, sources in
                if let chosenSource, !sources.contains(chosenSource) {
                    self.chosenSource = nil
                }
            }
        } else if !isLoading {
            if t3Error != nil || hermesError != nil {
                Section {
                    if let t3Error {
                        errorRow("T3", t3Error, hasLoaded: false)
                    }
                    if let hermesError {
                        errorRow("Hermes", hermesError, hasLoaded: false)
                    }
                }
            } else {
                Section {
                    Text("No usage data.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    @ViewBuilder
    private func headline(_ period: T3UsagePeriod?) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(
                metric == .cost
                    ? costText(
                        cost: period?.costUsd, unpricedTokens: period?.unpricedTokens)
                    : compactTokens(period?.displayTokens)
            )
            .font(.largeTitle.weight(.semibold))
            .monospacedDigit()
            Text(
                metric == .cost
                    ? "API estimate · not a subscription charge"
                    : "\(compactTokens(period?.outputTokens)) output tokens"
            )
            .font(.caption)
            .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func providerBreakdownRow(
        name: String,
        color: Color,
        sourcePeriod: T3UsagePeriod?,
        totalPeriod: T3UsagePeriod?
    ) -> some View {
        let valueText: String
        let caption: String
        switch metric {
        case .cost:
            valueText = costText(
                cost: sourcePeriod?.costUsd, unpricedTokens: sourcePeriod?.unpricedTokens)
            let tokens = compactTokens(sourcePeriod?.displayTokens)
            if let share = shareLabelCost(
                value: sourcePeriod?.costUsd, total: totalPeriod?.costUsd)
            {
                caption = "\(share) of cost · \(tokens) tokens"
            } else {
                caption = "\(tokens) tokens"
            }
        case .tokens:
            valueText = compactTokens(sourcePeriod?.displayTokens)
            let cost = costText(
                cost: sourcePeriod?.costUsd, unpricedTokens: sourcePeriod?.unpricedTokens)
            if let share = shareLabelTokens(
                value: sourcePeriod?.displayTokens, total: totalPeriod?.displayTokens)
            {
                caption = "\(share) of tokens · \(cost)"
            } else {
                caption = cost
            }
        }
        return HStack(alignment: .center, spacing: 8) {
            Circle()
                .fill(color)
                .frame(width: 8, height: 8)
            VStack(alignment: .leading, spacing: 1) {
                Text(name)
                    .font(.subheadline.weight(.medium))
                Text(caption)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            Text(valueText)
                .font(.subheadline.weight(.semibold))
                .monospacedDigit()
        }
    }

    private func modelRow(
        rank: Int, model: T3ModelUsage, totalPeriod: T3UsagePeriod?
    ) -> some View {
        let share = modelShare(model, totalPeriod: totalPeriod)
        return VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .center, spacing: 8) {
                Text("\(rank)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .frame(width: 16, alignment: .leading)
                VStack(alignment: .leading, spacing: 1) {
                    Text(model.model)
                        .font(.subheadline)
                        .lineLimit(1)
                    Text(modelCaption(model))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: 4)
                VStack(alignment: .trailing, spacing: 1) {
                    Text(modelValue(model))
                        .font(.subheadline.weight(.medium))
                        .monospacedDigit()
                    if let text = share.text {
                        Text(text)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }
                }
            }
            if let fraction = share.fraction {
                GeometryReader { area in
                    ZStack(alignment: .leading) {
                        Capsule().fill(.quaternary)
                        Capsule()
                            .fill(providerColor(model))
                            .frame(width: max(area.size.width * fraction, fraction > 0 ? 2 : 0))
                    }
                }
                .frame(height: 4)
                .padding(.leading, 24)
            }
        }
    }

    private var rankedModels: [T3ModelUsage] {
        let models = (selectedPeriod?.models ?? []).filter {
            ($0.tokens ?? 0) > 0 || ($0.costUsd ?? 0) > 0
        }
        return sortedModels(models)
    }

    private func sortedModels(_ models: [T3ModelUsage]) -> [T3ModelUsage] {
        models.sorted { a, b in
            switch metric {
            case .cost:
                let av = a.costUsd ?? -Double.infinity
                let bv = b.costUsd ?? -Double.infinity
                if av != bv { return av > bv }
                let at = a.tokens ?? -1
                let bt = b.tokens ?? -1
                if at != bt { return at > bt }
            case .tokens:
                let at = a.tokens ?? -1
                let bt = b.tokens ?? -1
                if at != bt { return at > bt }
                let av = a.costUsd ?? -1
                let bv = b.costUsd ?? -1
                if av != bv { return av > bv }
            }
            let order = a.model.localizedCaseInsensitiveCompare(b.model)
            if order != .orderedSame { return order == .orderedAscending }
            return a.provider.localizedCaseInsensitiveCompare(b.provider) == .orderedAscending
        }
    }

    private func modelCaption(_ model: T3ModelUsage) -> String {
        var parts: [String] = []
        if !model.provider.isEmpty {
            parts.append(model.provider)
        }
        if model.costSource == "litellm_spend" {
            parts.append("LiteLLM spend")
        }
        return parts.isEmpty ? "unknown" : parts.joined(separator: " · ")
    }

    private func modelValue(_ model: T3ModelUsage) -> String {
        switch metric {
        case .cost:
            let value = costText(cost: model.costUsd, unpricedTokens: model.unpricedTokens)
            return isEstimated(model) && value != "—" ? "≈ " + value : value
        case .tokens:
            return compactTokens(model.tokens)
        }
    }

    private func isEstimated(_ model: T3ModelUsage) -> Bool {
        model.costSource == "litellm_estimated"
    }

    private func modelShare(
        _ model: T3ModelUsage, totalPeriod: T3UsagePeriod?
    ) -> (text: String?, fraction: Double?) {
        switch metric {
        case .cost:
            guard let label = shareLabelCost(
                value: model.costUsd, total: totalPeriod?.costUsd),
                let fraction = shareFractionCost(
                    value: model.costUsd, total: totalPeriod?.costUsd)
            else { return (nil, nil) }
            return (label, fraction)
        case .tokens:
            guard let label = shareLabelTokens(
                value: model.tokens, total: totalPeriod?.displayTokens),
                let fraction = shareFractionTokens(
                    value: model.tokens, total: totalPeriod?.displayTokens)
            else { return (nil, nil) }
            return (label, fraction)
        }
    }

    private func shareLabelCost(value: Double?, total: Double?) -> String? {
        guard let value, let total, value.isFinite, total.isFinite, total > 0 else { return nil }
        return shareLabel(max(value, 0) / total * 100)
    }

    private func shareLabelTokens(value: Int?, total: Int?) -> String? {
        guard let value, let total, total > 0 else { return nil }
        return shareLabel(Double(max(value, 0)) / Double(total) * 100)
    }

    private func shareLabel(_ percent: Double) -> String {
        if percent > 0 && Int(percent.rounded()) == 0 {
            return "<1%"
        }
        return "\(Int(percent.rounded()))%"
    }

    private func shareFractionCost(value: Double?, total: Double?) -> Double? {
        guard let value, let total, value.isFinite, total.isFinite, total > 0 else { return nil }
        return min(max(value / total, 0), 1)
    }

    private func shareFractionTokens(value: Int?, total: Int?) -> Double? {
        guard let value, let total, total > 0 else { return nil }
        return min(max(Double(value) / Double(total), 0), 1)
    }

    private func providerColor(_ model: T3ModelUsage) -> Color {
        let combined = "\(model.model) \(model.provider)".lowercased()
        if combined.contains("claude") || combined.contains("anthropic") {
            return .orange
        }
        if combined.contains("gpt") || combined.contains("codex") || combined.contains("openai") {
            return .blue
        }
        return .teal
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

    private func errorRow(_ name: String, _ message: String, hasLoaded: Bool) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Label(
                hasLoaded
                    ? "\(name) is not current — showing the last loaded values."
                    : "\(name) is not current.",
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

    private func hasUsage(_ period: T3UsagePeriod?) -> Bool {
        guard let period else { return false }
        return (period.displayTokens ?? 0) > 0
            || (period.costUsd ?? 0) > 0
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
        if cost > 0 && cost < 0.01 {
            return String(format: "$%.4f", cost)
        }
        return String(format: "$%.2f", cost)
    }
}
