import Foundation

struct DocumentItem: Decodable, Identifiable {
    let id: Int
    let title: String
    let correspondent: String?
    let documentType: String?
    let tags: [String]
    /// The date on the document, "yyyy-MM-dd".
    let created: String?
    let addedAt: Date
    let snippet: String
    /// Nil while unclassified.
    let needsAction: Bool?
    let reason: String?
    let actions: [String]
    /// Not opened yet.
    var new: Bool
    /// The document in Paperless, when its web address is set.
    let url: String?

    enum CodingKeys: String, CodingKey {
        case id, title, correspondent, tags, created, snippet, reason, actions, new, url
        case documentType = "document_type"
        case addedAt = "added_at"
        case needsAction = "needs_action"
    }

    var name: String { title.isEmpty ? "Untitled" : title }

    /// The document's own date for reading; the added date without one.
    var dateText: String {
        let parser = DateFormatter()
        parser.locale = Locale(identifier: "en_US_POSIX")
        parser.dateFormat = "yyyy-MM-dd"
        let date = created.flatMap { parser.date(from: $0) } ?? addedAt
        return date.formatted(date: .abbreviated, time: .omitted)
    }
}

struct DocumentSource: Decodable {
    /// "ok", "stale", "failed", "not_connected" or "pending".
    let status: String
    let error: String?
}

struct DocumentAI: Decodable {
    /// "off" (no prompt), "needs_key", "failing" or "ok".
    let status: String
    let pending: Int
}

struct DocumentsResponse: Decodable {
    let enabled: Bool
    let source: DocumentSource
    let ai: DocumentAI
    /// Nil while the server was never read.
    var newCount: Int?
    var needsActionCount: Int?
    var items: [DocumentItem]

    enum CodingKeys: String, CodingKey {
        case enabled, source, ai, items
        case newCount = "new_count"
        case needsActionCount = "needs_action_count"
    }
}

extension ApiClient {
    func fetchDocuments() async throws -> DocumentsResponse {
        let data = try await data(for: request(path: "/v1/documents", method: "GET"))
        return try LiosJSON.decoder().decode(DocumentsResponse.self, from: data)
    }

    func markDocumentSeen(_ id: Int) async throws {
        var request = try request(path: "/v1/documents/seen", method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["ids": [id]])
        _ = try await data(for: request)
    }
}

@MainActor
final class DocumentsModel: ObservableObject {
    @Published var response: DocumentsResponse?
    @Published var errorText: String?

    private let client = ApiClient()

    func load() async {
        do {
            response = try await client.fetchDocuments()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }

    func markSeen(_ id: Int) async {
        guard let index = response?.items.firstIndex(where: { $0.id == id }),
              response?.items[index].new == true else { return }
        do {
            try await client.markDocumentSeen(id)
            await load()
        } catch {
            errorText = error.localizedDescription
        }
    }
}
