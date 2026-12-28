import Foundation

struct InfraFinding: Decodable, Identifiable {
    /// The connector id it came from.
    let source: String
    /// "node", "guest", "service", "backup", "storage" or "disk".
    let kind: String
    let name: String
    /// "ok", "warning" or "failed".
    let severity: String
    let detail: String
    let since: Date?
    let observedAt: Date
    /// Problems only: the source was not reached since.
    let outdated: Bool?

    var id: String { "\(source)|\(kind)|\(name)|\(detail)" }

    enum CodingKeys: String, CodingKey {
        case source, kind, name, severity, detail, since, outdated
        case observedAt = "observed_at"
    }
}

struct InfraSource: Decodable, Identifiable {
    let id: String
    let name: String
    /// "ok", "stale", "failed", "not_connected", "pending", "not_configured" or "disabled".
    let status: String
    let error: String?
    let fetchedAt: Date?

    enum CodingKeys: String, CodingKey {
        case id, name, status, error
        case fetchedAt = "fetched_at"
    }

    /// Set up, and its answer is not current.
    var unreached: Bool { !["ok", "not_configured", "disabled"].contains(status) }
}

struct InfraCounts: Decodable {
    /// Failed and warning.
    let open: Int
    let failed: Int
    let warning: Int
    let ok: Int
    /// Sources that are set up, and of those the ones without a current answer.
    let configured: Int
    let unreached: Int
}

struct InfraResponse: Decodable {
    let sources: [InfraSource]
    /// Failed first.
    let problems: [InfraFinding]
    /// Only from sources with a current answer.
    let healthy: [InfraFinding]
    let counts: InfraCounts

    func sourceName(_ id: String) -> String {
        sources.first { $0.id == id }?.name ?? id
    }
}

extension ApiClient {
    func fetchInfrastructure() async throws -> InfraResponse {
        let data = try await data(for: request(path: "/v1/infrastructure", method: "GET"))
        return try LiosJSON.decoder().decode(InfraResponse.self, from: data)
    }
}

@MainActor
final class InfraModel: ObservableObject {
    @Published var response: InfraResponse?
    @Published var errorText: String?

    private let client = ApiClient()

    func load() async {
        do {
            response = try await client.fetchInfrastructure()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }
}
