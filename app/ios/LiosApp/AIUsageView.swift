import Combine
import SwiftUI

@MainActor
final class UsageModel: ObservableObject {
    @Published var response: LatestResponse?
    @Published var errorText: String?
    @Published var isLoading = false
    @Published var lastLoadedAt: Date?

    private let client = ApiClient()

    func load() async {
        isLoading = true
        defer { isLoading = false }
        do {
            response = try await client.fetchLatest()
            lastLoadedAt = Date()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }
}

struct AIUsageView: View {
    @StateObject private var model = UsageModel()
    @State private var showSettings = false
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

                if let response = model.response {
                    Section {
                        HStack {
                            Text("Updated")
                            Spacer()
                            Text(dateText(response.generatedAt))
                                .foregroundStyle(.secondary)
                        }
                    } footer: {
                        Text("Stale after \(staleLimitText(response.staleAfterSeconds)). Pull down to refresh.")
                    }

                    ForEach(response.sources) { source in
                        SourceSection(source: source, status: effectiveStatus(source, response: response))
                    }
                } else if !model.isLoading {
                    Section {
                        Text("No data yet. Set the server URL and token in Settings, then pull to refresh.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .navigationTitle("AI Usage")
            .refreshable {
                await model.load()
            }
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        showSettings = true
                    } label: {
                        Image(systemName: "gearshape")
                    }
                }
            }
            .sheet(isPresented: $showSettings) {
                SettingsView()
            }
            .task {
                if model.response == nil {
                    await model.load()
                }
            }
            .onReceive(Timer.publish(every: 15, on: .main, in: .common).autoconnect()) { _ in
                clock = Date()
            }
        }
    }

    /// A source may only show OK when the last refresh succeeded and its value is
    /// within the stale limit. After a failed refresh, or once the displayed data is
    /// older than the stale limit, an OK source is shown as stale instead.
    private func effectiveStatus(_ source: Source, response: LatestResponse) -> String {
        guard source.status == "ok" else { return source.status }
        if model.errorText != nil {
            return "stale"
        }
        if let fetched = source.fetchedAt,
           clock.timeIntervalSince(fetched) > Double(response.staleAfterSeconds) {
            return "stale"
        }
        return source.status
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

    private func dateText(_ date: Date) -> String {
        let formatter = DateFormatter()
        formatter.dateStyle = .none
        formatter.timeStyle = .medium
        return formatter.string(from: date)
    }
}

struct SettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var url = LiosConfig.serverUrl
    @State private var token = LiosConfig.token

    var body: some View {
        NavigationStack {
            Form {
                Section("Server") {
                    TextField("Base URL (LAN/VPN, e.g. http://…:8080)", text: $url)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                    SecureField("Bearer token", text: $token)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }
            }
            .navigationTitle("Settings")
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") {
                        LiosConfig.serverUrl = url.trimmingCharacters(in: .whitespacesAndNewlines)
                        LiosConfig.token = token.trimmingCharacters(in: .whitespacesAndNewlines)
                        dismiss()
                    }
                }
            }
        }
    }
}

struct SourceSection: View {
    let source: Source
    let status: String

    var body: some View {
        Section {
            HStack {
                Text(source.displayName)
                    .font(.headline)
                Spacer()
                StatusBadge(status: status)
            }

            if let fetchedAt = source.fetchedAt {
                HStack {
                    Text(status == "failed" || status == "stale" ? "Last good values from" : "Fetched")
                    Spacer()
                    Text(fetchedAt.formatted(date: .abbreviated, time: .shortened))
                        .foregroundStyle(.secondary)
                }
            }

            if status == "failed" || status == "stale" {
                if let attempt = source.lastAttemptAt {
                    HStack {
                        Text("Last attempt")
                        Spacer()
                        Text(attempt.formatted(date: .abbreviated, time: .shortened))
                            .foregroundStyle(.secondary)
                    }
                }
                if let error = source.error {
                    Text(error)
                        .font(.footnote)
                        .foregroundStyle(.red)
                }
            }

            if let error = source.error, status == "not_connected" {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }

            if let values = source.values {
                ValuesView(values: values, derived: source.derived, dimmed: status != "ok")
            } else if status == "ok" || status == "stale" {
                Text("No values in snapshot")
                    .foregroundStyle(.secondary)
            }
        }
    }
}

struct ValuesView: View {
    let values: ProviderValues
    let derived: Derived?
    let dimmed: Bool

