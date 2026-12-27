import Foundation
import SwiftUI

/// One value with its own state; a missing value is `nil`, never 0.
struct Reading<Value: Decodable>: Decodable {
    /// "ok", "stale", "failed" or "not_configured".
    let state: String
    let value: Value?
    let unit: String?
    let reason: String?
    let updatedAt: Date?

    enum CodingKeys: String, CodingKey {
        case state, value, unit, reason
        case updatedAt = "updated_at"
    }

    /// The value, only when it is current.
    var current: Value? { state == "ok" ? value : nil }
}

/// One lock, window or door; `open` means unlocked for a lock, `nil` is unknown.
struct CarContact: Decodable {
    let name: String
    let open: Bool?
}

struct CarLocation: Decodable {
    let name: String?
    let latitude: Double?
    let longitude: Double?
}

struct CarValues: Decodable {
    let batteryPercent: Reading<Double>
    let range: Reading<Double>
    let chargingState: Reading<String>
    let chargingPower: Reading<Double>
    let odometer: Reading<Double>
    let chargedToday: Reading<Double>
    let locks: Reading<[CarContact]>
    let openings: Reading<[CarContact]>
    let location: Reading<CarLocation>

    enum CodingKeys: String, CodingKey {
        case batteryPercent = "battery_percent"
        case range
        case chargingState = "charging_state"
        case chargingPower = "charging_power_kw"
        case odometer
        case chargedToday = "charged_today_kwh"
        case locks, openings, location
    }
}

struct SolarValues: Decodable {
    let power: Reading<Double>
    let today: Reading<Double>
    let gridPower: Reading<Double>
    let batteryPercent: Reading<Double>
    let batteryPower: Reading<Double>

    enum CodingKeys: String, CodingKey {
        case power = "power_kw"
        case today = "today_kwh"
        case gridPower = "grid_power_kw"
        case batteryPercent = "battery_percent"
        case batteryPower = "battery_power_kw"
    }
}

struct DayValue: Decodable, Identifiable {
    /// `YYYY-MM-DD` in the server's timezone.
    let date: String
    let value: Double
    let unit: String

    var id: String { date }

    var day: Date? {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter.date(from: date)
    }
}

/// One installation a section is read from.
struct HomeSource<Values: Decodable>: Decodable, Identifiable {
    let source: String
    let status: String
    let error: String?
    let fetchedAt: Date?
    let values: Values?
    /// Solar: production per day.
    let daily: [DayValue]?
    let historyError: String?
    let odometerDaily: [DayValue]?
    let chargedDaily: [DayValue]?

    var id: String { source }

    enum CodingKeys: String, CodingKey {
        case source, status, error, values, daily
        case fetchedAt = "fetched_at"
        case historyError = "history_error"
        case odometerDaily = "odometer_daily"
        case chargedDaily = "charged_daily"
    }
}

struct HomeResponse<Values: Decodable>: Decodable {
    let enabled: Bool
    let staleAfterSeconds: Int
    let sources: [HomeSource<Values>]

    enum CodingKeys: String, CodingKey {
        case enabled, sources
        case staleAfterSeconds = "stale_after_seconds"
    }
}

@MainActor
final class HomeModel: ObservableObject {
    @Published var car: HomeResponse<CarValues>?
    @Published var solar: HomeResponse<SolarValues>?
    @Published var errorText: String?

    private let client = ApiClient()

    func load() async {
        do {
            async let car: HomeResponse<CarValues> = client.fetchHome("car")
            async let solar: HomeResponse<SolarValues> = client.fetchHome("solar")
            (self.car, self.solar) = try await (car, solar)
            errorText = nil
        } catch {
            // The last answer stays on screen, dimmed by the error.
            errorText = error.localizedDescription
        }
    }
}

/// "12.4" without a trailing ".0".
func homeNumber(_ value: Double, digits: Int = 1) -> String {
    value.formatted(.number.precision(.fractionLength(0...digits)))
}

extension Reading where Value == Double {
    var text: String? {
        guard let value else { return nil }
        let number = homeNumber(value)
        guard let unit else { return number }
        return unit == "%" ? "\(number)%" : "\(number) \(unit)"
    }
}
