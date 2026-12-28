import Charts
import SwiftUI

/// How a month or a year was: stored history only, with what is missing said.
struct RecapView: View {
    @StateObject private var model = Self.initialModel()

    var body: some View {
        List {
            Section {
                Picker("Period", selection: Binding(get: { model.period }, set: { model.choose($0) })) {
                    Text("Month").tag(RecapPeriod.month)
                    Text("Year").tag(RecapPeriod.year)
                }
                .pickerStyle(.segmented)
                navigator
            }
            if let error = model.errorText {
                Section {
                    Label("Could not refresh: \(error)", systemImage: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                }
            }
            if let response = model.response {
                money(response.money)
                health(response.health)
                car(response.car)
                activity(response.activity)
            } else if model.errorText == nil {
                Section { ProgressView().frame(maxWidth: .infinity) }
            }
        }
        .navigationTitle("Recap")
        .navigationBarTitleDisplayMode(.inline)
        .task { await model.load() }
        .refreshable { await model.load() }
    }

    private var navigator: some View {
        let response = model.response
        return HStack {
            arrow("chevron.left", "Previous", to: response?.previous)
            Spacer()
            VStack(spacing: 2) {
                if let response {
                    Text(title(response)).font(.headline)
                    if response.soFar {
                        Text("So far, through \(RecapDates.text(response.through, .dateTime.day().month(.wide)))")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
            }
            Spacer()
            arrow("chevron.right", "Next", to: response?.next)
        }
    }

    private func arrow(_ symbol: String, _ label: String, to value: String?) -> some View {
        Button {
            if let value { model.show(value) }
        } label: {
            Image(systemName: symbol)
                .frame(width: 44, height: 36)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .disabled(value == nil)
        .accessibilityLabel(label)
    }

    private func title(_ response: RecapResponse) -> String {
        response.period == "year"
            ? response.value
            : RecapDates.text(response.from, .dateTime.month(.wide).year())
    }

    // MARK: - Cards

    private func money(_ money: RecapResponse.Money) -> some View {
        Section("Money") {
            let spend = money.aiSpend
            RecapRow(
                title: "AI spend (OpenRouter)", item: spend,
                value: spend.amount.map { "\(spend.approximate ? "≈ " : "")\(String(format: "$%.2f", $0))" },
                detail: spendDetail(spend))
            RecapRow(title: "Net worth", item: money.netWorth, value: nil)
            RecapRow(title: "Investment gain or loss", item: money.investment, value: nil)
        }
    }

    private func spendDetail(_ spend: RecapResponse.Spend) -> String? {
        guard spend.approximate, let from = spend.baselineAt, let until = spend.until else { return nil }
        let format = Date.FormatStyle.dateTime.day().month(.abbreviated).hour().minute()
        return "Approximate: between readings of \(from.formatted(format)) and \(until.formatted(format))"
    }

    private func health(_ health: RecapResponse.Health) -> some View {
        Section("Health and energy") {
            let weight = health.weight
            VStack(alignment: .leading, spacing: 8) {
                RecapRow(
                    title: "Weight", item: weight,
                    value: weight.end.map { "\(healthFormatWeight($0.value)) kg" },
                    detail: weightDetail(weight))
                if let series = weight.series, series.count > 2 {
                    weightChart(series)
                }
            }
            let steps = health.steps
            RecapRow(
                title: "Steps", item: steps, value: steps.total?.formatted(),
                detail: steps.average.map { "\($0.formatted()) a day on average" })
            let sleep = health.sleep
            RecapRow(
                title: "Sleep, average", item: sleep,
                value: sleep.averageMinutes.map { "\($0 / 60) h \($0 % 60) min" },
                detail: sleep.nights > 0 ? "\(sleep.nights) night\(sleep.nights == 1 ? "" : "s")" : nil)
            RecapRow(
                title: "Solar production", item: health.solar,
                value: health.solar.totalKwh.map { "\(homeNumber($0, digits: 1)) kWh" })
        }
    }

    private func weightDetail(_ weight: RecapResponse.Weight) -> String? {
        guard let start = weight.start, let end = weight.end else { return nil }
        let day = Date.FormatStyle.dateTime.day().month(.abbreviated)
        guard let delta = weight.delta else {
            return "Weighed on \(RecapDates.text(end.date, day))"
        }
        let change = delta == 0 ? "±0" : "\(delta < 0 ? "−" : "+")\(healthFormatWeight(abs(delta)))"
        return "\(change) kg, from \(healthFormatWeight(start.value)) kg on \(RecapDates.text(start.date, day))"
            + " to \(RecapDates.text(end.date, day))"
    }

    private func weightChart(_ series: [RecapResponse.Point]) -> some View {
        let values = series.map(\.value)
        let low = (values.min() ?? 0) - 0.5
        let high = (values.max() ?? 0) + 0.5
        return Chart(series) { point in
            if let date = RecapDates.date(point.date) {
                LineMark(x: .value("Date", date), y: .value("Weight", point.value))
                    .foregroundStyle(.pink)
                    .lineStyle(StrokeStyle(lineWidth: 2, lineCap: .round))
            }
        }
        .chartYScale(domain: low...high)
        .environment(\.timeZone, TimeZone(identifier: "UTC")!)
        .frame(height: 90)
        .accessibilityLabel("Weight over the period")
    }

    private func car(_ car: RecapResponse.Car) -> some View {
        Section("Car") {
            RecapRow(
                title: "Distance driven", item: car.distance,
                value: car.distance.value.map { "\(homeNumber($0, digits: 0)) \(car.distance.unit ?? "")" })
            RecapRow(
                title: "Charged", item: car.charging,
                value: car.charging.totalKwh.map { "\(homeNumber($0, digits: 1)) kWh" })
        }
    }

    private func activity(_ activity: RecapResponse.Activity) -> some View {
        Section("Activity") {
            let mail = activity.mail
            RecapRow(title: "New mail", item: mail, value: mail.total?.formatted(), detail: mailDetail(mail))
            let documents = activity.documents
            RecapRow(
                title: "New documents", item: documents, value: documents.new?.formatted(),
                detail: documents.new.map { _ in
                    documents.needsAction.map { "\($0) needing action" } ?? "Needing action: not known"
                })
            calendar(activity.calendar)
            RecapRow(title: "News articles", item: activity.news, value: activity.news.new?.formatted())
            let infra = activity.infrastructure
            RecapRow(
                title: "Days with infrastructure problems", item: infra,
                value: infra.problemDays?.formatted(),
                detail: infra.failedDays.map {
                    "\($0) with a failure, \(infra.recordedDays) days recorded"
                })
        }
    }

    private func mailDetail(_ mail: RecapResponse.Mail) -> String? {
        let parts: [(Int?, String)] = [
            (mail.important, "important"), (mail.actionNeeded, "action needed"), (mail.fyi, "FYI"),
            (mail.newsletter, "newsletter"), (mail.unclassified, "unsorted"),
        ]
        let shown = parts.compactMap { count, name -> String? in
            guard let count, count > 0 || name != "unsorted" else { return nil }
            return "\(count) \(name)"
        }
        return shown.isEmpty ? nil : shown.joined(separator: " · ")
    }

    @ViewBuilder
    private func calendar(_ calendar: RecapResponse.Calendar) -> some View {
        let sources = calendar.sources ?? []
        // Two sources often hold the same events, so they are not added up.
        let names = ["calendar_caldav": "CalDAV", "calendar_iphone": "iPhone"]
        RecapRow(
            title: "Calendar events", item: calendar,
            value: sources.count == 1 ? sources[0].events.formatted() : nil,
            detail: sources.count > 1
                ? sources.map { "\(names[$0.source] ?? $0.source): \($0.events)" }.joined(separator: " · ")
                : nil)
    }

    private static func initialModel() -> RecapModel {
        #if DEBUG
        // Lets simulator runs open a period: -liosRecapPeriod year -liosRecapValue 2025.
        let defaults = UserDefaults.standard
        return RecapModel(
            period: defaults.string(forKey: "liosRecapPeriod").flatMap(RecapPeriod.init) ?? .month,
            value: defaults.string(forKey: "liosRecapValue"))
        #else
        return RecapModel()
        #endif
    }
}

/// One figure with what it rests on. Without data it says so, never 0 or blank.
private struct RecapRow: View {
    let title: String
    let item: any RecapItem
    let value: String?
    var detail: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(title)
                .font(.subheadline)
                .foregroundStyle(.secondary)
            if item.state == "no_data" {
                Text("No data for this period")
                    .font(.headline)
                    .foregroundStyle(.secondary)
            } else if let value {
                Text(value)
                    .font(.title2.weight(.bold))
                    .monospacedDigit()
            }
            if let detail {
                Text(detail).font(.footnote)
            }
            if let reason = item.reason {
                if item.state == "partial" {
                    Label("Partial: \(reason)", systemImage: "circle.lefthalf.filled")
                        .font(.caption)
                        .foregroundStyle(.orange)
                } else {
                    Text(reason.prefix(1).uppercased() + reason.dropFirst())
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
        .accessibilityElement(children: .combine)
    }
}
