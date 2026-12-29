import Charts
import SwiftUI

func duration(_ minutes: Int) -> String {
    let value = abs(minutes)
    return value < 60 ? "\(value) min" : "\(value / 60) h \(String(format: "%02d", value % 60))"
}

/// Minutes after noon as a time of day.
private func clockTime(_ offset: Int) -> String {
    let minutes = (offset + 12 * 60) % (24 * 60)
    return String(format: "%02d:%02d", minutes / 60, minutes % 60)
}

private func heading(_ text: String) -> some View {
    Text(text.uppercased())
        .font(.caption.weight(.semibold))
        .foregroundStyle(.secondary)
}

/// The one thing worth saying about today, or why nothing is said.
struct HeadlineSection: View {
    let response: HealthResponse
    let status: String

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 8) {
                if status != "ok" {
                    Text("Not up to date")
                        .font(.title.weight(.bold))
                        .foregroundStyle(.secondary)
                    if let uploaded = response.lastUploadedAt {
                        Text("Last upload \(uploaded.formatted(date: .abbreviated, time: .shortened)). Pull down to upload again.")
                    }
                } else if let headline = response.headline {
                    Text(title(headline))
                        .font(.largeTitle.weight(.bold))
                    if let detail = detail(headline) {
                        Text(detail)
                    }
                }
            }
        }
    }

    private func title(_ headline: String) -> String {
        switch headline {
        case "short_night": return "Short night"
        case "quiet_day": return "Quiet day so far"
        case "weight_down": return "Weight is going down"
        case "weight_up": return "Weight is going up"
        case "active_day": return "Active day"
        case "long_night": return "Well rested"
        case "learning": return "Getting to know you"
        default: return "A normal day"
        }
    }

    private func detail(_ headline: String) -> String? {
        switch headline {
        case "short_night", "long_night":
            guard let night = response.sleep?.lastNight, let usual = response.sleep?.usual
            else { return nil }
            let difference = night.asleepMinutes - usual.asleepMinutes
            var text = "\(duration(night.asleepMinutes)) asleep, \(duration(difference)) \(difference < 0 ? "under" : "over") your usual."
            if night.bedOffset > usual.bedOffset + 60 {
                text += " You went to bed late."
            }
            return text
        case "quiet_day", "active_day":
            guard let today = response.steps?.today, let usual = response.steps?.usualByNow
            else { return nil }
            return "\(today.formatted()) steps, where you usually have \(usual.formatted()) by now."
        case "weight_down", "weight_up":
            guard let trend = response.weightTrend else { return nil }
            return "\(healthFormatWeight(abs(trend.delta))) kg over \(trend.days) days, daily jumps evened out."
        case "learning":
            return "Comparisons start after a week of data."
        default:
            return "Nothing out of the ordinary."
        }
    }
}

/// Bed to wake-up for the last nights, so irregular nights show as well as short ones.
struct SleepSection: View {
    let sleep: SleepSummary

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 4) {
                heading("Sleep · \(sleep.nights.count) \(sleep.nights.count == 1 ? "night" : "nights")")
                if let night = sleep.lastNight {
                    HStack {
                        Text(duration(night.asleepMinutes))
                            .font(.title2.weight(.bold))
                        Spacer()
                        if let score = night.score {
                            Text("\(score)")
                                .font(.title.weight(.bold))
                                .monospacedDigit()
                                .foregroundStyle(.white)
                                .padding(.horizontal, 12)
                                .padding(.vertical, 4)
                                .background(.indigo, in: RoundedRectangle(cornerRadius: 10))
                                .accessibilityLabel("Sleep score \(score)")
                        }
                    }
                    Text(stages(night))
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                } else {
                    Text("Nothing recorded for last night.")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                chart
                Text(legend)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            ForEach(sleep.nights.reversed()) { night in
                row(night)
            }
        }
    }

    private var legend: String {
        let score = "Above each night: its sleep score, 0 to 100, computed by Lios."
        return sleep.usual == nil ? score : "\(score) Dotted lines: your usual bedtime and wake-up."
    }

    private func row(_ night: SleepNight) -> some View {
        HStack {
            VStack(alignment: .leading) {
                Text(dayLabel(night.date))
                Text("\(clockTime(night.bedOffset)) to \(clockTime(night.wakeOffset)) · \(duration(night.asleepMinutes))")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Text(night.score.map(String.init) ?? "—")
                .font(.headline)
                .monospacedDigit()
        }
        .accessibilityElement(children: .combine)
    }

    /// "2026-12-29" as "Tue, Dec 29" in the phone's language.
    private func dayLabel(_ date: String) -> String {
        guard let day = try? Date(date, strategy: .iso8601.year().month().day()) else { return date }
        var style = Date.FormatStyle.dateTime.weekday(.abbreviated).month(.abbreviated).day()
        // The date was read as midnight UTC.
        style.timeZone = .gmt
        return day.formatted(style)
    }

    private func stages(_ night: SleepNight) -> String {
        var parts = ["\(clockTime(night.bedOffset)) to \(clockTime(night.wakeOffset))"]
        if let deep = night.deepMinutes { parts.append("deep \(duration(deep))") }
        if let rem = night.remMinutes { parts.append("REM \(duration(rem))") }
        return parts.joined(separator: " · ")
    }

    // Later times are further down: the values are plotted negated.
    private var chart: some View {
        Chart {
            ForEach(sleep.nights) { night in
                BarMark(
                    x: .value("Night", night.date),
                    yStart: .value("Bed", -night.bedOffset),
                    yEnd: .value("Wake", -night.wakeOffset),
                    width: 10
                )
                .clipShape(Capsule())
                .foregroundStyle(.indigo.opacity(night.date == sleep.lastNight?.date ? 1 : 0.45))
                .accessibilityLabel(night.date)
                .accessibilityValue(
                    "\(duration(night.asleepMinutes)) asleep"
                        + (night.score.map { ", sleep score \($0)" } ?? ""))
                .annotation(position: .top, spacing: 2) {
                    Text(night.score.map(String.init) ?? "")
                        .font(.system(size: 10, weight: .semibold))
                        .monospacedDigit()
                        .foregroundStyle(.secondary)
                }
            }
            if let usual = sleep.usual {
                ForEach([usual.bedOffset, usual.wakeOffset], id: \.self) { offset in
                    RuleMark(y: .value("Usual", -offset))
                        .foregroundStyle(.gray)
                        .lineStyle(StrokeStyle(lineWidth: 1, dash: [2, 4]))
                }
            }
        }
        .chartYScale(domain: domain)
        .chartXAxis(.hidden)
        .chartYAxis {
            AxisMarks(position: .leading, values: .stride(by: 180)) { value in
                AxisGridLine()
                AxisValueLabel(clockTime(-(value.as(Int.self) ?? 0)))
            }
        }
        .frame(height: 150)
        .padding(.vertical, 8)
    }

    private var domain: ClosedRange<Int> {
        let earliest = sleep.nights.map(\.bedOffset).min() ?? 600
        let latest = sleep.nights.map(\.wakeOffset).max() ?? 1140
        // Whole three hours, so the axis shows round times.
        // Room above the earliest bedtime for its score.
        return (-((latest + 179) / 180 * 180))...(-(max(earliest - 90, 0) / 180 * 180))
    }
}

