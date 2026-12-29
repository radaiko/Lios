import Charts
import SwiftUI

private func displayName(_ provider: String) -> String {
    provider == "claude" ? "Claude" : "Codex"
}

private func color(_ provider: String) -> Color {
    provider == "claude" ? .orange : .blue
}

private func dayTime(_ date: Date) -> String {
    date.formatted(.dateTime.weekday(.abbreviated).hour().minute())
}

private func countdownText(_ date: Date, from now: Date) -> String {
    let seconds = Int(date.timeIntervalSince(now))
    guard seconds > 0 else { return "now" }
    let days = seconds / 86_400
    let hours = (seconds % 86_400) / 3_600
    let minutes = (seconds % 3_600) / 60
    if days > 0 {
        return hours > 0 ? "\(days)d \(hours)h" : "\(days)d"
    }
    if hours > 0 {
        return minutes > 0 ? "\(hours)h \(minutes)m" : "\(hours)h"
    }
    return "\(max(minutes, 1))m"
}

/// Claude and Codex together: advice, each provider's limits, and the week trend.
struct OverviewSections: View {
    let overview: Overview
    /// Status per provider as the app sees it (a failed refresh makes "ok" stale).
    let statuses: [String: String]
    let now: Date

    private struct LimitItem: Identifiable {
        let id: String
        let title: String
        let limit: Limit
    }

