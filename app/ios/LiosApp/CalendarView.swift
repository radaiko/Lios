import SwiftUI

/// Today and tomorrow from every calendar.
struct CalendarView: View {
    @ObservedObject var model: CalendarModel

    var body: some View {
        List {
            if let error = model.errorText {
                Section { warning(error) }
            }
            if let response = model.response {
                content(response)
            }
        }
        .navigationTitle("Calendar")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable { await model.load() }
    }

    @ViewBuilder
    private func content(_ response: CalendarResponse) -> some View {
        let problems = response.sources.filter { !["ok", "not_configured"].contains($0.status) }
        if !response.enabled {
            Section { Text("Every calendar is turned off in Settings.").foregroundStyle(.secondary) }
        } else if response.sources.allSatisfy({ $0.status == "not_configured" }) {
            Section { Text("No calendar is set up. See Settings, Connectors.").foregroundStyle(.secondary) }
        }
        if !problems.isEmpty {
            Section {
                ForEach(problems) { source in
                    warning("\(source.name): \(source.error ?? "not up to date")")
                }
            }
        }
        ForEach(Array((response.days ?? []).enumerated()), id: \.element.id) { index, day in
            Section(header(index, day)) {
                if day.events.isEmpty {
                    // "Nothing" only when every calendar was read.
                    Text(response.complete ? "Nothing planned." : "Nothing to show.")
                        .foregroundStyle(.secondary)
                }
                ForEach(day.events) { event in
                    EventRow(event: event)
                }
            }
        }
    }

    private func header(_ index: Int, _ day: AgendaDay) -> String {
        if day.isToday(at: Date()) { return "Today" }
        return index == 1 ? "Tomorrow" : day.date
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }
}

private struct EventRow: View {
    let event: AgendaEvent

    private var over: Bool {
        !event.allDay && (event.endDate ?? .distantFuture) <= Date()
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(event.startTime ?? "All day")
                .font(.subheadline)
                .monospacedDigit()
                .foregroundStyle(.secondary)
                .frame(width: 64, alignment: .leading)
            VStack(alignment: .leading, spacing: 2) {
                Text(event.title)
                    .foregroundStyle(over ? Color.secondary : Color.primary)
                if let location = event.location {
                    Text(location).font(.footnote).foregroundStyle(.secondary)
                }
                Text(event.calendar).font(.caption).foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .combine)
    }
}
