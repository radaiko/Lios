import Foundation

struct T3ModelUsage: Decodable, Identifiable {
    let provider: String
    let model: String
    let tokens: Int?
    let costUsd: Double?
    let unpricedTokens: Int?
    let costSource: String?

    var id: String { "\(provider)/\(model)" }

    enum CodingKeys: String, CodingKey {
        case provider
        case model
        case tokens
        case costUsd = "cost_usd"
        case unpricedTokens = "unpriced_tokens"
        case costSource = "cost_source"
    }
}

struct T3UsagePeriod: Decodable {
    let sinceDay: String?
    let untilDay: String?
    let tokens: Int?
    let totalTokens: Int?
    let outputTokens: Int?
    let costUsd: Double?
    let costIncomplete: Bool?
    let unpricedTokens: Int?
    let models: [T3ModelUsage]?

    var displayTokens: Int? { tokens ?? totalTokens }

    enum CodingKeys: String, CodingKey {
        case sinceDay = "since_day"
        case untilDay = "until_day"
        case tokens
        case totalTokens = "total_tokens"
        case outputTokens = "output_tokens"
        case costUsd = "cost_usd"
        case costIncomplete = "cost_incomplete"
        case unpricedTokens = "unpriced_tokens"
        case models
    }
}

struct T3UsagePeriods: Decodable {
    let today: T3UsagePeriod?
    let sevenDays: T3UsagePeriod?
    let thirtyDays: T3UsagePeriod?

    enum CodingKeys: String, CodingKey {
        case today
        case sevenDays = "7_days"
        case thirtyDays = "30_days"
    }
}

struct T3Machine: Decodable, Identifiable {
    let name: String
    let lastUploadedAt: Date?
    let stale: Bool?

    var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name
        case lastUploadedAt = "last_uploaded_at"
        case stale
    }
}

struct T3UsageResponse: Decodable {
    let generatedAt: Date?
    let periods: T3UsagePeriods?
    let machines: [T3Machine]?

    enum CodingKeys: String, CodingKey {
        case generatedAt = "generated_at"
        case periods
        case machines
    }
}
