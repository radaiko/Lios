import Foundation

struct Money: Decodable {
    let amount: Double
    let currency: String
}

struct UsageWindow: Decodable, Identifiable {
    let label: String
    let usedPercent: Double?
    let remainingPercent: Double?
    let used: Double?
    let limit: Double?
    let remaining: Double?
    let unit: String?
    let resetsAt: Date?
    let resetsText: String?
    let scope: String?

    var id: String { label }

    enum CodingKeys: String, CodingKey {
        case label
        case usedPercent = "used_percent"
        case remainingPercent = "remaining_percent"
        case used
        case limit
        case remaining
        case unit
        case resetsAt = "resets_at"
        case resetsText = "resets_text"
        case scope
    }
}

struct ProviderValues: Decodable {
    let provider: String
    let plan: String?
    let windows: [UsageWindow]
    let balance: Money?
    let spendToday: Money?
    let spendThisWeek: Money?
    let spendThisMonth: Money?
    let totalUsage: Double?
    let totalCredits: Double?
    let details: [String]?

    enum CodingKeys: String, CodingKey {
        case provider
        case plan
        case windows
        case balance
        case spendToday = "spend_today"
        case spendThisWeek = "spend_this_week"
        case spendThisMonth = "spend_this_month"
        case totalUsage = "total_usage"
        case totalCredits = "total_credits"
        case details
    }
}

struct DerivedSpend: Decodable {
    let amount: Double
    let currency: String
    let baselineAt: Date?
    let approximate: Bool?

    enum CodingKeys: String, CodingKey {
        case amount
        case currency
        case baselineAt = "baseline_at"
        case approximate
    }
}

struct DailyUsage: Decodable, Identifiable {
    let date: String
    let requests: Int
    let tokens: Int

    var id: String { date }
}

struct DerivedWeek: Decodable {
    let from: String
    let to: String
    let requests: Int
    let tokens: Int
}

struct DerivedRequests: Decodable {
    let from: String
    let to: String
    let requests: Int
    let complete: Bool?
}

struct Limit: Decodable {
    let label: String
    let usedPercent: Double
    let resetsAt: Date?
    /// Share of the window that had passed when the value was read, 0 to 1.
    let elapsed: Double?
    /// "on_track", "will_hit", "limit_reached" or "too_early".
    let outlook: String?
    let projectedPercent: Double?
    let hitsAt: Date?
    /// Where the projection ends: share of the window, percent.
    let projection: [Double]?

    enum CodingKeys: String, CodingKey {
        case label
        case usedPercent = "used_percent"
        case resetsAt = "resets_at"
        case elapsed
        case outlook
        case projectedPercent = "projected_percent"
        case hitsAt = "hits_at"
        case projection
    }
}

struct OverviewProvider: Decodable, Identifiable {
    let provider: String
    let current: Bool
    let session: Limit?
    let week: Limit?
    let extra: [Limit]
    let history: [[Double]]

    var id: String { provider }
}

struct Recommendation: Decodable {
    /// "fine", "both_fine", "use", "running_out", "both_running_out", "blocked" or
    /// "both_blocked".
    let advice: String
    let provider: String
    let other: String?
    let window: String?
    let at: Date?
}

struct Overview: Decodable {
    let providers: [OverviewProvider]
    let recommendation: Recommendation?
}

struct Derived: Decodable {
    let spendPerDay: Double?
    let accountSpendToday: DerivedSpend?
    let needsManagementKey: Bool?
    let requestsWeek: DerivedRequests?
    let requestsMonth: DerivedRequests?
    let today: DailyUsage?
    let last7Days: DerivedWeek?
    let daily: [DailyUsage]?

    enum CodingKeys: String, CodingKey {
        case spendPerDay = "spend_per_day"
        case accountSpendToday = "account_spend_today"
        case needsManagementKey = "needs_management_key"
        case requestsWeek = "requests_week"
        case requestsMonth = "requests_month"
        case today
        case last7Days = "last_7_days"
        case daily
    }
}

struct Source: Decodable, Identifiable {
    let provider: String
    let status: String
    let fetchedAt: Date?
    let lastAttemptAt: Date?
    let error: String?
    let values: ProviderValues?
    let derived: Derived?

    var id: String { provider }

    enum CodingKeys: String, CodingKey {
        case provider
        case status
        case fetchedAt = "fetched_at"
        case lastAttemptAt = "last_attempt_at"
        case error
        case values
        case derived
    }

    var displayName: String {
        switch provider {
        case "openrouter": return "OpenRouter"
        case "claude": return "Claude"
        case "codex": return "Codex"
        default: return provider.capitalized
        }
    }
}

struct LatestResponse: Decodable {
    let generatedAt: Date
    let staleAfterSeconds: Int
    let overview: Overview
    let sources: [Source]

