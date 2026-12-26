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
    func fetchLatest() async throws -> LatestResponse {
        let base = LiosConfig.serverUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        let token = LiosConfig.token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !base.isEmpty, !token.isEmpty, let url = URL(string: base + "/v1/ai-usage/latest") else {
            throw ApiError.notConfigured
        }
        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.timeoutInterval = 15

        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw ApiError.invalidResponse
        }
        guard (200...299).contains(http.statusCode) else {
            throw ApiError.server(http.statusCode)
        }
        return try LiosJSON.decoder().decode(LatestResponse.self, from: data)
    }
}
