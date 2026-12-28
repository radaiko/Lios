import EventKit
import Foundation

struct CalendarSource: Decodable, Identifiable {
    let id: String
    let name: String
    /// "ok", "stale", "failed", "pending" or "not_configured".
    let status: String
    let error: String?
}

struct AgendaEvent: Decodable, Identifiable {
    let title: String
    let location: String?
    let calendar: String
    let allDay: Bool
    /// Dates for whole days, times otherwise.
    let start: String
    let end: String

    var id: String { "\(start)|\(end)|\(calendar)|\(title)" }
    var startDate: Date? { LiosJSON.parse(start) }
    var endDate: Date? { LiosJSON.parse(end) }
    /// Nil for whole days.
    var startTime: String? {
        allDay ? nil : startDate?.formatted(date: .omitted, time: .shortened)
    }

    enum CodingKeys: String, CodingKey {
        case title, location, calendar, start, end
        case allDay = "all_day"
    }
}

struct AgendaDay: Decodable, Identifiable {
    let date: String
    let events: [AgendaEvent]

    var id: String { date }

    func isToday(at now: Date) -> Bool { date == CalendarDates.day(now) }
}

struct CalendarResponse: Decodable {
    /// False when every calendar source is off.
    let enabled: Bool
    let sources: [CalendarSource]
    /// Whether every set up source is current.
    let complete: Bool
    /// Today and tomorrow; nil while no source was ever read.
    let days: [AgendaDay]?
}

enum CalendarDates {
    /// "2026-03-02" in the phone's timezone.
    static func day(_ date: Date) -> String {
        let parts = Calendar(identifier: .gregorian).dateComponents([.year, .month, .day], from: date)
        return String(format: "%04d-%02d-%02d", parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
    }
}

private struct UploadedEvent: Encodable {
    let title: String
    let location: String?
    let calendar: String
    let allDay: Bool
    let start: String
    let end: String

    enum CodingKeys: String, CodingKey {
        case title, location, calendar, start, end
        case allDay = "all_day"
    }
}

private struct TooManyEvents: LocalizedError {
    var errorDescription: String? { "there are too many events to send" }
}

/// What the phone's calendars hold from yesterday on.
private enum PhoneCalendars {
    static let store = EKEventStore()
    /// The server takes no more in one upload.
    static let limit = 2000

    static func read() async throws -> [UploadedEvent]? {
        guard try await store.requestFullAccessToEvents() else { return nil }
        let calendar = Calendar.current
        let today = calendar.startOfDay(for: Date())
        guard let from = calendar.date(byAdding: .day, value: -1, to: today),
              let to = calendar.date(byAdding: .day, value: 8, to: today) else { return nil }
        let predicate = store.predicateForEvents(withStart: from, end: to, calendars: nil)
        let events = store.events(matching: predicate)
            .filter { event in
                let declined = event.attendees?.contains {
                    $0.isCurrentUser && $0.participantStatus == .declined
                } ?? false
                return event.status != .canceled && !declined
            }
        // Cutting the list would pass a part off as everything.
        guard events.count <= limit else { throw TooManyEvents() }
        return events
            .map { event in
                var start = LiosJSON.format(event.startDate)
                var end = LiosJSON.format(event.endDate)
                if event.isAllDay {
                    // EventKit ends a whole day within it; the server wants the day after.
                    start = CalendarDates.day(event.startDate)
                    let after = calendar.date(byAdding: .day, value: 1, to: event.endDate) ?? event.endDate!
                    end = CalendarDates.day(after)
                }
                return UploadedEvent(
                    title: event.title ?? "", location: event.location,
                    calendar: event.calendar.title, allDay: event.isAllDay, start: start, end: end)
            }
    }
}

extension ApiClient {
    func fetchCalendar() async throws -> CalendarResponse {
        var request = try request(path: "/v1/calendar", method: "GET")
        if let url = request.url, var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) {
            parts.queryItems = [URLQueryItem(name: "tz", value: TimeZone.current.identifier)]
            request.url = parts.url
        }
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(CalendarResponse.self, from: data)
    }

    fileprivate func uploadCalendar(_ events: [UploadedEvent]) async throws {
        var request = try request(path: "/v1/uploads/calendar", method: "POST")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(["events": events])
        _ = try await data(for: request)
    }
}

@MainActor
final class CalendarModel: ObservableObject {
    @Published var response: CalendarResponse?
    @Published var errorText: String?

    private let client = ApiClient()

    /// Sends the phone's calendars, if the server wants them, and loads the agenda.
    func load() async {
        do {
            var loaded = try await client.fetchCalendar()
            var problem: String?
            if loaded.sources.contains(where: { $0.id == "calendar_iphone" }) {
                do {
                    if let events = try await PhoneCalendars.read() {
                        try await client.uploadCalendar(events)
                        loaded = try await client.fetchCalendar()
                    } else {
                        problem = "Lios may not read the calendars. Allow full access in iOS Settings."
                    }
                } catch {
                    problem = "Could not send the iPhone calendars: \(error.localizedDescription)"
                }
            }
            response = loaded
            errorText = problem
        } catch {
            errorText = error.localizedDescription
        }
    }
}
