import SwiftUI

/// The feed: what the prefilter kept, or everything, with why.
struct NewsView: View {
    @StateObject private var model = NewsModel()
    @Environment(\.openURL) private var openURL
    @Environment(\.scenePhase) private var scenePhase
    @State private var visible = false

    var body: some View {
        NavigationStack {
            List {
                if let error = model.errorText {
                    Section { warning("Could not refresh: \(error)") }
                }
                if let error = model.actionErrorText {
                    Section { warning(error) }
                }
                if let response = model.response {
                    content(response)
                }
            }
            .navigationTitle("News")
            .refreshable { await model.refresh() }
        }
        .onAppear {
            visible = true
            Task { await model.load() }
        }
        .onDisappear { visible = false }
        .onChange(of: scenePhase) { old, new in
            if visible, old == .background, new != .background {
                Task { await model.load() }
            }
        }
    }

    @ViewBuilder
    private func content(_ response: NewsResponse) -> some View {
        if !response.enabled {
            Section { Text("News is turned off in Settings.").foregroundStyle(.secondary) }
        } else {
            status(response)
            if response.ai.status != "off" {
                Section {
                    Picker("Show", selection: $model.showAll) {
                        Text("Relevant only").tag(false)
                        Text("All").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .onChange(of: model.showAll) { _, _ in
                        Task { await model.load() }
                    }
                    .listRowInsets(EdgeInsets())
                    .listRowBackground(Color.clear)
                }
            }
            Section {
                if response.items.isEmpty {
                    Text(emptyText(response)).foregroundStyle(.secondary)
                }
                ForEach(response.items) { item in
                    Button {
                        open(item)
                    } label: {
                        NewsRow(item: item, ranked: response.ai.status != "off")
                    }
                    .buttonStyle(.plain)
                    .swipeActions(edge: .leading, allowsFullSwipe: true) {
                        if !item.seen {
                            Button("Read", systemImage: "checkmark") {
                                Task { await model.markSeen(item) }
                            }
                            .tint(.accentColor)
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func status(_ response: NewsResponse) -> some View {
        let failed = response.feeds.filter { $0.status == "failed" || $0.status == "stale" }
        if response.ai.status == "needs_key" || response.ai.status == "failing"
            || response.ai.stale > 0 || !failed.isEmpty {
            Section {
                if response.ai.status == "needs_key" {
                    warning("Not ranked: the prefilter needs a model key. Everything new is shown.")
                } else if response.ai.status == "failing" {
                    warning("The prefilter is failing; \(response.ai.pending) not ranked yet.")
                }
                if response.ai.stale > 0 {
                    Text("\(response.ai.stale) ranked with an earlier prompt.")
                        .foregroundStyle(.secondary)
                    Button("Re-rank with the new prompt") {
                        Task { await model.rerank() }
                    }
                }
                ForEach(failed) { feed in
                    warning("\(feed.name): \(feed.error ?? "not up to date")")
                }
            }
        }
    }

    /// Why the list is empty; "nothing new" only when the feeds were read.
    private func emptyText(_ response: NewsResponse) -> String {
        if response.feeds.isEmpty { return "No feed is set up. Add one in Settings." }
        if response.unreadRelevant == nil { return "No feed has been read yet." }
        if response.feeds.contains(where: { $0.status != "ok" }) {
            return "Nothing to show; not every feed is up to date."
        }
        return model.showAll || response.ai.status == "off" ? "Nothing new yet." : "Nothing relevant."
    }

    private func open(_ item: NewsItem) {
        guard let url = URL(string: item.url), ["http", "https"].contains(url.scheme?.lowercased()) else {
            return
        }
        openURL(url)
        Task { await model.markSeen(item) }
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }
}

private struct NewsRow: View {
    let item: NewsItem
    /// Whether a prompt is set, so that every item should have a verdict.
    let ranked: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(item.title)
                .font(.subheadline.weight(item.seen ? .regular : .semibold))
                .foregroundStyle(item.seen || item.verdict == "drop" ? Color.secondary : Color.primary)
            if let why {
                Text(why)
                    .font(.footnote)
                    .foregroundStyle(item.verdict == "drop" ? Color.secondary : Color.accentColor)
            }
            Text("\(item.source) · \((item.publishedAt ?? item.firstSeenAt).formatted(.relative(presentation: .named)))")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    private var why: String? {
        guard ranked else { return nil }
        guard let reason = item.reason else { return "Not ranked yet" }
        let text = item.verdict == "drop" ? "Filtered out: \(reason)" : reason
        return item.stale ? "\(text) (earlier prompt)" : text
    }
}
