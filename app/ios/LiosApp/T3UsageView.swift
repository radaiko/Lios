import SwiftUI

/// Token usage pushed by machines (T3 Code, Hermes Agent), shown below the
/// subscription limits on the AI Usage tab.
struct PushedUsageSection: View {
    /// "Total usage", "T3 usage" or "Hermes usage".
    let title: String
    let response: T3UsageResponse
    let refreshError: String?
    @State private var period = "today"

    private var machines: [T3Machine] {
        response.machines ?? []
    }

    private var staleMachines: [T3Machine] {
        machines.filter { $0.stale == true }
    }

    private var selectedPeriod: T3UsagePeriod? {
        switch period {
        case "7_days":
            return response.periods?.sevenDays
        case "30_days":
            return response.periods?.thirtyDays
        default:
            return response.periods?.today
        }
    }

    var body: some View {
        Section {
            if let refreshError {
                Label {
                    Text("\(title) is not current: \(refreshError). Showing the last loaded values.")
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .foregroundStyle(.orange)
            }

            if machines.isEmpty {
                Text("No machine has uploaded yet.")
                    .foregroundStyle(.secondary)
            } else {
                ForEach(staleMachines) { machine in
                    Label {
                        Text("\(machine.name) is stale — last upload \(lastUploadText(machine.lastUploadedAt))")
                    } icon: {
                        Image(systemName: "exclamationmark.triangle.fill")
                    }
                    .font(.footnote)
                    .foregroundStyle(.orange)
                }

                Picker("Period", selection: $period) {
                    Text("Today").tag("today")
                    Text("7 days").tag("7_days")
                    Text("30 days").tag("30_days")
                }
                .pickerStyle(.segmented)

                let selected = selectedPeriod
                let incomplete =
                    selected?.costIncomplete == true
                    || (selected?.unpricedTokens ?? 0) > 0
                row("Tokens", compactTokens(selected?.displayTokens))
                row("Output tokens", compactTokens(selected?.outputTokens))
                row(
                    "Estimated cost",
                    costText(
                        cost: selected?.costUsd,
                        unpricedTokens: selected?.unpricedTokens,
                        incomplete: incomplete
                    )
                )

                if incomplete {
                    Label(
                        "Cost is incomplete: some usage has no API price.",
                        systemImage: "exclamationmark.triangle.fill"
                    )
                    .font(.footnote)
                    .foregroundStyle(.orange)
                }

                let models = selected?.models ?? []
                if !models.isEmpty {
                    Text("By model")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    ForEach(models) { model in
                        HStack(alignment: .firstTextBaseline) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(model.model)
                                    .lineLimit(1)
                                Text(model.provider)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                if isEstimated(model) {
                                    Text("Estimated from LiteLLM rates")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                } else if model.costSource == "litellm_spend" {
                                    Text("LiteLLM spend")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                            }
                            Spacer()
                            VStack(alignment: .trailing, spacing: 2) {
                                Text(compactTokens(model.tokens))
                                    .monospacedDigit()
                                Text(
                                    (isEstimated(model) ? "≈ " : "")
                                        + costText(
                                            cost: model.costUsd,
                                            unpricedTokens: model.unpricedTokens,
                                            incomplete: (model.unpricedTokens ?? 0) > 0
                                        )
                                )
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                            }
                        }
                    }
                }
            }
        } header: {
            Text(title)
        } footer: {
            Text("Estimated at API prices — not a subscription charge. Rows marked LiteLLM spend are what LiteLLM charged. Reasoning tokens are already part of output tokens.")
        }
    }

    /// Part of the model's cost comes from the server's LiteLLM rates, not from T3.
    private func isEstimated(_ model: T3ModelUsage) -> Bool {
        model.costSource == "litellm_estimated"
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label)
            Spacer()
            Text(value)
                .monospacedDigit()
        }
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
        unpricedTokens: Int?,
        incomplete: Bool
    ) -> String {
        guard let cost, cost.isFinite else { return "—" }
        let hasUnpriced = (unpricedTokens ?? 0) > 0 || incomplete
        if cost <= 0 && hasUnpriced {
            return "—"
        }
        let base: String
        if cost > 0 && cost < 0.01 {
            base = String(format: "$%.4f", cost)
        } else {
            base = String(format: "$%.2f", cost)
        }
        return hasUnpriced ? "\(base) (incomplete)" : base
    }
}
