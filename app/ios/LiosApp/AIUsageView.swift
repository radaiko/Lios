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
                    if response.sources.isEmpty {
                        Section {
                            Text("No sources reported.")
                                .foregroundStyle(.secondary)
                        }
                    }

                    ForEach(response.sources) { source in
                        SourceSection(
                            source: source,
                            status: effectiveStatus(source, response: response),
                            onRefresh: { Task { await model.load() } }
                        )
                    }
                } else if !model.isLoading {
                    Section {
                        Text("No data yet. Set the server URL and token in Settings, then pull to refresh.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .refreshable {
                await model.load()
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
    @State private var url = LiosConfig.serverUrl
    @State private var token = LiosConfig.token

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Base URL (LAN/VPN, e.g. http://…:8080)", text: $url)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .onChange(of: url) { _, newValue in
                            LiosConfig.serverUrl = newValue
                        }
                    SecureField("Bearer token", text: $token)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .onChange(of: token) { _, newValue in
                            LiosConfig.token = newValue
                        }
                } header: {
                    Text("Server")
                } footer: {
                    Text("Saved automatically on this device. Use the LAN or VPN address of your Lios server.")
                }
            }
        }
    }
}

struct SourceSection: View {
    let source: Source
    let status: String
    var onRefresh: () -> Void = {}
    @State private var showCodexConnect = false
    @State private var showClaudeConnect = false

