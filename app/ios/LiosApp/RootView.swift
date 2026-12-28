import SwiftUI

enum AppTab: Hashable {
    case daily
    case mail
    case news
    case health
    case aiUsage
}

struct RootTabView: View {
    @State private var selectedTab: AppTab = Self.initialTab()
    @StateObject private var healthModel = HealthModel()

    var body: some View {
        TabView(selection: $selectedTab) {
            DailyView(health: healthModel, tab: $selectedTab)
                .tabItem {
                    Label("Daily", systemImage: "sun.max")
                }
                .tag(AppTab.daily)

            MailView()
                .tabItem {
                    Label("Mail", systemImage: "envelope")
                }
                .tag(AppTab.mail)

            NewsView()
                .tabItem {
                    Label("News", systemImage: "newspaper")
                }
                .tag(AppTab.news)

            HealthView(model: healthModel)
                .tabItem {
                    Label("Health", systemImage: "heart")
                }
                .tag(AppTab.health)

            AIUsageView()
                .tabItem {
                    Label("AI Usage", systemImage: "sparkles")
                }
                .tag(AppTab.aiUsage)
        }
        .task {
            // Opening the app catches up Apple Health uploads even when another tab is selected.
            await healthModel.syncAndLoad()
        }
    }

    private static func initialTab() -> AppTab {
        #if DEBUG
        // Lets simulator runs and UI checks open a specific tab: -liosTab daily|mail|news|health|aiUsage.
        switch UserDefaults.standard.string(forKey: "liosTab") {
        case "daily": return .daily
        case "mail": return .mail
        case "news": return .news
        case "health": return .health
        case "aiUsage": return .aiUsage
        default: return .daily
        }
        #else
        return .daily
        #endif
    }
}
