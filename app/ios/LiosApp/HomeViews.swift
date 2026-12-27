import Charts
import MapKit
import SwiftUI

/// The car, one block per source.
struct CarView: View {
    @ObservedObject var model: HomeModel

    var body: some View {
        List {
            HomeNotices(
                errorText: model.errorText,
                enabled: model.car?.enabled ?? true,
                empty: model.car?.sources.isEmpty ?? false
            )
            ForEach(model.car?.sources ?? []) { source in
                Section {
                    SourceStatusRow(status: source.status, error: source.error, fetchedAt: source.fetchedAt)
                } header: {
                    Text(source.source)
                }
                if let car = source.values {
                    Section("Battery") {
                        ReadingRow("Battery", car.batteryPercent, text: car.batteryPercent.text)
                        ReadingRow("Range", car.range, text: car.range.text)
                        ReadingRow("Charging", car.chargingState, text: car.chargingState.value?.capitalized)
                        ReadingRow("Power", car.chargingPower, text: car.chargingPower.text)
                        ReadingRow("Charged today", car.chargedToday, text: car.chargedToday.text)
                    }
                    contacts("Locks", car.locks, open: "Unlocked", closed: "Locked")
                    contacts("Windows and doors", car.openings, open: "Open", closed: "Closed")
                    Section("Location") {
                        ReadingRow(
                            "Where", car.location,
                            text: car.location.value.map { $0.name ?? "On the map" })
                        if let place = car.location.value, let latitude = place.latitude,
                           let longitude = place.longitude {
                            let coordinate = CLLocationCoordinate2D(latitude: latitude, longitude: longitude)
                            Map(initialPosition: .region(MKCoordinateRegion(
                                center: coordinate, latitudinalMeters: 800, longitudinalMeters: 800))) {
                                Marker("Car", systemImage: "car.fill", coordinate: coordinate)
                            }
                            .frame(height: 200)
                            .listRowInsets(EdgeInsets())
                        }
                    }
                    Section("Distance") {
                        ReadingRow("Odometer", car.odometer, text: car.odometer.text)
                    }
                }
                if let days = source.chargedDaily, !days.isEmpty {
                    DailyChartSection(title: "Charged per day", days: days, color: .blue)
                }
            }
        }
        .navigationTitle("Car")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable { await model.load() }
    }

    @ViewBuilder
    private func contacts(
        _ title: String, _ reading: Reading<[CarContact]>, open: String, closed: String
    ) -> some View {
        Section(title) {
            if let items = reading.value {
                ForEach(Array(items.enumerated()), id: \.offset) { _, item in
                    HStack {
                        Text(item.name)
                        Spacer()
                        Text(item.open.map { $0 ? open : closed } ?? "—")
                            .foregroundStyle(item.open == true ? Color.orange : Color.secondary)
                    }
                }
                if let reason = reading.reason {
                    Text(reason).font(.footnote).foregroundStyle(.secondary)
                }
            } else {
                ReadingRow(title, reading, text: nil)
            }
        }
    }
}

/// Solar production, one block per source.
struct SolarView: View {
    @ObservedObject var model: HomeModel

    var body: some View {
        List {
            HomeNotices(
                errorText: model.errorText,
                enabled: model.solar?.enabled ?? true,
                empty: model.solar?.sources.isEmpty ?? false
            )
            ForEach(model.solar?.sources ?? []) { source in
                Section {
                    SourceStatusRow(status: source.status, error: source.error, fetchedAt: source.fetchedAt)
                    if let solar = source.values {
                        ReadingRow("Now", solar.power, text: solar.power.text)
                        ReadingRow("Today", solar.today, text: solar.today.text)
                        ReadingRow("Grid", solar.gridPower, text: solar.gridPower.text)
                        ReadingRow("Home battery", solar.batteryPercent, text: solar.batteryPercent.text)
                        ReadingRow("Battery power", solar.batteryPower, text: solar.batteryPower.text)
                    }
                } header: {
                    Text(source.source)
                }
                if let days = source.daily, !days.isEmpty {
                    DailyChartSection(title: "Production per day", days: days, color: .orange)
                }
                if let error = source.historyError {
                    Section {
                        Text("History not read: \(error)")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .navigationTitle("Solar")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable { await model.load() }
    }
}

private struct HomeNotices: View {
    let errorText: String?
    let enabled: Bool
    let empty: Bool

    var body: some View {
        if let errorText {
            Section {
                Label("Could not refresh: \(errorText)", systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
            }
        }
        if !enabled {
            Section { Text("Home Assistant is turned off in Settings.") }
        } else if empty {
            Section { Text("Not set up. Add it under Settings → Connectors → Home Assistant.") }
        }
    }
}

private struct SourceStatusRow: View {
    let status: String
    let error: String?
    let fetchedAt: Date?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                StatusBadge(status: status)
                Spacer()
                if let fetchedAt {
                    Text(fetchedAt, format: .dateTime.day().month().hour().minute())
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
            }
            if let error {
                Text(error).font(.footnote).foregroundStyle(.secondary)
            }
        }
    }
}

/// A value, or why there is none.
private struct ReadingRow<Value: Decodable>: View {
    let title: String
    let reading: Reading<Value>
    let text: String?

    init(_ title: String, _ reading: Reading<Value>, text: String?) {
        self.title = title
        self.reading = reading
        self.text = text
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(title)
                Spacer()
                if reading.state == "not_configured" {
                    Text("Not configured").font(.footnote).foregroundStyle(.tertiary)
                } else {
                    if reading.state != "ok" {
                        StatusBadge(status: reading.state)
                    }
                    Text(text ?? "—")
                        .monospacedDigit()
                        .foregroundStyle(reading.state == "ok" ? Color.primary : Color.secondary)
                }
            }
            if let reason = reading.reason {
                Text(reason).font(.footnote).foregroundStyle(.secondary)
            }
        }
    }
}

/// The last 30 days; a day without data has no bar.
private struct DailyChartSection: View {
    let title: String
    let days: [DayValue]
    let color: Color

    var body: some View {
        Section {
            Chart(days) { day in
                if let date = day.day {
                    BarMark(x: .value("Day", date, unit: .day), y: .value(day.unit, day.value))
                        .foregroundStyle(color)
                }
            }
            .chartYAxisLabel(days.first?.unit ?? "")
            .frame(height: 160)
        } header: {
            Text(title)
        }
    }
}