    var body: some View {
        if values.windows.isEmpty && values.balance == nil && (derived?.daily ?? []).isEmpty {
            Text("No values reported")
                .foregroundStyle(.secondary)
        }

        // Per-API-key values (key limit/remaining, key spend) are not shown for
        // OpenRouter; the server may still keep recording them in history.
        if values.provider != "openrouter" {
            ForEach(values.windows) { window in
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text(window.label)
                        Spacer()
                        if let used = window.usedPercent {
                            Text("\(Int(used.rounded()))% used")
                                .monospacedDigit()
                        } else if let used = window.used, let limit = window.limit {
                            Text("\(formatAmount(used)) / \(formatAmount(limit))")
                        } else {
                            Text("—")
                        }
                    }
                    if let used = window.usedPercent {
                        ProgressView(value: min(max(used, 0), 100), total: 100)
                    }
                    if let remaining = window.remainingPercent {
                        Text("\(Int(remaining.rounded()))% remaining")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else if let remaining = window.remaining, let limit = window.limit {
                        Text("\(formatAmount(remaining)) of \(formatAmount(limit)) remaining")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    if let resetsAt = window.resetsAt {
                        Text("Resets \(resetsAt.formatted(date: .abbreviated, time: .shortened))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else if let resetsText = window.resetsText {
                        Text("Resets \(resetsText)")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }

        if let balance = values.balance {
            row("Prepaid balance", money(balance))
        }
        if let today = derived?.accountSpendToday {
            row(
                today.approximate == true ? "Account spend today (approx.)" : "Account spend today",
                money(Money(amount: today.amount, currency: today.currency))
            )
        } else if values.provider == "openrouter" {
            row("Account spend today", "—")
        }
        if values.provider == "openrouter" {
            if derived?.needsManagementKey == true {
                row("Requests, 7 days (UTC, excl. today)", "needs management key")
                row("Requests, this month (UTC, excl. today)", "needs management key")
            } else {
                if let week = derived?.requestsWeek {
                    row("Requests, 7 days (UTC, excl. today)", formatNumber(week.requests))
                } else {
                    row("Requests, 7 days (UTC, excl. today)", "—")
                }
                if let month = derived?.requestsMonth {
                    let suffix = month.complete == false ? " (incomplete)" : ""
                    row("Requests, this month (UTC, excl. today)", formatNumber(month.requests) + suffix)
                } else {
                    row("Requests, this month (UTC, excl. today)", "—")
                }
                if derived?.requestsMonth?.complete == false {
                    Text("Incomplete: the first days of this month are not in the stored history yet.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        } else if let month = values.spendThisMonth {
            row("Extra usage this month", money(month))
        }
        if values.provider == "codex" || derived?.today != nil || derived?.last7Days != nil {
            if let today = derived?.today {
                row("Requests today", String(today.requests))
                row("Tokens today", formatNumber(today.tokens))
            } else {
                row("Requests today", "—")
                row("Tokens today", "—")
            }
            if let week = derived?.last7Days {
                row("Requests 7 days", String(week.requests))
                row("Tokens 7 days", formatNumber(week.tokens))
            } else {
                row("Requests 7 days", "—")
                row("Tokens 7 days", "—")
            }
        }
        if let details = values.details {
            let visible = details.filter { line in
                !(values.provider == "openrouter" && line.hasPrefix("API key"))
            }
            ForEach(visible, id: \.self) { line in
                Text(line)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label)
            Spacer()
            Text(value)
                .monospacedDigit()
                .foregroundStyle(.secondary)
        }
    }

    private func money(_ money: Money) -> String {
        String(format: "$%.2f", money.amount)
    }

    private func formatAmount(_ amount: Double) -> String {
        String(format: "$%.2f", amount)
    }

    private func formatNumber(_ value: Int) -> String {
        let formatter = NumberFormatter()
        formatter.numberStyle = .decimal
        return formatter.string(from: NSNumber(value: value)) ?? String(value)
    }
}

struct StatusBadge: View {
    let status: String

    var body: some View {
        Text(label)
            .font(.caption.weight(.semibold))
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.18), in: Capsule())
            .foregroundStyle(color)
    }

    private var label: String {
        switch status {
        case "ok": return "OK"
        case "stale": return "STALE"
        case "failed": return "FAILED"
        case "not_connected": return "NOT CONNECTED"
        case "pending": return "PENDING"
        default: return status.uppercased()
        }
    }

    private var color: Color {
        switch status {
        case "ok": return .green
        case "stale": return .orange
        case "failed": return .red
        default: return .gray
        }
    }
}
