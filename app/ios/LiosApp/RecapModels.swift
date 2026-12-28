import Foundation

enum RecapPeriod: String, CaseIterable, Identifiable {
    case month
    case year

    var id: String { rawValue }
}

/// "ok", "partial" or "no_data", with the reason when not ok. Missing values are nil,
/// never 0.
protocol RecapItem {
    var state: String { get }
    var reason: String? { get }
}

struct RecapResponse: Decodable {
    let period: String
    /// "2026-12" or "2026".
    let value: String
    /// Days are the server's, as "2026-12-01".
    let from: String
    let through: String
    /// The period is still running.
    let soFar: Bool
    /// Nil where there is nothing to go to.
    let previous: String?
    let next: String?
    let history: History
    let money: Money
    let health: Health
    let car: Car
    let activity: Activity

    struct History: Decodable {
        let earliest: String?
    }

    struct Money: Decodable {
        let aiSpend: Spend
        let netWorth: Missing
        let investment: Missing
    }

    struct Spend: Decodable, RecapItem {
        let state: String
        let reason: String?
        let amount: Double?
        let approximate: Bool
        let baselineAt: Date?
        let until: Date?
    }

    struct Missing: Decodable, RecapItem {
        let state: String
        let reason: String?
    }

    struct Health: Decodable {
        let weight: Weight
        let steps: Steps
        let sleep: Sleep
        let solar: Energy
    }

    struct Point: Decodable, Identifiable {
        let date: String
        let value: Double

        var id: String { date }
    }

    struct Weight: Decodable, RecapItem {
        let state: String
        let reason: String?
        let start: Point?
        let end: Point?
        let delta: Double?
        /// Absent without data.
        let series: [Point]?
    }

    struct Steps: Decodable, RecapItem {
        let state: String
        let reason: String?
        let total: Int?
        let average: Int?
    }

    struct Sleep: Decodable, RecapItem {
        let state: String
        let reason: String?
        let averageMinutes: Int?
        let nights: Int
    }

    struct Energy: Decodable, RecapItem {
        let state: String
        let reason: String?
        let totalKwh: Double?
    }

    struct Car: Decodable {
        let charging: Energy
        let distance: Distance
    }

    struct Distance: Decodable, RecapItem {
        let state: String
        let reason: String?
        let value: Double?
        let unit: String?
    }

    struct Activity: Decodable {
        let mail: Mail
        let documents: Documents
        let calendar: Calendar
        let news: News
        let infrastructure: Infrastructure
    }

    struct Mail: Decodable, RecapItem {
        let state: String
        let reason: String?
        let total: Int?
        let important: Int?
        let actionNeeded: Int?
        let fyi: Int?
        let newsletter: Int?
        let unclassified: Int?
    }

    struct Documents: Decodable, RecapItem {
        let state: String
        let reason: String?
        let new: Int?
        let needsAction: Int?
    }

    struct Calendar: Decodable, RecapItem {
        let state: String
        let reason: String?
        let sources: [CalendarCount]?
    }

    struct CalendarCount: Decodable, Identifiable {
        let source: String
        let events: Int

        var id: String { source }
    }

    struct News: Decodable, RecapItem {
        let state: String
        let reason: String?
        let new: Int?
    }

    struct Infrastructure: Decodable, RecapItem {
        let state: String
        let reason: String?
        let problemDays: Int?
        let failedDays: Int?
        let recordedDays: Int
    }
}

/// The server's days carry no time of day, so they are read and shown in one fixed zone.
enum RecapDates {
    private static let zone = TimeZone(identifier: "UTC")!

    static func date(_ day: String) -> Date? {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.timeZone = zone
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter.date(from: day)
    }

    static func text(_ day: String, _ style: Date.FormatStyle) -> String {
        guard let date = date(day) else { return day }
        var style = style
        style.timeZone = zone
        return date.formatted(style)
    }
}

extension ApiClient {
    /// Without a value, the current period.
    func fetchRecap(_ period: RecapPeriod, value: String?) async throws -> RecapResponse {
        var request = try request(path: "/v1/recap", method: "GET")
        if let url = request.url, var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) {
            parts.queryItems = [URLQueryItem(name: "period", value: period.rawValue)]
            if let value {
                parts.queryItems?.append(URLQueryItem(name: "value", value: value))
            }
            request.url = parts.url
        }
        let data = try await data(for: request)
        let decoder = LiosJSON.decoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(RecapResponse.self, from: data)
    }
}

@MainActor
final class RecapModel: ObservableObject {
    @Published private(set) var period: RecapPeriod
    /// Nil until another period than the current one is asked for.
    @Published private(set) var value: String?
    @Published private(set) var response: RecapResponse?
    @Published private(set) var errorText: String?

    private let client = ApiClient()
    private var latest = 0

    init(period: RecapPeriod = .month, value: String? = nil) {
        self.period = period
        self.value = value
    }

    func load() async {
        latest += 1
        let request = latest
        do {
            let loaded = try await client.fetchRecap(period, value: value)
            // A slower answer for a period already left is dropped.
            guard request == latest else { return }
            response = loaded
            errorText = nil
        } catch {
            guard request == latest, !(error is CancellationError),
                  (error as? URLError)?.code != .cancelled else { return }
            errorText = error.localizedDescription
        }
    }

    func show(_ value: String) {
        self.value = value
        reload()
    }

    /// The year of the month shown, or from a year its December (now, for this year).
    func choose(_ period: RecapPeriod) {
        guard period != self.period else { return }
        // Also while loading: a month's value must never be asked for as a year.
        let year = (response?.value ?? value).map { String($0.prefix(4)) }
        if period == .year {
            value = year
        } else {
            value = response?.soFar == false ? year.map { "\($0)-12" } : nil
        }
        self.period = period
        reload()
    }

    private func reload() {
        // Never one period's numbers under another's name.
        response = nil
        errorText = nil
        Task { await load() }
    }
}
