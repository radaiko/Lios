import Combine
import SwiftUI

/// Today at a glance: a tile per indicator, then the mail not seen yet.
struct DailyView: View {
    @ObservedObject var health: HealthModel
    @Binding var tab: AppTab
    @StateObject private var usage = UsageModel()
    // Looking here does not count as having seen the mail; only the Mail tab does.
    @StateObject private var mail = MailModel(marksOpened: false)
    @Environment(\.scenePhase) private var scenePhase
    @State private var path: [String] = []
    @State private var visible = false
    @State private var clock = Date()

    var body: some View {
        NavigationStack(path: $path) {
            List {
                let errors = [health.errorText, usage.errorText, mail.errorText].compactMap { $0 }
                if let error = errors.first {
                    Section { warning("Could not refresh: \(error)") }
                }
                Section {
                    LazyVGrid(columns: [GridItem(spacing: 12), GridItem()], spacing: 12) {
                        ForEach(tiles) { tile in
                            Button { tab = tile.tab } label: { TileView(tile: tile) }
                                // Each tile takes its own taps, not the whole row.
                                .buttonStyle(.borderless)
                        }
                    }
                    .listRowInsets(EdgeInsets())
                    .listRowBackground(Color.clear)
                }
                mailSection
            }
            .toolbar(.hidden, for: .navigationBar)
            .refreshable {
                await health.syncAndLoad()
                await load()
            }
            .navigationDestination(for: String.self) { id in
                MailDetailView(model: mail, id: id)
            }
        }
        .onAppear {
            visible = true
            Task { await load() }
        }
        .onDisappear { visible = false }
        .onChange(of: scenePhase) { old, new in
            if visible, old == .background, new != .background {
                Task { await load() }
            }
        }
        .onReceive(Timer.publish(every: 15, on: .main, in: .common).autoconnect()) { _ in
            clock = Date()
        }
    }

    private func load() async {
        async let healthLoad: Void = health.loadLatest()
        async let usageLoad: Void = usage.load()
        async let mailLoad: Void = mail.load()
        _ = await (healthLoad, usageLoad, mailLoad)
    }

    // MARK: - Tiles

    private var tiles: [Tile] {
        healthTiles + usageTiles
    }

    private var healthTiles: [Tile] {
        let response = health.response
        // Turned off in Settings: no tiles rather than empty ones.
        if response?.status == "disabled" { return [] }
        let current = response.map { health.effectiveStatus($0, at: clock) == "ok" } ?? false

        var weight = Tile(title: "Weight", symbol: "scalemass", color: .pink, tab: .health)
        if let latest = response?.latest {
            weight.value = "\(healthFormatWeight(latest.value)) \(latest.unit)"
            var note = Calendar.current.isDateInToday(latest.measuredAt)
                ? "Today"
                : latest.measuredAt.formatted(.dateTime.weekday(.abbreviated).day().month(.abbreviated))
            if let trend = response?.weightTrend, abs(trend.delta) >= 0.2 {
                note += " · \(trend.delta < 0 ? "↓" : "↑") \(healthFormatWeight(abs(trend.delta))) kg"
            }
            weight.note = note
        }

        var sleep = Tile(title: "Sleep", symbol: "bed.double", color: .indigo, tab: .health)
        if let night = response?.sleep?.lastNight {
            sleep.value = duration(night.asleepMinutes)
            if let usual = response?.sleep?.usual {
                let difference = night.asleepMinutes - usual.asleepMinutes
                sleep.note = "\(duration(difference)) \(difference < 0 ? "under" : "over") usual"
            } else {
                sleep.note = "Last night"
            }
        }

        var steps = Tile(title: "Steps", symbol: "figure.walk", color: .green, tab: .health)
        if let today = response?.steps?.today {
            steps.value = today.formatted()
            if let usual = response?.steps?.usualByNow {
                let difference = today - usual
                steps.note = "\(abs(difference).formatted()) \(difference < 0 ? "behind" : "ahead of") usual"
            } else {
                steps.note = "Today"
            }
        }

        return [weight, sleep, steps].map { tile in
            var tile = tile
            if tile.value != nil, !current {
                tile.note = "Not up to date"
                tile.dimmed = true
            }
            return tile
        }
    }