    var body: some View {
        Section {
            HStack(alignment: .firstTextBaseline) {
                Text(source.displayName)
                    .font(.headline)
                Spacer()
                VStack(alignment: .trailing, spacing: 3) {
                    if let fetchedAt = source.fetchedAt {
                        Text(fetchedTimeText(source: source, fetchedAt: fetchedAt))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    StatusBadge(status: status)
                }
            }

            if status == "failed" || status == "stale" {
                if let attempt = source.lastAttemptAt {
                    Text("Last attempt \(attempt.formatted(date: .abbreviated, time: .shortened))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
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

            // "failed" too: an expired login shows up as unreadable usage.
            if source.provider == "claude" && (status == "not_connected" || status == "failed") {
                Button(status == "failed" ? "Reconnect Claude" : "Connect Claude") {
                    showClaudeConnect = true
                }
                .sheet(isPresented: $showClaudeConnect) {
                    ClaudeConnectView(onConnected: onRefresh)
                }
            }

            if source.provider == "codex" && status == "not_connected" {
                Button("Connect Codex") {
                    showCodexConnect = true
                }
                .sheet(isPresented: $showCodexConnect) {
                    CodexConnectView(onConnected: onRefresh)
                }
            }

            if let values = source.values {
                ValuesView(values: values, derived: source.derived, dimmed: status != "ok")
            } else if status == "ok" || status == "stale" {
                Text("No values in snapshot")
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func fetchedTimeText(source: Source, fetchedAt: Date) -> String {
        let prefix = status == "failed" || status == "stale" || (status == "not_connected" && source.values != nil)
            ? "Last good "
            : ""
        return prefix + fetchedAt.formatted(date: .abbreviated, time: .shortened)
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
        if values.provider == "codex" {
            if let plan = values.plan {
                row("Plan", plan)
            }
            ForEach(values.windows) { window in
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text(window.label)
                        Spacer()
                        if let used = window.usedPercent {
                            Text("\(Int((100 - used).rounded()))% available")
                                .monospacedDigit()
                        } else if let remaining = window.remainingPercent {
                            Text("\(Int(remaining.rounded()))% available")
                                .monospacedDigit()
                        } else {
                            Text("—")
                        }
                    }
                    if let used = window.usedPercent {
                        ProgressView(value: min(max(100 - used, 0), 100), total: 100)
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
        } else if values.provider != "openrouter" {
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

struct ClaudeConnectView: View {
    @Environment(\.dismiss) private var dismiss
    let onConnected: () -> Void
    @State private var start: ClaudeConnectStart?
    @State private var code = ""
    @State private var phase = "starting"
    @State private var errorText: String?

    private let client = ApiClient()

    private var trimmedCode: String {
        code.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 16) {
                if phase == "starting" {
                    ProgressView("Starting…")
                } else if phase == "waiting" || phase == "submitting", let start = start {
                    Text("1. Sign in and approve:")
                        .font(.headline)
                    if let url = URL(string: start.verificationUrl) {
                        Link("Open Claude sign-in", destination: url)
                    }
                    Text("2. Paste the code Claude shows:")
                        .font(.headline)
                    TextField("Code", text: $code)
                        .textFieldStyle(.roundedBorder)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    PasteButton(payloadType: String.self) { strings in
                        code = strings.first ?? ""
                    }
                    if phase == "submitting" {
                        ProgressView("Signing in…")
                    } else {
                        Button("Connect") {
                            Task { await submit(flowId: start.flowId) }
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(trimmedCode.isEmpty)
                    }
                } else if phase == "connected" {
                    Label("Connected", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                } else {
                    if let errorText = errorText {
                        Text(errorText)
                            .foregroundStyle(.red)
                    }
                    Button("Try again") {
                        Task { await begin() }
                    }
                }
                Spacer()
            }
            .padding()
            .navigationTitle("Connect Claude")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                }
            }
        }
        .task {
            if start == nil && errorText == nil {
                await begin()
            }
        }
    }

    private func begin() async {
        phase = "starting"
        errorText = nil
        start = nil
        code = ""
        do {
            start = try await client.startClaudeConnect()
            phase = "waiting"
        } catch {
            errorText = error.localizedDescription
            phase = "failed"
        }
    }

    private func submit(flowId: String) async {
        phase = "submitting"
        do {
            let status = try await client.submitClaudeCode(trimmedCode, flowId: flowId)
            if status.status == "connected" {
                phase = "connected"
                onConnected()
            } else {
                errorText = status.error ?? "Claude login failed."
                phase = "failed"
            }
        } catch {
            errorText = error.localizedDescription
            phase = "failed"
        }
    }
}

struct CodexConnectView: View {
    @Environment(\.dismiss) private var dismiss
    let onConnected: () -> Void
    @State private var start: CodexConnectStart?
    @State private var phase = "starting"
    @State private var errorText: String?

    private let client = ApiClient()

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 16) {
                if phase == "starting" {
                    ProgressView("Starting…")
                } else if phase == "waiting", let start = start {
                    Text("1. Open this URL in your browser:")
                        .font(.headline)
                    Text(start.verificationUrl)
                        .textSelection(.enabled)
                    if let url = URL(string: start.verificationUrl) {
                        Link("Open verification page", destination: url)
                    }
                    Text("2. Enter this code:")
                        .font(.headline)
                    Text(start.userCode)
                        .font(.system(.title, design: .monospaced))
                        .textSelection(.enabled)
                    HStack(spacing: 8) {
                        ProgressView()
                        Text("Waiting for sign-in…")
                            .foregroundStyle(.secondary)
                    }
                } else if phase == "connected" {
                    Label("Connected", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                } else {
                    if let errorText = errorText {
                        Text(errorText)
                            .foregroundStyle(.red)
                    }
                    Button("Try again") {
                        Task { await begin() }
                    }
                }
                Spacer()
            }
            .padding()
            .navigationTitle("Connect Codex")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }
                }
            }
        }
        .task {
            if start == nil && errorText == nil {
                await begin()
            }
        }
    }

    private func begin() async {
        phase = "starting"
        errorText = nil
        start = nil
        do {
            let started = try await client.startCodexConnect()
            start = started
            phase = "waiting"
            await poll(flowId: started.flowId, intervalSeconds: started.intervalSeconds)
        } catch {
            errorText = error.localizedDescription
            phase = "failed"
        }
    }

    private func poll(flowId: String, intervalSeconds: Int) async {
        let interval = max(intervalSeconds, 3)
        while !Task.isCancelled {
            try? await Task.sleep(nanoseconds: UInt64(interval) * 1_000_000_000)
            if Task.isCancelled { return }
            do {
                let status = try await client.pollCodexConnect(flowId: flowId)
                switch status.status {
                case "connected":
                    phase = "connected"
                    onConnected()
                    return
                case "expired":
                    errorText = "The code expired. Start the connection again."
                    phase = "failed"
                    return
                case "failed":
                    errorText = status.error ?? "Codex login failed."
                    phase = "failed"
                    return
                default:
                    continue
                }
            } catch {
                errorText = error.localizedDescription
                phase = "failed"
                return
            }
        }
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
