import SwiftUI

extension ApiClient {
    func fetchMail(since: String?) async throws -> MailResponse {
        var path = "/v1/mail"
        if let since {
            var allowed = CharacterSet.urlQueryAllowed
            allowed.remove(charactersIn: "+&=")
            path += "?since=\(since.addingPercentEncoding(withAllowedCharacters: allowed) ?? since)"
        }
        let data = try await data(for: request(path: path, method: "GET"))
        return try LiosJSON.decoder().decode(MailResponse.self, from: data)
    }

    private func postMail(_ path: String, _ body: [String: Any]) async throws -> Data {
        var request = try request(path: path, method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: body)
        return try await data(for: request)
    }

    func markMailOpened(seenUntil: String) async throws {
        _ = try await postMail("/v1/mail/opened", ["seen_until": seenUntil])
    }

    func markMailRead(_ item: MailItem) async throws -> String? {
        let data = try await postMail(
            "/v1/mail/read",
            ["items": [["account": item.account, "email_id": item.emailId]]]
        )
        return try LiosJSON.decoder().decode(MailReadResponse.self, from: data).items.first?.readState
    }

    func actOnMail(_ item: MailItem, action: MailAction) async throws {
        _ = try await postMail(
            "/v1/mail/action",
            ["action": action.rawValue, "items": [["account": item.account, "email_id": item.emailId]]]
        )
    }

    func correctMailBucket(_ item: MailItem, to bucket: MailBucket) async throws {
        _ = try await postMail(
            "/v1/mail/bucket",
            ["account": item.account, "email_id": item.emailId, "bucket": bucket.rawValue]
        )
    }
}

enum MailAction: String {
    case archive
    case delete
}

@MainActor
final class MailModel: ObservableObject {
    @Published var response: MailResponse?
    @Published var errorText: String?
    @Published var actionErrorText: String?
    @Published var isLoading = false

    private let client = ApiClient()
    /// Whether loading counts as the owner having seen the list.
    private let marksOpened: Bool

    init(marksOpened: Bool = true) {
        self.marksOpened = marksOpened
    }

    /// "New" is counted from here for the whole visit; `nil` until the first load.
    private var visitSince: String?

    /// Opening the screen starts a visit: count from the last one, then record this one.
    func open() async {
        visitSince = nil
        await load()
    }

    func load() async {
        isLoading = true
        defer { isLoading = false }
        do {
            let loaded = try await client.fetchMail(since: visitSince)
            response = loaded
            errorText = nil
            // Without a visit the server keeps counting from the last one.
            guard marksOpened else { return }
            // Before the very first visit everything counts as new.
            visitSince = loaded.since ?? "1970-01-01T00:00:00Z"
            try await client.markMailOpened(seenUntil: loaded.generatedAt)
        } catch {
            errorText = error.localizedDescription
        }
    }

    func markRead(_ item: MailItem) async {
        guard item.readState != "read", item.readState != "pending" else { return }
        do {
            if let state = try await client.markMailRead(item) {
                update(item.id) { $0.readState = state }
            }
            actionErrorText = nil
        } catch {
            actionErrorText = "Could not mark as read: \(error.localizedDescription)"
        }
    }

    /// The mail leaves the list at once. If the mail server then refuses, it comes back
    /// with a note at the next refresh.
    func act(_ item: MailItem, _ action: MailAction) async {
        do {
            try await client.actOnMail(item, action: action)
            response?.items.removeAll { $0.id == item.id }
            actionErrorText = nil
            await load()
        } catch {
            actionErrorText = "Could not \(action.rawValue) the mail: \(error.localizedDescription)"
        }
    }

    func correct(_ item: MailItem, to bucket: MailBucket) async {
        do {
            try await client.correctMailBucket(item, to: bucket)
            actionErrorText = nil
            await load()
        } catch {
            actionErrorText = "Could not change the category: \(error.localizedDescription)"
        }
    }

    private func update(_ id: String, _ change: (inout MailItem) -> Void) {
        guard let index = response?.items.firstIndex(where: { $0.id == id }) else { return }
        change(&response!.items[index])
    }
}

struct MailView: View {
    @StateObject private var model = MailModel()
    @Environment(\.scenePhase) private var scenePhase
    @State private var path: [String] = []
    @State private var visible = false