    enum CodingKeys: String, CodingKey {
        case generatedAt = "generated_at"
        case staleAfterSeconds = "stale_after_seconds"
        case overview
        case sources
    }
}

struct ClaudeConnectStart: Decodable {
    let flowId: String
    let verificationUrl: String

    enum CodingKeys: String, CodingKey {
        case flowId = "flow_id"
        case verificationUrl = "verification_url"
    }
}

struct CodexConnectStart: Decodable {
    let flowId: String
    let verificationUrl: String
    let userCode: String
    let intervalSeconds: Int
    let expiresInSeconds: Int

    enum CodingKeys: String, CodingKey {
        case flowId = "flow_id"
        case verificationUrl = "verification_url"
        case userCode = "user_code"
        case intervalSeconds = "interval_seconds"
        case expiresInSeconds = "expires_in_seconds"
    }
}

struct CodexConnectStatus: Decodable {
    let status: String
    let verificationUrl: String?
    let userCode: String?
    let intervalSeconds: Int?
    let error: String?

    enum CodingKeys: String, CodingKey {
        case status
        case verificationUrl = "verification_url"
        case userCode = "user_code"
        case intervalSeconds = "interval_seconds"
        case error
    }
}

struct HealthMeasurement: Decodable {
    let value: Double
    let unit: String
    let measuredAt: Date

    enum CodingKeys: String, CodingKey {
        case value
        case unit
        case measuredAt = "measured_at"
    }
}

struct HealthChange: Decodable {
    let delta: Double
    let from: HealthMeasurement
    let to: HealthMeasurement
}

struct HealthChanges: Decodable {
    let today: HealthChange?
    let sevenDays: HealthChange?
    let thirtyDays: HealthChange?
    let longer: HealthChange?

    enum CodingKeys: String, CodingKey {
        case today
        case sevenDays = "7_days"
        case thirtyDays = "30_days"
        case longer
    }
}

struct SleepNight: Decodable, Identifiable {
    /// The date of waking up.
    let date: String
    /// Minutes after noon of the day before.
    let bedOffset: Int
    let wakeOffset: Int
    let asleepMinutes: Int
    let deepMinutes: Int?
    let remMinutes: Int?
    /// 0 to 100; nil for a night too short to score, or from an older server.
    let score: Int?

    var id: String { date }

    enum CodingKeys: String, CodingKey {
        case date
        case bedOffset = "bed_offset"
        case wakeOffset = "wake_offset"
        case asleepMinutes = "asleep_minutes"
        case deepMinutes = "deep_minutes"
        case remMinutes = "rem_minutes"
        case score
    }
}

struct UsualNight: Decodable {
    let bedOffset: Int
    let wakeOffset: Int
    let asleepMinutes: Int

    enum CodingKeys: String, CodingKey {
        case bedOffset = "bed_offset"
        case wakeOffset = "wake_offset"
        case asleepMinutes = "asleep_minutes"
    }
}

struct SleepSummary: Decodable {
    let nights: [SleepNight]
    let lastNight: SleepNight?
    let usual: UsualNight?

    enum CodingKeys: String, CodingKey {
        case nights
        case lastNight = "last_night"
        case usual
    }
}

struct StepsSummary: Decodable {
    let today: Int?
    let asOf: Date?
    let usualByNow: Int?
    let usualTotal: Int?
    /// [hour of the day, steps so far]
    let todayCurve: [[Double]]
    let usualCurve: [[Double]]

    enum CodingKeys: String, CodingKey {
        case today
        case asOf = "as_of"
        case usualByNow = "usual_by_now"
        case usualTotal = "usual_total"
        case todayCurve = "today_curve"
        case usualCurve = "usual_curve"
    }
}

struct WeightTrend: Decodable {
    let delta: Double
    let days: Int
}

struct HealthTrendPoint: Decodable, Identifiable {
    let date: String
    let value: Double
    let smoothed: Double?
    let measuredAt: Date

    var id: String { date }

    enum CodingKeys: String, CodingKey {
        case date
        case value
        case smoothed
        case measuredAt = "measured_at"
    }
}

/// Which parts of the Health tab are shown (Settings). Display only, uploads are not affected.
enum HealthVisibility {
    static let weightKey = "lios.health.showWeight"
    static let sleepKey = "lios.health.showSleep"
    static let stepsKey = "lios.health.showSteps"
}

struct HealthResponse: Decodable {
    let generatedAt: Date
    let staleAfterSeconds: Int
    let metric: String
    let unit: String
    let status: String
    let lastUploadedAt: Date?
    let latest: HealthMeasurement?
    let changes: HealthChanges?
    let trend: [HealthTrendPoint]
    // Missing from a server that predates steps and sleep.
    let weightTrend: WeightTrend?
    let sleep: SleepSummary?
    let steps: StepsSummary?
    /// "short_night", "quiet_day", "weight_down", "weight_up", "active_day",
    /// "long_night", "normal" or "learning".
    let headline: String?

