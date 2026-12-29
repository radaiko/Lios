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
    @Binding var period: String
    @Binding var chosenSource: UsageSource?

    @State private var showAllModels = false

    private struct ModelRow: Identifiable {
        let id: String
        let name: String
        let caption: String
        let provider: String
        let tokens: Int?
        let costUsd: Double?
        let unpricedTokens: Int?
        let estimated: Bool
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
            } header: {
                Text(sectionTitle)
            } footer: {
                if metric == .cost {
                    Text("≈ marks a LiteLLM estimate.")
                }
            }
            .onChange(of: availableSources) { _, sources in
                if let chosenSource, !sources.contains(chosenSource) {
                    self.chosenSource = nil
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
            if let pct = sharePercentCost(
                value: sourcePeriod?.costUsd, total: totalPeriod?.costUsd)
            {
                caption = "\(pct)% of cost · \(tokens) tokens"
            } else {
                caption = "\(tokens) tokens"
            }
        case .tokens:
            valueText = compactTokens(sourcePeriod?.displayTokens)
            let cost = costText(
                cost: sourcePeriod?.costUsd, unpricedTokens: sourcePeriod?.unpricedTokens)
            if let pct = sharePercentTokens(
                value: sourcePeriod?.displayTokens, total: totalPeriod?.displayTokens)
            {
                caption = "\(pct)% of tokens · \(cost)"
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

    private func modelRow(rank: Int, model: ModelRow, totalPeriod: T3UsagePeriod?) -> some View {
        let share = modelShare(model, totalPeriod: totalPeriod)
        return VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .center, spacing: 8) {
                Text("\(rank)")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .frame(width: 16, alignment: .leading)
                VStack(alignment: .leading, spacing: 1) {
                    Text(model.name)
                        .font(.subheadline)
                        .lineLimit(1)
                    Text(model.caption)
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
                            .fill(providerColor(model.provider))
                            .frame(width: max(area.size.width * fraction, fraction > 0 ? 2 : 0))
                    }
                }
                .frame(height: 4)
                .padding(.leading, 24)
            }
        }
    }

    private var rankedModels: [ModelRow] {
        switch selectedSource {
        case .t3:
            return sortedRows(singleSourceModels(t3Period, sourceName: "T3"))
        case .hermes:
            return sortedRows(singleSourceModels(hermesPeriod, sourceName: "Hermes"))
        case .total:
            return sortedRows(totalModels())
        }
    }

    private func singleSourceModels(_ period: T3UsagePeriod?, sourceName: String) -> [ModelRow] {
        (period?.models ?? []).map { model in
            let provider = model.provider
            let caption = provider.isEmpty ? sourceName : provider
            return ModelRow(
                id: "\(provider)/\(model.model)",
                name: model.model,
                caption: caption,
                provider: provider,
                tokens: model.tokens,
                costUsd: model.costUsd,
                unpricedTokens: model.unpricedTokens,
                estimated: model.costSource == "litellm_estimated")
        }
    }

    private func totalModels() -> [ModelRow] {
        let t3Rows = (t3Period?.models ?? []).map { (source: "T3", model: $0) }
        let hermesRows = (hermesPeriod?.models ?? []).map { (source: "Hermes", model: $0) }
        let rows = t3Rows + hermesRows
        let grouped = Dictionary(grouping: rows) { row -> String in
            // T3 names a LiteLLM alias "litellm/x", Hermes usually "x".
            let name = row.model.model
            return name.hasPrefix("litellm/") ? String(name.dropFirst("litellm/".count)) : name
        }
        return grouped.map { name, group in
            let providers = uniqueStrings(group.map { $0.model.provider })
            let sources = ["T3", "Hermes"].filter { source in
                group.contains { $0.source == source }
            }
            var captionParts = providers
            for source in sources where !captionParts.contains(source) {
                captionParts.append(source)
            }
            let caption = captionParts.joined(separator: " · ")
            return ModelRow(
                id: name,
                name: name,
                caption: caption.isEmpty ? "unknown" : caption,
                provider: providers.joined(separator: " "),
                tokens: sumInt(group.map { $0.model.tokens }),
                costUsd: sumDouble(group.map { $0.model.costUsd }),
                unpricedTokens: sumInt(group.map { $0.model.unpricedTokens }),
                estimated: group.contains { $0.model.costSource == "litellm_estimated" })
        }
    }

    private func sortedRows(_ models: [ModelRow]) -> [ModelRow] {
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
            return a.name.localizedCaseInsensitiveCompare(b.name) == .orderedAscending
        }
    }

    private func uniqueStrings(_ values: [String]) -> [String] {
        var seen = Set<String>()
        var result: [String] = []
        for value in values where !value.isEmpty {
            if seen.insert(value).inserted {
                result.append(value)
            }
        }
        return result
    }

    // Token counts come from the server unbounded: cap them instead of trapping.
    private func sumInt(_ values: [Int?]) -> Int? {
        let known = values.compactMap { $0 }
        guard !known.isEmpty else { return nil }
        return known.reduce(0) { total, value in
            let (result, overflow) = total.addingReportingOverflow(value)
            return overflow ? Int.max : result
        }
    }

    private func sumDouble(_ values: [Double?]) -> Double? {
        let known = values.compactMap { $0 }.filter { $0.isFinite }
        return known.isEmpty ? nil : known.reduce(0, +)
    }

    private func modelValue(_ model: ModelRow) -> String {
        switch metric {
        case .cost:
            let value = costText(cost: model.costUsd, unpricedTokens: model.unpricedTokens)
            return model.estimated && value != "—" ? "≈ " + value : value
        case .tokens:
            return compactTokens(model.tokens)
        }
    }

    private func modelShare(
        _ model: ModelRow, totalPeriod: T3UsagePeriod?
    ) -> (text: String?, fraction: Double?) {
        switch metric {
        case .cost:
            guard let pct = sharePercentCost(
                value: model.costUsd, total: totalPeriod?.costUsd),
                let fraction = shareFractionCost(
                    value: model.costUsd, total: totalPeriod?.costUsd)
            else { return (nil, nil) }
            return ("\(pct)%", fraction)
        case .tokens:
            guard let pct = sharePercentTokens(
                value: model.tokens, total: totalPeriod?.displayTokens),
                let fraction = shareFractionTokens(
                    value: model.tokens, total: totalPeriod?.displayTokens)
            else { return (nil, nil) }
            return ("\(pct)%", fraction)
        }
    }

    private func sharePercentCost(value: Double?, total: Double?) -> Int? {
        guard let value, let total, value.isFinite, total.isFinite, total > 0 else { return nil }
        return Int((max(value, 0) / total * 100).rounded())
    }

    private func shareFractionCost(value: Double?, total: Double?) -> Double? {
        guard let value, let total, value.isFinite, total.isFinite, total > 0 else { return nil }
        return min(max(value / total, 0), 1)
    }

    private func sharePercentTokens(value: Int?, total: Int?) -> Int? {
        guard let value, let total, total > 0 else { return nil }
        return Int((Double(max(value, 0)) / Double(total) * 100).rounded())
    }

    private func shareFractionTokens(value: Int?, total: Int?) -> Double? {
        guard let value, let total, total > 0 else { return nil }
        return min(max(Double(value) / Double(total), 0), 1)
    }

    private func providerColor(_ provider: String) -> Color {
        let lowered = provider.lowercased()
        let anthropic = lowered.contains("anthropic")
        let openai = lowered.contains("openai")
        if anthropic && !openai { return .orange }
        if openai && !anthropic { return .blue }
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

    private func hasUsage(_ period: T3UsagePeriod?) -> Bool {
        guard let period else { return false }
        return (period.displayTokens ?? 0) > 0
            || !(period.models ?? []).isEmpty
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
