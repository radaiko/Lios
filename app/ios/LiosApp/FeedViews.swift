import SwiftUI

/// The news feeds: one row each, and adding another.
struct FeedSections: View {
    @Binding var connector: ConnectorInfo
    let feeds: [ConnectorFeed]
    @State private var newUrl = ""
    @State private var newName = ""
    @State private var isSaving = false
    @State private var errorText: String?

    private let client = ApiClient()

    var body: some View {
        Section {
            ForEach(feeds) { feed in
                NavigationLink {
                    FeedView(connector: $connector, feed: feed)
                } label: {
                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Text(feed.name)
                            Spacer()
                            StatusBadge(status: feed.status)
                        }
                        if let error = feed.error {
                            Text(error).font(.footnote).foregroundStyle(.secondary)
                        }
                    }
                }
                .swipeActions {
                    Button("Remove", role: .destructive) {
                        Task { await apply([feed.url: nil]) }
                    }
                }
            }
        } header: {
            Text("Feeds")
        } footer: {
            Text("RSS or Atom. Swipe to remove a feed.")
        }

        Section {
            TextField("Feed URL", text: $newUrl)
                .keyboardType(.URL)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
            TextField("Display name", text: $newName)
            Button("Add feed") {
                Task {
                    let url = newUrl.trimmingCharacters(in: .whitespacesAndNewlines)
                    if await apply([url: FeedChange(name: newName)]) {
                        newUrl = ""
                        newName = ""
                    }
                }
            }
            .disabled(isSaving || newUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            if let errorText {
                Text(errorText).foregroundStyle(.red)
            }
        } header: {
            Text("New feed")
        } footer: {
            Text("What the feed already holds is not shown; only what comes after.")
        }
    }

    @discardableResult
    private func apply(_ change: [String: FeedChange?]) async -> Bool {
        isSaving = true
        defer { isSaving = false }
        do {
            connector = try await client.updateConnector(connector.id, change: ConnectorChange(feeds: change))
            errorText = nil
            return true
        } catch {
            errorText = error.localizedDescription
            return false
        }
    }
}

/// One feed: its name and word filter.
struct FeedView: View {
    @Binding var connector: ConnectorInfo
    let feed: ConnectorFeed
    @State private var name: String
    @State private var include: String
    @State private var exclude: String
    @State private var isSaving = false
    @State private var errorText: String?
    @Environment(\.dismiss) private var dismiss

    private let client = ApiClient()

    init(connector: Binding<ConnectorInfo>, feed: ConnectorFeed) {
        _connector = connector
        self.feed = feed
        _name = State(initialValue: feed.name)
        _include = State(initialValue: feed.include.joined(separator: "\n"))
        _exclude = State(initialValue: feed.exclude.joined(separator: "\n"))
    }

    var body: some View {
        Form {
            Section("Name") {
                TextField("Display name", text: $name)
            }
            Section {
                words("One word or phrase per line", $include)
            } header: {
                Text("Include words")
            } footer: {
                Text("If there are any, only items with one of them are taken.")
            }
            Section {
                words("One word or phrase per line", $exclude)
            } header: {
                Text("Exclude words")
            } footer: {
                Text("Items with one of these are left out. Both apply to new items.")
            }
            Section {
                Text(feed.url).font(.footnote).foregroundStyle(.secondary).textSelection(.enabled)
                Button("Save") {
                    Task {
                        await apply(FeedChange(name: name, include: lines(include), exclude: lines(exclude)))
                    }
                }
                Button("Remove feed", role: .destructive) {
                    Task { await apply(nil) }
                }
                if let errorText {
                    Text(errorText).foregroundStyle(.red)
                }
            }
        }
        .disabled(isSaving)
        .navigationTitle(feed.name)
        .navigationBarTitleDisplayMode(.inline)
    }

    private func words(_ prompt: String, _ text: Binding<String>) -> some View {
        TextField(prompt, text: text, axis: .vertical)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
    }

    private func lines(_ text: String) -> [String] {
        text.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
    }

    private func apply(_ change: FeedChange?) async {
        isSaving = true
        defer { isSaving = false }
        do {
            var update = ConnectorChange()
            update.feeds.updateValue(change, forKey: feed.url)
            connector = try await client.updateConnector(connector.id, change: update)
            dismiss()
        } catch {
            errorText = error.localizedDescription
        }
    }
}
