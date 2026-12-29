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

// MARK: - Total of T3 and Hermes

extension T3UsageResponse {
    /// Both sources summed for the "Total usage" section. A model used by both is one
    /// row, and its second line names the sources instead of a provider.
    static func total(t3: T3UsageResponse, hermes: T3UsageResponse) -> T3UsageResponse {
        let sources = [("T3", t3), ("Hermes", hermes)]
        func period(_ pick: (T3UsagePeriods) -> T3UsagePeriod?) -> T3UsagePeriod {
            T3UsagePeriod.total(
                sources.compactMap { name, response in
                    response.periods.flatMap(pick).map { (name, $0) }
                })
        }
        return T3UsageResponse(
            generatedAt: t3.generatedAt,
            periods: T3UsagePeriods(
                today: period { $0.today },
                sevenDays: period { $0.sevenDays },
                thirtyDays: period { $0.thirtyDays }
            ),
            // One machine can report both, so the name says which upload is meant.
            machines: sources.flatMap { name, response in
                (response.machines ?? []).map {
                    T3Machine(
                        name: "\($0.name) (\(name))", lastUploadedAt: $0.lastUploadedAt,
                        stale: $0.stale)
                }
            }
        )
    }
}

extension T3UsagePeriod {
    /// Estimated if any part is; "LiteLLM spend" only if every part with a cost is.
    fileprivate static func totalCostSource(_ rows: [T3ModelUsage]) -> String? {
        if rows.contains(where: { $0.costSource == "litellm_estimated" }) {
            return "litellm_estimated"
        }
        let priced = rows.filter { $0.costSource != nil || ($0.costUsd ?? 0) > 0 }
        return !priced.isEmpty && priced.allSatisfy { $0.costSource == "litellm_spend" }
            ? "litellm_spend" : nil
    }

    fileprivate static func total(_ parts: [(source: String, period: T3UsagePeriod)])
        -> T3UsagePeriod
    {
        // Nil when no source has the value, so that it shows as "—" and not as 0.
        func sum(_ values: [Double?]) -> Double? {
            let known = values.compactMap { $0 }
            return known.isEmpty ? nil : known.reduce(0, +)
        }
        // Token counts come from the server unbounded: cap them instead of trapping.
        func sum(_ values: [Int?]) -> Int? {
            let known = values.compactMap { $0 }
            return known.isEmpty
                ? nil
                : known.reduce(0) { total, value in
                    let (result, overflow) = total.addingReportingOverflow(value)
                    return overflow ? Int.max : result
                }
        }
        let periods = parts.map(\.period)

        // T3 names a LiteLLM alias "litellm/x", Hermes usually "x".
        let rows = parts.flatMap { part in
            (part.period.models ?? []).map { (source: part.source, usage: $0) }
        }
        let byModel = Dictionary(grouping: rows) { row in
            let name = row.usage.model
            return name.hasPrefix("litellm/") ? String(name.dropFirst("litellm/".count)) : name
        }
        let models = byModel.map { name, rows in
            T3ModelUsage(
                provider: ["T3", "Hermes"]
                    .filter { source in rows.contains { $0.source == source } }
                    .joined(separator: " · "),
                model: name,
                tokens: sum(rows.map(\.usage.tokens)),
                costUsd: sum(rows.map(\.usage.costUsd)),
                unpricedTokens: sum(rows.map(\.usage.unpricedTokens)),
                costSource: totalCostSource(rows.map(\.usage))
            )
        }
        // The server's order: cost, then tokens, then name.
        .sorted {
            let left = ($0.costUsd ?? 0, $0.tokens ?? 0)
            let right = ($1.costUsd ?? 0, $1.tokens ?? 0)
            return left == right ? $0.model < $1.model : left > right
        }

        return T3UsagePeriod(
            sinceDay: periods.first?.sinceDay,
            untilDay: periods.first?.untilDay,
            tokens: sum(periods.map(\.displayTokens)),
            totalTokens: nil,
            outputTokens: sum(periods.map(\.outputTokens)),
            costUsd: sum(periods.map(\.costUsd)),
            costIncomplete: periods.contains { $0.costIncomplete == true },
            unpricedTokens: sum(periods.map(\.unpricedTokens)),
            models: models
        )
    }
}
