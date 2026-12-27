import Foundation

enum ApiError: LocalizedError {
    case notConfigured
    case invalidResponse
    case server(Int)

    var errorDescription: String? {
        switch self {
        case .notConfigured:
            return "Server URL or token is not set."
        case .invalidResponse:
            return "The server response could not be read."
        case .server(let code):
            return "The server answered HTTP \(code)."
        }
    }
}

struct LiosConfig {
    static let serverUrlKey = "lios.serverUrl"
    static let tokenKey = "lios.token"

    static var serverUrl: String {
        get { UserDefaults.standard.string(forKey: serverUrlKey) ?? "" }
        set { UserDefaults.standard.set(newValue, forKey: serverUrlKey) }
    }

    static var token: String {
        get { UserDefaults.standard.string(forKey: tokenKey) ?? "" }
        set { UserDefaults.standard.set(newValue, forKey: tokenKey) }
    }
}

struct ApiClient {
    private func request(path: String, method: String) throws -> URLRequest {
        let base = LiosConfig.serverUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        let token = LiosConfig.token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !base.isEmpty, !token.isEmpty, let url = URL(string: base + path) else {
            throw ApiError.notConfigured
        }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.timeoutInterval = 15
        return request
    }

    private func data(for request: URLRequest) async throws -> Data {
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw ApiError.invalidResponse
        }
        guard (200...299).contains(http.statusCode) else {
            throw ApiError.server(http.statusCode)
        }
        return data
    }

    func fetchLatest() async throws -> LatestResponse {
        let request = try request(path: "/v1/ai-usage/latest", method: "GET")
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(LatestResponse.self, from: data)
    }

    func startClaudeConnect() async throws -> ClaudeConnectStart {
        var request = try request(path: "/v1/claude/connect", method: "POST")
        request.httpBody = Data()
        // The server waits for Claude Code to start.
        request.timeoutInterval = 30
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(ClaudeConnectStart.self, from: data)
    }

    func submitClaudeCode(_ code: String, flowId: String) async throws -> CodexConnectStatus {
        let encoded = flowId.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? flowId
        var request = try request(path: "/v1/claude/connect/\(encoded)/code", method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["code": code])
        // Covers the sign-in and the first usage fetch.
        request.timeoutInterval = 90
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(CodexConnectStatus.self, from: data)
    }

    func startCodexConnect() async throws -> CodexConnectStart {
        var request = try request(path: "/v1/codex/connect", method: "POST")
        request.httpBody = Data()
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(CodexConnectStart.self, from: data)
    }

    func pollCodexConnect(flowId: String) async throws -> CodexConnectStatus {
        let encoded = flowId.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? flowId
        let request = try request(path: "/v1/codex/connect/\(encoded)", method: "GET")
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(CodexConnectStatus.self, from: data)
    }

    func fetchHealthLatest() async throws -> HealthResponse {
        let request = try request(path: "/v1/health/latest", method: "GET")
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(HealthResponse.self, from: data)
    }

    func uploadHealth(
        _ measurements: [HealthUploadItem],
        deletedIds: [String]
    ) async throws -> HealthUploadResponse {
        var request = try request(path: "/v1/uploads/health", method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try LiosJSON.encoder().encode(
            HealthUploadRequest(measurements: measurements, deletedIds: deletedIds)
        )
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(HealthUploadResponse.self, from: data)
    }
}
