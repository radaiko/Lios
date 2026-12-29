import Combine
import SwiftUI

@MainActor
final class UsageModel: ObservableObject {
    @Published var response: LatestResponse?
    @Published var errorText: String?
    @Published var t3Usage: T3UsageResponse?
    @Published var t3ErrorText: String?
    @Published var hermesUsage: T3UsageResponse?
    @Published var hermesErrorText: String?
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
        await loadT3Usage()
        await loadHermesUsage()
    }

    /// T3 usage is optional and separate: a failure keeps the last loaded
    /// values, and a 404 hides the section without touching the rest of the tab.
    func loadT3Usage() async {
        do {
            t3Usage = try await client.fetchT3Usage()
            t3ErrorText = nil
        } catch ApiError.server(let code) where code == 404 {
            t3Usage = nil
            t3ErrorText = nil
        } catch {
            t3ErrorText = error.localizedDescription
        }
    }

    /// Same rules as T3 usage; the response has the same shape.
    func loadHermesUsage() async {
        do {
            hermesUsage = try await client.fetchHermesUsage()
            hermesErrorText = nil
        } catch ApiError.server(let code) where code == 404 {
            hermesUsage = nil
            hermesErrorText = nil
        } catch {
            hermesErrorText = error.localizedDescription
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
                            Text("All AI connectors are turned off in Settings.")
                                .foregroundStyle(.secondary)
                        }
                    }

                    let statuses = Dictionary(
                        uniqueKeysWithValues: response.sources.map {
                            ($0.provider, effectiveStatus($0, response: response))
                        })

                    OverviewSections(overview: response.overview, statuses: statuses)

                    // Claude and Codex are in the overview; they need their own
                    // section only when something is wrong.
                    ForEach(response.sources) { source in
                        let status = statuses[source.provider] ?? source.status
                        if source.provider == "openrouter" || status != "ok" {
                            SourceSection(
                                source: source,
                                status: status,
                                onRefresh: { Task { await model.load() } }
                            )
                        }
                    }
                } else if !model.isLoading {
                    Section {
                        Text("No data yet. Set the server URL and token in Settings, then pull to refresh.")
                            .foregroundStyle(.secondary)
                    }
                }

                // With one source only, the total would repeat its section.
                if let t3Usage = model.t3Usage, !(t3Usage.machines ?? []).isEmpty,
                    let hermesUsage = model.hermesUsage, !(hermesUsage.machines ?? []).isEmpty,
                    // After a failed refresh across midnight the days differ.
                    t3Usage.periods?.today?.untilDay == hermesUsage.periods?.today?.untilDay
                {
                    PushedUsageSection(
                        title: "Total usage",
                        response: .total(t3: t3Usage, hermes: hermesUsage),
                        refreshError: model.t3ErrorText ?? model.hermesErrorText)
                }

                if let t3Usage = model.t3Usage, !(t3Usage.machines ?? []).isEmpty {
                    PushedUsageSection(
                        title: "T3 usage", response: t3Usage, refreshError: model.t3ErrorText)
                }

                // Shown without uploads too; a server without Hermes answers 404.
                if let hermesUsage = model.hermesUsage {
                    PushedUsageSection(
                        title: "Hermes usage", response: hermesUsage,
                        refreshError: model.hermesErrorText)
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .refreshable {
                await model.load()
            }
            .task {
                await model.load()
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

struct SourceSection: View {
    let source: Source
    let status: String
    var onRefresh: () -> Void = {}
    @State private var showCodexConnect = false
    @State private var showClaudeConnect = false

    var body: some View {
        Section {
            HStack {
                Text(source.displayName)
                    .font(.headline)
                if status != "ok" {
                    Spacer()
                    StatusBadge(status: status)
                }
            }

            // Times are only of interest when the values are not current.
            if status != "ok", let fetchedAt = source.fetchedAt {
                Text("Last good \(fetchedAt.formatted(date: .abbreviated, time: .shortened))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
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

            if source.provider == "openrouter" {
                if let values = source.values {
                    OpenRouterRows(values: values, derived: source.derived)
                        .opacity(status == "ok" ? 1 : 0.5)
                } else if status == "ok" || status == "stale" {
                    Text("No values in snapshot")
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

struct OpenRouterRows: View {
    let values: ProviderValues
    let derived: Derived?

    var body: some View {
        VStack(spacing: 4) {
            HStack(alignment: .firstTextBaseline) {
                Text("Balance left")
                Spacer()
                Text(values.balance.map { money($0.amount) } ?? "—")
                    .font(.title3.weight(.semibold))
                    .monospacedDigit()
            }
            if let perDay = derived?.spendPerDay, let balance = values.balance {
                HStack {
                    Text("About \(Int(max(balance.amount / perDay, 0))) days left")
                    Spacer()
                    Text("\(money(perDay)) a day")
                }
                .font(.caption)
                .foregroundStyle(.secondary)
            }
        }
        // Request counts need a management key; without one there is nothing to show.
        if derived?.needsManagementKey != true {
            row("Requests, 7 days", derived?.requestsWeek.map { formatNumber($0.requests) } ?? "—")
            let month = derived?.requestsMonth
            let suffix = month?.complete == false ? " (incomplete)" : ""
            row("Requests, this month", month.map { formatNumber($0.requests) + suffix } ?? "—")
        }
        ForEach((values.details ?? []).filter { $0.hasPrefix("Activity unavailable") }, id: \.self) { line in
            Text(line)
                .font(.caption)
                .foregroundStyle(.secondary)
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

    private func money(_ amount: Double) -> String {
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
        case "disabled": return "OFF"
        case "not_configured": return "NOT SET UP"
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
