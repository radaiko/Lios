import Foundation

/// One configured feed with its status.
struct ConnectorFeed: Decodable, Identifiable {
    let url: String
    let name: String
    let include: [String]
    let exclude: [String]
    let status: String
    let error: String?
    /// New articles left out at the last fetch that had more than the cap.
    let skipped: Int

    var id: String { url }
}

/// A change to one feed; what is nil stays.
struct FeedChange: Encodable {
    var name: String?
    var include: [String]?
    var exclude: [String]?
}

struct NewsItem: Decodable, Identifiable {
    let id: Int
    let title: String
    let url: String
    let source: String
    let publishedAt: Date?
    let firstSeenAt: Date
    /// "keep", "drop", or nil while unranked.
    let verdict: String?
    let score: Int?
    let reason: String?
    /// Judged under an earlier prompt.
    let stale: Bool
    var seen: Bool

    enum CodingKeys: String, CodingKey {
        case id, title, url, source, verdict, score, reason, stale, seen
        case publishedAt = "published_at"
        case firstSeenAt = "first_seen_at"
    }
}

struct NewsAI: Decodable {
    /// "off" (no prompt), "needs_key", "failing" or "ok".
    let status: String
    let reason: String?
    let pending: Int
    let stale: Int
}

struct NewsResponse: Decodable {
    let enabled: Bool
    let feeds: [ConnectorFeed]
    let ai: NewsAI
    /// Nil while no feed was ever read.
    let unreadRelevant: Int?
    var items: [NewsItem]

    enum CodingKeys: String, CodingKey {
        case enabled, feeds, ai, items
        case unreadRelevant = "unread_relevant"
    }
}

extension ApiClient {
    func fetchNews(all: Bool) async throws -> NewsResponse {
        let path = "/v1/news?filter=\(all ? "all" : "relevant")"
        let data = try await data(for: request(path: path, method: "GET"))
        return try LiosJSON.decoder().decode(NewsResponse.self, from: data)
    }

    func markNewsSeen(_ id: Int) async throws {
        var request = try request(path: "/v1/news/seen", method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["ids": [id]])
        _ = try await data(for: request)
    }

    func rerankNews() async throws {
        var request = try request(path: "/v1/news/rerank", method: "POST")
        request.httpBody = Data()
        _ = try await data(for: request)
    }
}

@MainActor
final class NewsModel: ObservableObject {
    @Published var response: NewsResponse?
    @Published var errorText: String?
    @Published var actionErrorText: String?
    @Published var showAll = false

    private let client = ApiClient()
    /// Items marked seen here, so a load that started earlier cannot make them unread.
    private var markedSeen: Set<String> = []

    func load() async {
        let all = showAll
        do {
            var loaded = try await client.fetchNews(all: all)
            // The filter may have been switched while this was on its way.
            guard all == showAll else { return }
            for index in loaded.items.indices where markedSeen.contains(loaded.items[index].url) {
                loaded.items[index].seen = true
            }
            response = loaded
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }

    func markSeen(_ item: NewsItem) async {
        guard !item.seen else { return }
        if let index = response?.items.firstIndex(where: { $0.id == item.id }) {
            if response?.items[index].seen == true { return }
            response?.items[index].seen = true
        }
        markedSeen.insert(item.url)
        actionErrorText = nil
        do {
            try await client.markNewsSeen(item.id)
        } catch {
            markedSeen.remove(item.url)
            if let index = response?.items.firstIndex(where: { $0.id == item.id }) {
                response?.items[index].seen = false
            }
            actionErrorText = "Could not mark as read: \(error.localizedDescription)"
        }
    }

    func refresh() async {
        actionErrorText = nil
        await load()
    }

    func rerank() async {
        do {
            try await client.rerankNews()
            await load()
        } catch {
            errorText = error.localizedDescription
        }
    }
}