/// Today's steps against the usual by the same time.
struct StepsSection: View {
    let steps: StepsSummary

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 4) {
                heading("Steps")
                Text(steps.today.map { $0.formatted() } ?? "—")
                    .font(.title2.weight(.bold))
                    .monospacedDigit()
                Text(comparison)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                Chart {
                    ForEach(steps.usualCurve, id: \.self) { point in
                        LineMark(
                            x: .value("Hour", point[0]), y: .value("Steps", point[1]),
                            series: .value("Line", "usual")
                        )
                        .foregroundStyle(.gray)
                        .lineStyle(StrokeStyle(lineWidth: 1.5, dash: [2, 4]))
                    }
                    ForEach(steps.todayCurve, id: \.self) { point in
                        LineMark(
                            x: .value("Hour", point[0]), y: .value("Steps", point[1]),
                            series: .value("Line", "today")
                        )
                        .foregroundStyle(.green)
                        .lineStyle(StrokeStyle(lineWidth: 3, lineCap: .round, lineJoin: .round))
                    }
                    if let last = steps.todayCurve.last {
                        PointMark(x: .value("Hour", last[0]), y: .value("Steps", last[1]))
                            .foregroundStyle(.green)
                    }
                }
                .chartXScale(domain: 0...24)
                .chartXAxis {
                    AxisMarks(values: [0, 6, 12, 18, 24]) { value in
                        AxisValueLabel(String(format: "%02d", value.as(Int.self) ?? 0))
                    }
                }
                .frame(height: 120)
                .padding(.top, 8)
            }
        }
    }

    private var comparison: String {
        guard let today = steps.today else { return "Nothing uploaded for today yet." }
        var parts: [String] = []
        if let usual = steps.usualByNow {
            let difference = today - usual
            parts.append("\(abs(difference).formatted()) \(difference < 0 ? "behind" : "ahead of") your usual by now.")
        }
        if let total = steps.usualTotal {
            parts.append("Usual day: \(total.formatted()).")
        }
        return parts.isEmpty ? "Comparisons start after a week of data." : parts.joined(separator: " ")
    }
}

/// The smoothed weight, with the single readings faded behind it.
struct WeightSection: View {
    let latest: HealthMeasurement
    let trend: WeightTrend?
    let points: [HealthTrendPoint]

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: 4) {
                heading("Weight · 30 days")
                Text("\(healthFormatWeight(latest.value)) \(latest.unit)")
                    .font(.title2.weight(.bold))
                    .monospacedDigit()
                Text(summary)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                if !points.isEmpty {
                    chart
                }
            }
        }
    }

    private var summary: String {
        let measured = "Measured \(latest.measuredAt.formatted(date: .abbreviated, time: .omitted))."
        guard let trend else { return measured }
        if abs(trend.delta) < 0.2 {
            return "Steady over \(trend.days) days. \(measured)"
        }
        return "Trend \(trend.delta < 0 ? "down" : "up") \(healthFormatWeight(abs(trend.delta))) kg in \(trend.days) days. \(measured)"
    }

    private var chart: some View {
        let values = points.map(\.value) + points.compactMap(\.smoothed)
        let low = values.min() ?? 0
        let high = values.max() ?? 0
        let padding = max((high - low) * 0.15, 0.5)
        return Chart(points) { point in
            PointMark(x: .value("Date", point.measuredAt), y: .value("Weight", point.value))
                .foregroundStyle(.gray.opacity(0.5))
                .symbolSize(30)
            if let smoothed = point.smoothed {
                LineMark(x: .value("Date", point.measuredAt), y: .value("Trend", smoothed))
                    .interpolationMethod(.monotone)
                    .foregroundStyle(.pink)
                    .lineStyle(StrokeStyle(lineWidth: 3, lineCap: .round))
            }
        }
        .chartYScale(domain: (low - padding)...(high + padding))
        .chartXAxis {
            AxisMarks(values: .automatic(desiredCount: 4)) { _ in
                AxisValueLabel(format: .dateTime.month(.abbreviated).day())
            }
        }
        .frame(height: 140)
        .padding(.top, 8)
    }
}