    var body: some View {
        if !overview.providers.isEmpty {
            if sentence != nil || budget != nil {
                Section {
                    VStack(alignment: .leading, spacing: 4) {
                        if let sentence {
                            Text(sentence)
                                .font(.footnote)
                        }
                        if let budget {
                            Text(budget)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .listRowInsets(EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
                }
            }

            ForEach(overview.providers) { provider in
                providerSection(provider)
            }

            if hasWeekTrend {
                Section {
                    DisclosureGroup("Week trend") {
                        VStack(alignment: .leading, spacing: 4) {
                            if hasChart {
                                WeekChart(providers: overview.providers, statuses: statuses)
                            }
                            if let resets {
                                Text(resets)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    .font(.footnote.weight(.medium))
                    .listRowInsets(EdgeInsets(top: 5, leading: 16, bottom: 5, trailing: 16))
                }
            }
        }
    }

    @ViewBuilder
    private func providerSection(_ provider: OverviewProvider) -> some View {
        let items = windows(for: provider)
        if !items.isEmpty {
            Section {
                ForEach(items) { item in
                    LimitRow(
                        title: item.title,
                        limit: item.limit,
                        provider: provider.provider,
                        dimmed: statuses[provider.provider] != "ok",
                        now: now
                    )
                    .listRowInsets(EdgeInsets(top: 5, leading: 16, bottom: 5, trailing: 16))
                }
            } header: {
                Text(displayName(provider.provider))
            }
        }
    }

    private func windows(for provider: OverviewProvider) -> [LimitItem] {
        var items: [LimitItem] = []
        if let session = provider.session {
            items.append(
                LimitItem(
                    id: "\(provider.provider)-session", title: "Session", limit: session))
        }
        if let week = provider.week {
            items.append(
                LimitItem(id: "\(provider.provider)-week", title: "Weekly", limit: week))
        }
        for (index, extra) in provider.extra.enumerated() {
            items.append(
                LimitItem(
                    id: "\(provider.provider)-extra-\(index)", title: extra.label, limit: extra))
        }
        return items
    }

    /// Advice only when everything it rests on is still current.
    private var advice: Recommendation? {
        guard let advice = overview.recommendation,
              statuses[advice.provider] == "ok",
              advice.other.map({ statuses[$0] == "ok" }) ?? true
        else { return nil }
        return advice
    }

    /// The advice as one sentence.
    private var sentence: String? {
        guard let advice else {
            return overview.recommendation == nil ? nil : "Values are not current."
        }
        let name = displayName(advice.provider)
        let other = advice.other.map(displayName) ?? ""
        let window = advice.window ?? "limit"
        let when = advice.at.map { " \(dayTime($0))" } ?? ""
        switch advice.advice {
        case "use":
            return "Use \(name): \(other)’s \(window) runs out\(advice.at.map { $0 > Date() ? when : "" } ?? "")."
                + left(advice.provider)
        case "running_out":
            return "\(name)’s \(window) runs out\(when)."
        case "both_running_out":
            return "Both are running short. \(name) lasts until\(when)."
        case "blocked":
            return "\(name) is out" + (advice.at == nil ? "." : " until\(when).")
        case "both_blocked":
            return "Both are out." + (advice.at == nil ? "" : " \(name) is back first:\(when).")
        default:
            // Nothing to act on.
            return nil
        }
    }

    private func left(_ name: String) -> String {
        guard let week = overview.providers.first(where: { $0.provider == name })?.week else { return "" }
        return " \(displayName(name)) has \(Int((100 - week.usedPercent).rounded()))% of its week left."
    }

    /// What it takes to make it to the reset, for each week that is running out.
    private var budget: String? {
        let lines = overview.providers.compactMap { provider -> String? in
            guard statuses[provider.provider] == "ok",
                  let week = provider.week, week.outlook == "will_hit",
                  let elapsed = week.elapsed, elapsed < 1
            else { return nil }
            let perDay = (100 - week.usedPercent) / ((1 - elapsed) * 7)
            return "Keep \(displayName(provider.provider)) under \(Int(perDay))% a day to make it to the reset."
        }
        return lines.isEmpty ? nil : lines.joined(separator: " ")
    }

    private var hasChart: Bool {
        overview.providers.contains { $0.week?.elapsed != nil }
    }

    private var hasWeekTrend: Bool {
        hasChart || resets != nil
    }

    private var resets: String? {
        let parts = overview.providers.compactMap { provider in
            provider.week?.resetsAt.map { "\(displayName(provider.provider)) \(dayTime($0))" }
        }
        return parts.isEmpty ? nil : "Week resets: " + parts.joined(separator: " · ")
    }
}

/// Both weeks over the share of each one's own week, against one safe pace.
struct WeekChart: View {
    let providers: [OverviewProvider]
    let statuses: [String: String]

    private struct Point: Identifiable {
        let id: String
        let series: String
        let x: Double
        let y: Double
    }

    var body: some View {
        Chart {
            ForEach([0.0, 1.0], id: \.self) { x in
                LineMark(
                    x: .value("Week", x), y: .value("Used", x * 100),
                    series: .value("Line", "safe pace")
                )
                .foregroundStyle(.gray)
                .lineStyle(StrokeStyle(lineWidth: 1, dash: [2, 4]))
            }
            ForEach(providers) { provider in
                if let week = provider.week, let elapsed = week.elapsed {
                    let tint = color(provider.provider)
                        .opacity(statuses[provider.provider] == "ok" ? 1 : 0.4)
                    ForEach(solid(provider, week: week, elapsed: elapsed)) { point in
                        LineMark(
                            x: .value("Week", point.x), y: .value("Used", point.y),
                            series: .value("Line", point.series)
                        )
                        .foregroundStyle(tint)
                        .lineStyle(StrokeStyle(lineWidth: 3, lineCap: .round, lineJoin: .round))
                    }
                    if let end = week.projection, end.count == 2 {
                        ForEach([[elapsed, week.usedPercent], end], id: \.self) { point in
                            LineMark(
                                x: .value("Week", point[0]), y: .value("Used", point[1]),
                                series: .value("Line", "\(provider.provider) projection")
                            )
                            .foregroundStyle(tint)
                            .lineStyle(StrokeStyle(lineWidth: 2, dash: [5, 4]))
                        }
                    }
                    PointMark(x: .value("Week", elapsed), y: .value("Used", week.usedPercent))
                        .foregroundStyle(tint)
                        .annotation(position: week.usedPercent > elapsed * 100 ? .topLeading : .bottomTrailing) {
                            Text("\(displayName(provider.provider)) \(Int(week.usedPercent.rounded()))%")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(tint)
                        }
                }
            }
        }
        .chartXScale(domain: 0...1)
        .chartYScale(domain: 0...100)
        .chartXAxis {
            AxisMarks(values: [0.0, 0.5, 1.0]) { value in
                let x = value.as(Double.self) ?? 0
                AxisValueLabel(anchor: x == 0 ? .topLeading : x == 1 ? .topTrailing : .top) {
                    Text(x == 0 ? "week starts" : x == 1 ? "reset" : "halfway")
                }
            }
        }
        .chartYAxis {
            AxisMarks(values: [0, 50, 100]) { value in
                AxisGridLine()
                AxisValueLabel("\(value.as(Int.self) ?? 0)%")
            }
        }
        .chartLegend(.hidden)
        .frame(height: 125)
        .padding(.vertical, 2)
    }

    /// The stored readings, ending at the current value. Nothing is made up for
    /// the part of the week without readings.
    private func solid(_ provider: OverviewProvider, week: Limit, elapsed: Double) -> [Point] {
        let earlier = provider.history.filter { $0.count == 2 && $0[0] < elapsed }
        return (earlier + [[elapsed, week.usedPercent]]).enumerated().map { index, point in
            Point(
                id: "\(provider.provider) \(index)", series: provider.provider,
                x: point[0], y: point[1]
            )
        }
    }
}

/// One window: remaining percentage, verdict, bar to the remaining share, time marker and countdown.
struct LimitRow: View {
    let title: String
    let limit: Limit
    let provider: String
    let dimmed: Bool
    let now: Date

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(title)
                        .font(.subheadline.weight(.medium))
                    verdictLine
                }
                Spacer(minLength: 0)
                Text(remainingText)
                    .font(.title2.weight(.semibold))
                    .monospacedDigit()
                    .foregroundStyle(inactive ? .secondary : .primary)
            }
            HStack(alignment: .center, spacing: 8) {
                GeometryReader { area in
                    ZStack(alignment: .leading) {
                        Capsule().fill(.quaternary)
                        Capsule()
                            .fill(inactive ? .gray : color(provider))
                            .frame(width: area.size.width * remainingShare)
                        if let elapsed = limit.elapsed {
                            Rectangle()
                                .fill(.primary)
                                .frame(width: 2, height: 12)
                                .offset(
                                    x: (area.size.width - 2)
                                        * (1 - min(max(elapsed, 0), 1))
                                )
                        }
                    }
                }
                .frame(height: 12)
                if let resetsAt = limit.resetsAt, resetsAt > now {
                    Text(countdownText(resetsAt, from: now))
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .background(.quaternary, in: Capsule())
                }
            }
        }
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private var verdictLine: some View {
        if resetPassed, let resetsAt = limit.resetsAt {
            Text("reset passed \(dayTime(resetsAt)) · not current")
                .font(.caption)
                .foregroundStyle(.secondary)
        } else {
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                Text(verdict)
                    .font(.caption)
                    .foregroundStyle(inactive ? .secondary : tint)
                if let resetsAt = limit.resetsAt {
                    Text("· resets \(dayTime(resetsAt))")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    private var resetPassed: Bool {
        guard let resetsAt = limit.resetsAt else { return false }
        return resetsAt <= now
    }

    private var inactive: Bool {
        dimmed || resetPassed
    }

    private var remainingPercent: Double {
        min(max(100 - limit.usedPercent, 0), 100)
    }

    private var remainingShare: Double {
        remainingPercent / 100
    }

    private var remainingText: String {
        "\(Int(remainingPercent.rounded()))% left"
    }

    private var verdict: String {
        switch limit.outlook {
        case "limit_reached": return "Used up"
        case "will_hit": return limit.hitsAt.map { "Out \(dayTime($0))" } ?? "Running out"
        default: return "Go ahead"
        }
    }

    private var tint: Color {
        switch limit.outlook {
        case "limit_reached": return .red
        case "will_hit": return .orange
        default: return .green
        }
    }
}