    var body: some View {
        NavigationStack(path: $path) {
            List {
                if let errorText = model.errorText {
                    Section { warning("Could not refresh: \(errorText)") }
                }
                if let response = model.response {
                    content(response)
                } else if model.isLoading {
                    Section { ProgressView() }
                } else if model.errorText == nil {
                    Section {
                        Text("No mail yet. Set the server URL and token in Settings, then pull to refresh.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .refreshable { await model.load() }
            .navigationDestination(for: String.self) { id in
                MailDetailView(model: model, id: id)
            }
        }
        // On the stack, not the list: returning from a mail is not a new visit.
        .onAppear {
            visible = true
            Task { await model.open() }
        }
        .onDisappear { visible = false }
        .onChange(of: scenePhase) { old, new in
            if visible, old == .background, new != .background {
                Task { await model.open() }
            }
        }
    }

    @ViewBuilder
    private func content(_ response: MailResponse) -> some View {
        Section {
            countRow(response)
        } footer: {
            if response.counts == nil {
                Text("No account has been fetched yet, so there is nothing to count.")
            } else if !response.complete {
                Text("Not every account is up to date; the counts may be missing mail.")
            }
        }

        if response.accounts.isEmpty {
            Section {
                Text(response.enabled
                    ? "No mail account is switched on. See Settings → Connectors → Mail."
                    : "Mail is switched off in Settings → Connectors.")
                    .foregroundStyle(.secondary)
            }
        }
        let problems = response.accounts.filter { $0.status != "ok" }
        if !problems.isEmpty || (response.enabled && response.classifier.status != "ok") {
            Section {
                ForEach(problems) { account in
                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Text(account.account)
                            Spacer()
                            StatusBadge(status: account.status)
                        }
                        if let reason = account.reason {
                            Text(reason)
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                        if let fetched = account.lastSuccessAt {
                            Text("Last fetched \(fetched.formatted(date: .abbreviated, time: .shortened))")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
                if response.enabled, response.classifier.status != "ok" {
                    warning("Sorting is not working: \(response.classifier.reason ?? response.classifier.status)")
                }
            }
        }

        if let error = model.actionErrorText {
            Section { warning(error) }
        }

        Section {
            if response.items.isEmpty {
                // "No mail" only when every account was actually read.
                Text(response.complete ? "No mail." : "No mail to show.")
                    .foregroundStyle(.secondary)
            }
            ForEach(response.items) { item in
                NavigationLink(value: item.id) {
                    MailRow(item: item)
                }
                // No full swipe: a mail should not go by accident.
                .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                    Button("Delete", systemImage: "trash", role: .destructive) {
                        Task { await model.act(item, .delete) }
                    }
                    Button("Archive", systemImage: "archivebox") {
                        Task { await model.act(item, .archive) }
                    }
                    .tint(.indigo)
                }
            }
        }
    }

    private func countRow(_ response: MailResponse) -> some View {
        // Counts the list below. The server's counts are of new mail only.
        let listed = Dictionary(grouping: response.items, by: \.bucket).mapValues(\.count)
        let unclassified = listed[MailBucket.unclassified.rawValue] ?? 0
        let buckets = MailBucket.choices + (unclassified > 0 ? [.unclassified] : [])
        return HStack(alignment: .top) {
            ForEach(buckets) { bucket in
                VStack(spacing: 2) {
                    Text(response.counts == nil ? "—" : "\(listed[bucket.rawValue] ?? 0)")
                        .font(.title2.bold())
                        .monospacedDigit()
                    Text(bucket.title)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity)
                .accessibilityElement(children: .combine)
            }
        }
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }
}

struct MailRow: View {
    let item: MailItem

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                if item.isNew, item.readState != "read" {
                    Circle()
                        .fill(.blue)
                        .frame(width: 8, height: 8)
                        .accessibilityLabel("New")
                }
                Text(item.sender)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Spacer()
                Text(item.receivedAt.formatted(date: .abbreviated, time: .omitted))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Text(item.subject.isEmpty ? "(no subject)" : item.subject)
                .lineLimit(2)
            HStack {
                Text("\(item.account) · \(MailBucket(rawValue: item.bucket)?.title ?? item.bucket)")
                if item.readState == "failed" {
                    Text("· not marked read").foregroundStyle(.orange)
                }
                if let action = item.failedAction {
                    Text("· \(action) failed").foregroundStyle(.orange)
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
        }
    }
}

struct MailDetailView: View {
    @ObservedObject var model: MailModel
    @Environment(\.dismiss) private var dismiss
    let id: String

    private var item: MailItem? {
        model.response?.items.first { $0.id == id }
    }

    var body: some View {
        List {
            if let item {
                Section {
                    Text(item.subject.isEmpty ? "(no subject)" : item.subject)
                        .font(.headline)
                    LabeledContent("From", value: item.sender)
                    LabeledContent("Account", value: item.account)
                    LabeledContent("Date", value: item.receivedAt.formatted(date: .abbreviated, time: .shortened))
                }
                Section {
                    Text(item.snippet ?? "No preview yet.")
                        .foregroundStyle(item.snippet == nil ? .secondary : .primary)
                } footer: {
                    Text("Only the beginning of the mail is kept.")
                }
                Section {
                    Picker("Category", selection: category(item)) {
                        ForEach(MailBucket.choices) { Text($0.title).tag($0) }
                        if item.bucket == MailBucket.unclassified.rawValue {
                            Text(MailBucket.unclassified.title).tag(MailBucket.unclassified)
                        }
                    }
                    readState(item)
                }
                Section {
                    Button("Archive", systemImage: "archivebox") { act(item, .archive) }
                    Button("Delete", systemImage: "trash", role: .destructive) { act(item, .delete) }
                        .foregroundStyle(.red)
                } footer: {
                    Text("Deleting moves the mail to the Trash of its account.")
                }
                if let error = model.actionErrorText {
                    Section {
                        Label(error, systemImage: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                    }
                }
            } else {
                Text("This mail is no longer in the list.")
                    .foregroundStyle(.secondary)
            }
        }
        .task {
            if let item { await model.markRead(item) }
        }
    }

    private func act(_ item: MailItem, _ action: MailAction) {
        dismiss()
        Task { await model.act(item, action) }
    }

    private func category(_ item: MailItem) -> Binding<MailBucket> {
        Binding(
            get: { MailBucket(rawValue: item.bucket) ?? .unclassified },
            set: { bucket in
                guard bucket != .unclassified else { return }
                Task { await model.correct(item, to: bucket) }
            }
        )
    }

    @ViewBuilder
    private func readState(_ item: MailItem) -> some View {
        switch item.readState {
        case "read":
            Text("Marked as read in the mailbox.")
                .foregroundStyle(.secondary)
        case "pending":
            Text("Will be marked as read at the next sync.")
                .foregroundStyle(.secondary)
        case "failed":
            Label("Marking as read failed.", systemImage: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
            Button("Try again") {
                Task { await model.markRead(item) }
            }
        default:
            Button("Mark as read") {
                Task { await model.markRead(item) }
            }
        }
    }
}