    private var usageTiles: [Tile] {
        guard let response = usage.response else { return [] }
        return response.sources.map { source in
            let current = usage.errorText == nil && source.status == "ok"
                && source.fetchedAt.map {
                    clock.timeIntervalSince($0) <= Double(response.staleAfterSeconds)
                } ?? true
            var tile = Tile(
                title: source.displayName, symbol: "sparkles",
                color: source.provider == "claude" ? .orange : source.provider == "codex" ? .blue : .teal,
                tab: .aiUsage)
            if source.provider == "openrouter" {
                if let balance = source.values?.balance {
                    tile.value = String(format: "$%.2f", balance.amount)
                    tile.note = source.derived?.spendPerDay.map {
                        "About \(Int(max(balance.amount / $0, 0))) days left"
                    } ?? "Balance left"
                }
            } else {
                tile.title += " week"
                let provider = response.overview.providers.first { $0.provider == source.provider }
                if let week = provider?.week {
                    tile.value = "\(Int(week.usedPercent.rounded()))%"
                    switch week.outlook {
                    case "limit_reached": tile.note = "Used up"
                    case "will_hit":
                        tile.note = week.hitsAt.map {
                            "Out \($0.formatted(.dateTime.weekday(.abbreviated).hour().minute()))"
                        } ?? "Running out"
                    case "on_track": tile.note = "On track"
                    default: tile.note = "Used so far"
                    }
                }
            }
            if !current {
                tile.note = source.status == "not_connected" ? "Not connected" : "Not up to date"
                tile.dimmed = true
            }
            return tile
        }
    }

    // MARK: - Mail

    /// Mail new since the Mail tab was last opened and not dealt with here, the pressing
    /// ones first.
    private func unseen(_ response: MailResponse) -> [MailItem] {
        func rank(_ item: MailItem) -> Int {
            switch MailBucket(rawValue: item.bucket) {
            case .important: return 0
            case .actionNeeded: return 1
            default: return 2
            }
        }
        return response.items
            .filter { $0.isNew && $0.readState != "read" && $0.readState != "pending" }
            .sorted { (rank($0), $1.receivedAt) < (rank($1), $0.receivedAt) }
    }

    @ViewBuilder
    private var mailSection: some View {
        if let response = mail.response, response.enabled, !response.accounts.isEmpty {
            if let error = mail.actionErrorText {
                Section { warning(error) }
            }
            let items = unseen(response)
            Section {
                if items.isEmpty {
                    // "Nothing new" only when every account was actually read.
                    Text(response.complete ? "Nothing new." : "Nothing new to show.")
                        .foregroundStyle(.secondary)
                }
                ForEach(items) { item in
                    NavigationLink(value: item.id) {
                        MailRow(item: item)
                    }
                    .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                        Button("Delete", systemImage: "trash", role: .destructive) {
                            Task { await mail.act(item, .delete) }
                        }
                        Button("Archive", systemImage: "archivebox") {
                            Task { await mail.act(item, .archive) }
                        }
                        .tint(.indigo)
                    }
                }
            } header: {
                Text("New mail")
            } footer: {
                if !response.complete {
                    Text("Not every account is up to date; mail may be missing.")
                }
            }
        }
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }
}

private struct Tile: Identifiable {
    var title: String
    let symbol: String
    let color: Color
    let tab: AppTab
    /// `nil` when there is nothing to show; never shown as zero.
    var value: String?
    var note = "No data"
    var dimmed = false

    var id: String { title }
}

private struct TileView: View {
    let tile: Tile

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            // Not a Label: in a list it keeps a wide column for the icon.
            HStack(spacing: 5) {
                Image(systemName: tile.symbol)
                Text(tile.title)
            }
                .font(.caption.weight(.semibold))
                .foregroundStyle(tile.color)
            Text(tile.value ?? "—")
                .font(.title.weight(.bold))
                .monospacedDigit()
                // Named colors: inside a button the hierarchical ones take the tint.
                .foregroundStyle(tile.dimmed ? Color.secondary : Color.primary)
            Text(tile.note)
                .font(.caption)
                .foregroundStyle(Color.secondary)
        }
        .lineLimit(1)
        .minimumScaleFactor(0.7)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(14)
        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 20))
        .accessibilityElement(children: .combine)
    }
}
