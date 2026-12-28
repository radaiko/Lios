import Combine
import SwiftUI

/// Today at a glance: a tile per indicator, then the mail not seen yet.
struct DailyView: View {
    @ObservedObject var health: HealthModel
    @Binding var tab: AppTab
    @StateObject private var usage = UsageModel()
    @StateObject private var home = HomeModel()
    @StateObject private var news = NewsModel()
    @StateObject private var calendar = CalendarModel()
    @StateObject private var documents = DocumentsModel()
    @StateObject private var infra = InfraModel()
    @State private var showSettings = Self.initialSettings()
    @State private var section = Self.initialSection()
    // Looking here does not count as having seen the mail; only the Mail tab does.
    @StateObject private var mail = MailModel(marksOpened: false)
    @Environment(\.scenePhase) private var scenePhase
    @State private var path: [String] = []
    @State private var visible = false
    @State private var clock = Date()
    @Environment(\.dynamicTypeSize) private var typeSize

    /// Three tiles beside each other fit up to the default text size.
    private var columnCount: Int {
        if typeSize.isAccessibilitySize { return 1 }
        return typeSize > .large ? 2 : 3
    }

    var body: some View {
        NavigationStack(path: $path) {
            List {
                let errors = [health.errorText, usage.errorText, mail.errorText, home.errorText, news.errorText, calendar.errorText, documents.errorText, infra.errorText].compactMap { $0 }
                if let error = errors.first {
                    Section { warning("Could not refresh: \(error)") }
                }
                Section {
                    // Not lazy: a lazy grid in a list does not draw tiles that arrive on top.
                    Grid(horizontalSpacing: 8, verticalSpacing: 8) {
                        let all = tiles
                        let columns = columnCount
                        ForEach(Array(stride(from: 0, to: all.count, by: columns)), id: \.self) { start in
                            GridRow {
                                ForEach(start..<start + columns, id: \.self) { index in
                                    if index < all.count {
                                        tileButton(all[index])
                                    } else {
                                        Color.clear.gridCellUnsizedAxes([.horizontal, .vertical])
                                    }
                                }
                            }
                        }
                    }
                    .listRowInsets(EdgeInsets())
                    .listRowBackground(Color.clear)
                }
                mailSection
            }
            // Tight, so the mail starts on the first screen.
            .listSectionSpacing(.compact)
            .contentMargins(.top, 8, for: .scrollContent)
            .navigationTitle("Daily")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                // In the bar, not the list: it takes no height and stays in reach.
                ToolbarItem(placement: .topBarLeading) {
                    Button("Month and year recap", systemImage: "calendar.badge.clock") { section = .recap }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button("Settings", systemImage: "gearshape") { showSettings = true }
                }
            }
            .sheet(isPresented: $showSettings, onDismiss: { Task { await load() } }) {
                SettingsView()
            }
            .refreshable {
                await health.syncAndLoad()
                await load()
            }
            .navigationDestination(item: $section) { section in
                switch section {
                case .car: CarView(model: home)
                case .solar: SolarView(model: home)
                case .calendar: CalendarView(model: calendar)
                case .documents: DocumentsView(model: documents)
                case .infrastructure: InfrastructureView(model: infra)
                case .recap: RecapView()
                }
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
        async let homeLoad: Void = home.load()
        async let newsLoad: Void = news.load()
        async let calendarLoad: Void = calendar.load()
        async let documentsLoad: Void = documents.load()
        async let infraLoad: Void = infra.load()
        _ = await (healthLoad, usageLoad, mailLoad, homeLoad, newsLoad, calendarLoad, documentsLoad, infraLoad)
    }

    private func tileButton(_ tile: Tile) -> some View {
        Button { open(tile.target) } label: { TileView(tile: tile) }
            // Each tile takes its own taps, not the whole row.
            .buttonStyle(.borderless)
    }

    private func open(_ target: TileTarget) {
        switch target {
        case .tab(let selected): tab = selected
        case .section(let selected): section = selected
        }
    }

    private static func initialSection() -> HomeSection? {
        #if DEBUG
        // Lets simulator runs open a detail screen: -liosSection car|solar|calendar|documents|infrastructure|recap.
        return UserDefaults.standard.string(forKey: "liosSection").flatMap(HomeSection.init)
        #else
        return nil
        #endif
    }

    private static func initialSettings() -> Bool {
        #if DEBUG
        // Lets simulator runs open Settings: -liosSettings 1.
        return UserDefaults.standard.bool(forKey: "liosSettings")
        #else
        return false
        #endif
    }

    // MARK: - Tiles

    private var tiles: [Tile] {
        infraTiles + calendarTiles + documentTiles + carTiles + solarTiles + healthTiles + newsTiles + usageTiles
    }

    private var calendarTiles: [Tile] {
        // Every calendar turned off: no tile.
        guard let response = calendar.response, response.enabled else { return [] }
        var tile = Tile(title: "Calendar", symbol: "calendar", color: .red, target: .section(.calendar))
        if response.sources.allSatisfy({ $0.status == "not_configured" }) {
            tile.note = "Not set up"
        }
        if let today = response.days?.first {
            // What is still ahead; whole-day events count all day.
            let left = today.events.filter { $0.allDay || ($0.endDate ?? .distantPast) > clock }
            tile.value = "\(left.count)"
            let next = left.first { !$0.allDay } ?? left.first
            tile.note = next.map { "\($0.startTime ?? "All day") \($0.title)" } ?? "Nothing more today"
            // A count from yesterday's answer or with a source missing is not today's.
            if !response.complete || calendar.errorText != nil || !today.isToday(at: clock) {
                tile.note = "Not up to date"
                tile.dimmed = true
            }
        }
        return [tile]
    }

    private var infraTiles: [Tile] {
        guard let response = infra.response else { return [] }
        // Every infrastructure connector turned off: no tile.
        guard response.sources.contains(where: { $0.status != "disabled" }) else { return [] }
        var tile = Tile(
            title: "Infrastructure", symbol: "server.rack", color: .teal,
            target: .section(.infrastructure))
        let counts = response.counts
        let unreached = response.sources.filter(\.unreached)
        let current = infra.errorText == nil && unreached.isEmpty
        if counts.configured == 0 {
            tile.note = "Not set up"
        } else if counts.open > 0 {
            tile.value = "\(counts.open)"
            let shown = unreached.isEmpty ? 2 : 1
            var names = response.problems.prefix(shown).map(\.name).joined(separator: ", ")
            if !unreached.isEmpty {
                names = "\(unreached.count) not reached · \(names)"
            }
            tile.note = infra.errorText == nil ? names : "Not up to date"
            tile.dimmed = infra.errorText != nil
        } else if current {
            tile.value = "0"
            tile.note = "All fine"
        } else {
            // Never a zero while something was not looked at.
            tile.note = infra.errorText != nil ? "Not up to date"
                : unreached.count == 1 ? "Not reached: \(unreached[0].name)"
                : "\(unreached.count) not reached"
            tile.dimmed = true
        }
        return [tile]
    }

    private var documentTiles: [Tile] {
        // Turned off in Settings: no tile.
        guard let response = documents.response, response.enabled else { return [] }
        var tile = Tile(
            title: "Documents", symbol: "doc.text", color: .cyan, target: .section(.documents))
        tile.value = response.newCount.map { "\($0)" }
        let action = response.needsActionCount ?? 0
        if response.source.status == "not_connected" {
            tile.note = "Not connected"
            tile.dimmed = true
        } else if documents.errorText != nil || response.source.status != "ok" {
            tile.note = "Not up to date"
            tile.dimmed = true
        } else if response.ai.status == "needs_key" {
            tile.note = "Needs model key"
        } else if action > 0 {
            tile.note = "\(action) need\(action == 1 ? "s" : "") action"
        } else if response.ai.status == "failing" {
            tile.note = "Classifying fails"
        } else {
            tile.note = "New"
        }
        return [tile]
    }

    private var carTiles: [Tile] {
        homeTiles(home.car, title: "Car", symbol: "car", color: .blue, section: .car) { (tile: inout Tile, car: CarValues) in
            tile.value = car.batteryPercent.value.map { "\(homeNumber($0, digits: 0))%" }
            var notes: [String] = []
            if car.locks.value?.contains(where: { $0.open == true }) == true {
                notes.append("Unlocked")
            }
            if car.openings.value?.contains(where: { $0.open == true }) == true {
                notes.append("Open")
            }
            if car.chargingState.current?.lowercased() == "charging" {
                notes.append("Charging")
            }
            if let range = car.range.text {
                notes.append(range)
            }
            // "Locked" only when every lock said so.
            if car.locks.state == "ok", car.locks.value?.allSatisfy({ $0.open == false }) == true {
                notes.append("Locked")
            }
            tile.note = notes.isEmpty ? "No data" : notes.prefix(2).joined(separator: " · ")
            if car.batteryPercent.state == "stale" {
                tile.note = "Battery stale"
                tile.dimmed = true
            }
        }
    }

    private var solarTiles: [Tile] {
        homeTiles(home.solar, title: "Solar", symbol: "sun.max", color: .orange, section: .solar) { (tile: inout Tile, solar: SolarValues) in
            tile.value = solar.power.text
            tile.note = solar.today.current.flatMap { _ in solar.today.text.map { "\($0) today" } }
                ?? "No value for today"
            if solar.power.state == "stale" {
                tile.note = "Not up to date"
                tile.dimmed = true
            }
            // Without a power sensor, today's production is the headline.
            if solar.power.state == "not_configured" {
                tile.value = solar.today.current.flatMap { _ in solar.today.text }
                tile.note = tile.value == nil ? "No value for today" : "Today"
            }
        }
    }

    /// One tile per source; none when Home Assistant is off.
    private func homeTiles<Payload: Decodable>(
        _ response: HomeResponse<Payload>?, title: String, symbol: String, color: Color,
        section: HomeSection, fill: (inout Tile, Payload) -> Void
    ) -> [Tile] {
        guard let response, response.enabled else { return [] }
        let empty = Tile(title: title, symbol: symbol, color: color, target: .section(section))
        if response.sources.isEmpty {
            var tile = empty
            tile.note = "Not set up"
            return [tile]
        }
        return response.sources.map { source in
            var tile = empty
            if response.sources.count > 1 {
                tile.title += " · \(source.source)"
            }
            if let values = source.values {
                fill(&tile, values)
            }
            let current = home.errorText == nil && source.status == "ok"
                && source.fetchedAt.map {
                    clock.timeIntervalSince($0) <= Double(response.staleAfterSeconds)
                } ?? false
            if !current {
                tile.note = source.status == "not_connected" ? "Not connected" : "Not up to date"
                tile.dimmed = true
            }
            return tile
        }
    }

    private var healthTiles: [Tile] {
        let response = health.response
        // Turned off in Settings: no tiles rather than empty ones.
        if response?.status == "disabled" { return [] }
        let current = response.map { health.effectiveStatus($0, at: clock) == "ok" } ?? false

        var weight = Tile(title: "Weight", symbol: "scalemass", color: .pink, target: .tab(.health))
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

        var sleep = Tile(title: "Sleep", symbol: "bed.double", color: .indigo, target: .tab(.health))
        if let night = response?.sleep?.lastNight {
            sleep.value = duration(night.asleepMinutes)
            if let usual = response?.sleep?.usual {
                let difference = night.asleepMinutes - usual.asleepMinutes
                sleep.note = "\(duration(difference)) \(difference < 0 ? "under" : "over") usual"
            } else {
                sleep.note = "Last night"
            }
        }

        var steps = Tile(title: "Steps", symbol: "figure.walk", color: .green, target: .tab(.health))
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

    private var newsTiles: [Tile] {
        // Turned off in Settings: no tile.
        guard let response = news.response, response.enabled else { return [] }
        var tile = Tile(title: "News", symbol: "newspaper", color: .brown, target: .tab(.news))
        tile.value = response.unreadRelevant.map { "\($0)" }
        if response.feeds.isEmpty {
            tile.note = "Not set up"
        } else if news.errorText != nil || !response.feeds.contains(where: { $0.status == "ok" }) {
            tile.note = "Not up to date"
            tile.dimmed = true
        } else if response.ai.status == "needs_key" {
            tile.note = "Needs model key"
        } else if response.ai.status == "failing" {
            tile.note = "Ranking fails"
        } else if response.feeds.contains(where: { $0.status == "failed" }) {
            tile.note = "A feed failed"
        } else {
            tile.note = "Unread"
        }
        return [tile]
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
                target: .tab(.aiUsage))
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

enum HomeSection: String, Identifiable {
    case car
    case solar
    case calendar
    case documents
    case infrastructure
    case recap

    var id: String { rawValue }
}

private enum TileTarget {
    case tab(AppTab)
    case section(HomeSection)
}

private struct Tile: Identifiable {
    var title: String
    let symbol: String
    let color: Color
    let target: TileTarget
    /// `nil` when there is nothing to show; never shown as zero.
    var value: String?
    var note = "No data"
    var dimmed = false

    var id: String { title }
}

private struct TileView: View {
    let tile: Tile
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        VStack(alignment: .leading, spacing: 1) {
            // Not a Label: in a list it keeps a wide column for the icon.
            HStack(spacing: 3) {
                Image(systemName: tile.symbol)
                // The end tells two installations apart.
                Text(tile.title)
                    .truncationMode(.middle)
            }
                .font(.caption2.weight(.semibold))
                .foregroundStyle(tile.color)
            Text(tile.value ?? "—")
                .font(.title3.weight(.bold))
                .monospacedDigit()
                // Named colors: inside a button the hierarchical ones take the tint.
                .foregroundStyle(tile.dimmed ? Color.secondary : Color.primary)
            Text(tile.note)
                .font(.caption2)
                .foregroundStyle(Color.secondary)
                // A long name is cut off rather than shrunk until it is hard to read.
                .minimumScaleFactor(0.8)
        }
        // At accessibility sizes a tile has the whole width and may wrap.
        .lineLimit(typeSize.isAccessibilitySize ? nil : 1)
        .minimumScaleFactor(0.7)
        .multilineTextAlignment(.leading)
        // Without this the grid squeezes wrapped text back into the height of one line.
        .fixedSize(horizontal: false, vertical: typeSize.isAccessibilitySize)
        .padding(.horizontal, 8)
        .padding(.vertical, 7)
        // As tall as the tallest tile in the row, also when a neighbour's text was scaled down.
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 14))
        .accessibilityElement(children: .combine)
    }
}
