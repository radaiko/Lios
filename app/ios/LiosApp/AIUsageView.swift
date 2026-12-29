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

enum AIUsagePage: String, CaseIterable, Identifiable {
    case limits
    case cost
    case tokens

    var id: String { rawValue }

    var title: String {
        switch self {
        case .limits: return "Limits"
        case .cost: return "Cost"
        case .tokens: return "Tokens"
        }
    }
}

struct AIUsageView: View {
    @StateObject private var model = UsageModel()
    @State private var clock = Date()
    @State private var page: AIUsagePage = .limits
    @State private var usagePeriod = "today"
    @State private var chosenUsageSource: UsageSource?

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Picker("Page", selection: $page) {
                    ForEach(AIUsagePage.allCases) { item in
                        Text(item.title).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .padding(.horizontal, 16)
                .padding(.top, 8)
                .padding(.bottom, 4)

                List {
                    if let errorText = model.errorText {
                        refreshAlertSection(errorText)
                    }

                    if page == .limits && model.response == nil && !model.isLoading {
                        Section {
                            Text("No data yet. Set the server URL and token in Settings, then pull to refresh.")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                    }

                    if page == .limits {
                        limitsContent
                    } else {
                        PushedUsagePage(
                            metric: page == .cost ? .cost : .tokens,
                            t3Usage: model.t3Usage,
                            hermesUsage: model.hermesUsage,
                            t3Error: model.t3ErrorText,
                            hermesError: model.hermesErrorText,
                            isLoading: model.isLoading,
                            period: $usagePeriod,
                            chosenSource: $chosenUsageSource
                        )
                    }
                }
                .listSectionSpacing(.compact)
                .refreshable {
                    await model.load()
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .task {
                await model.load()
            }
            .onReceive(Timer.publish(every: 15, on: .main, in: .common).autoconnect()) { _ in
                clock = Date()
            }
        }
    }

    private func refreshAlertSection(_ errorText: String) -> some View {
        Section {
            VStack(alignment: .leading, spacing: 2) {
                Label {
                    Text("Could not refresh")
                } icon: {
                    Image(systemName: "exclamationmark.triangle.fill")
                }
                .font(.footnote)
                .foregroundStyle(.orange)
                DisclosureGroup("Details") {
                    Text(errorText)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .font(.caption)
            }
            .listRowInsets(EdgeInsets(top: 5, leading: 16, bottom: 5, trailing: 16))
        }
    }

    @ViewBuilder
    private var limitsContent: some View {
        if let response = model.response {
            if response.sources.isEmpty {
                Section {
                    Text("All AI connectors are turned off in Settings.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }

            let statuses = Dictionary(
                uniqueKeysWithValues: response.sources.map {
                    ($0.provider, effectiveStatus($0, response: response))
                })

            OverviewSections(overview: response.overview, statuses: statuses, now: clock)

            // Claude and Codex are in the overview; they need their own
            // row only when something is wrong. OpenRouter is always shown.
            let connectorSources = response.sources.filter { source in
                let status = statuses[source.provider] ?? source.status
                return source.provider == "openrouter" || status != "ok"
            }
            if !connectorSources.isEmpty {
                Section {
                    ForEach(connectorSources) { source in
                        SourceSection(
                            source: source,
                            status: statuses[source.provider] ?? source.status,
                            onRefresh: { Task { await model.load() } }
                        )
                        .listRowInsets(EdgeInsets(top: 5, leading: 16, bottom: 5, trailing: 16))
                    }
                } header: {
                    Text("Connectors")
                }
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
}

struct SourceSection: View {
    let source: Source
    let status: String
    var onRefresh: () -> Void = {}
    @State private var showCodexConnect = false
    @State private var showClaudeConnect = false

    private var hasDetails: Bool {
        source.error != nil || source.lastAttemptAt != nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(source.displayName)
                    .font(.headline)
                if status != "ok" {
                    StatusBadge(status: status)
                }
                Spacer(minLength: 0)
            }

            // Times are only of interest when the values are not current.
            if status != "ok", let fetchedAt = source.fetchedAt {
                Text("Last good \(fetchedAt.formatted(date: .abbreviated, time: .shortened))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            // "failed" too: an expired login shows up as unreadable usage.
            if source.provider == "claude" && (status == "not_connected" || status == "failed") {
                Button(status == "failed" ? "Reconnect Claude" : "Connect Claude") {
                    showClaudeConnect = true
                }
                .buttonStyle(.borderless)
                .sheet(isPresented: $showClaudeConnect) {
                    ClaudeConnectView(onConnected: onRefresh)
                }
            }

            if source.provider == "codex" && status == "not_connected" {
                Button("Connect Codex") {
                    showCodexConnect = true
                }
                .buttonStyle(.borderless)
                .sheet(isPresented: $showCodexConnect) {
                    CodexConnectView(onConnected: onRefresh)
                }
            }

            if status != "ok" && hasDetails {
                DisclosureGroup("Details") {
                    VStack(alignment: .leading, spacing: 2) {
                        if let attempt = source.lastAttemptAt {
                            Text("Last attempt \(attempt.formatted(date: .abbreviated, time: .shortened))")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        if let error = source.error {
                            Text(error)
                                .font(.caption)
                                .foregroundStyle(
                                    status == "failed" || status == "stale"
                                        ? Color.red : Color.secondary)
                        }
                    }
                }
                .font(.caption)
            }

            if source.provider == "openrouter" {
                if let values = source.values {
                    OpenRouterRows(values: values, derived: source.derived)
                        .opacity(status == "ok" ? 1 : 0.5)
                } else if status == "ok" || status == "stale" {
                    Text("No values in snapshot")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

struct OpenRouterRows: View {
    let values: ProviderValues
    let derived: Derived?

    private var activityLines: [String] {
        (values.details ?? []).filter { $0.hasPrefix("Activity unavailable") }
    }

    // Request counts need a management key; without one there is nothing to show.
    private var showRequests: Bool {
        derived?.needsManagementKey != true
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("Balance left")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Text(values.balance.map { money($0.amount) } ?? "—")
                    .font(.title3.weight(.semibold))
                    .monospacedDigit()
                Spacer(minLength: 0)
                if let perDay = derived?.spendPerDay, let balance = values.balance {
                    Text("~\(Int(max(balance.amount / perDay, 0))) days · \(money(perDay)) a day")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            if showRequests || !activityLines.isEmpty {
                DisclosureGroup(showRequests ? "Requests" : "Activity") {
                    VStack(alignment: .leading, spacing: 2) {
                        if showRequests {
                            row(
                                "Requests, 7 days",
                                derived?.requestsWeek.map { formatNumber($0.requests) } ?? "—")
                            let month = derived?.requestsMonth
                            let suffix = month?.complete == false ? " (incomplete)" : ""
                            row(
                                "Requests, this month",
                                month.map { formatNumber($0.requests) + suffix } ?? "—")
                        }
                        ForEach(activityLines, id: \.self) { line in
                            Text(line)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                .font(.caption)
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
        .font(.caption)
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