    enum CodingKeys: String, CodingKey {
        case generatedAt = "generated_at"
        case staleAfterSeconds = "stale_after_seconds"
        case metric
        case unit
        case status
        case lastUploadedAt = "last_uploaded_at"
        case latest
        case changes
        case trend
        case weightTrend = "weight_trend"
        case sleep
        case steps
        case headline
    }
}

struct HealthUploadItem: Encodable {
    let id: String
    let metric: String
    let value: Double
    let unit: String
    let measuredAt: Date

    enum CodingKeys: String, CodingKey {
        case id
        case metric
        case value
        case unit
        case measuredAt = "measured_at"
    }
}

/// Stored samples of these metrics from `from` on are replaced by the upload.
struct HealthReplace: Encodable {
    let metrics: [String]
    let from: Date
}

struct HealthUploadRequest: Encodable {
    let measurements: [HealthUploadItem]
    let deletedIds: [String]
    var replace: HealthReplace?

    enum CodingKeys: String, CodingKey {
        case measurements
        case deletedIds = "deleted_ids"
        case replace
    }
}

struct HealthUploadResponse: Decodable {
    let accepted: Int
    let deleted: Int
    let lastUploadedAt: Date

    enum CodingKeys: String, CodingKey {
        case accepted
        case deleted
        case lastUploadedAt = "last_uploaded_at"
    }
}

enum LiosJSON {
    static func decoder() -> JSONDecoder {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom { decoder in
            let container = try decoder.singleValueContainer()
            let text = try container.decode(String.self)
            if let date = parse(text) {
                return date
            }
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unrecognized date: \(text)"
            )
        }
        return decoder
    }

    static func encoder() -> JSONEncoder {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .custom { date, encoder in
            var container = encoder.singleValueContainer()
            try container.encode(format(date))
        }
        return encoder
    }

    private static let formatterWithFraction: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return f
    }()

    private static let formatterPlain: ISO8601DateFormatter = {
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime]
        return f
    }()

    static func parse(_ text: String) -> Date? {
        formatterWithFraction.date(from: text) ?? formatterPlain.date(from: text)
    }

    static func format(_ date: Date) -> String {
        formatterWithFraction.string(from: date)
    }
}

struct ConnectorField: Decodable, Identifiable {
    let key: String
    let label: String
    /// "secret" (write-only), "url", "text", "multiline", "model", "number" or "switch".
    let kind: String
    /// Where the value comes from: "app", "server" or "unset".
    let source: String
    let value: String?
    /// "model" only: the local models to choose from.
    let options: [String]?

    var id: String { key }
}

struct ConnectorInfo: Decodable, Identifiable {
    let id: String
    let name: String
    let group: String
    let login: Bool
    let enabled: Bool
    let status: String
    let error: String?
    let loggedIn: Bool?
    let fields: [ConnectorField]
    /// Mail only.
    let accounts: [ConnectorAccount]?
    /// Home Assistant instances or service checks.
    let instances: [ConnectorInstance]?
    /// News only.
    let feeds: [ConnectorFeed]?
    /// Why the news prefilter is not running, if it should.
    let notice: String?

    enum CodingKeys: String, CodingKey {
        case id, name, group, login, enabled, status, error, fields, accounts, instances, feeds, notice
        case loggedIn = "logged_in"
    }
}

struct ConnectorAccount: Decodable, Identifiable {
    let name: String
    let enabled: Bool
    /// "server" or "app".
    let source: String
    let status: String
    let error: String?

    var id: String { name }
}

struct ConnectorInstance: Decodable, Identifiable {
    let name: String
    let enabled: Bool
    /// "server" or "app".
    let source: String
    let status: String
    let error: String?
    let fields: [ConnectorField]
    let roles: [ConnectorRole]

    var id: String { name }
}

/// What an entity can be mapped to, and what is mapped.
struct ConnectorRole: Decodable, Identifiable {
    let key: String
    let label: String
    /// "car" or "solar".
    let section: String
    let multiple: Bool
    let entities: [String]

    var id: String { key }
}

/// A change to one instance. A nil value removes what was entered in the app; an empty
/// list unsets a role.
struct InstanceChange: Encodable {
    var enabled: Bool?
    var values: [String: String?] = [:]
    var roles: [String: [String]] = [:]
}

struct ConnectorList: Decodable {
    let connectors: [ConnectorInfo]
}

/// A nil value removes what was entered in the app.
struct ConnectorChange: Encodable {
    var enabled: Bool?
    var values: [String: String?] = [:]
    /// Mail only: true adds or switches on, false switches off, nil removes.
    var accounts: [String: Bool?] = [:]
    /// Home Assistant instances and service checks: nil removes one.
    var instances: [String: InstanceChange?] = [:]
    /// News only, by address: nil removes the feed.
    var feeds: [String: FeedChange?] = [:]
}
