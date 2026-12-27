import SwiftUI

enum AppTab: Hashable {
    case daily
    case mail
    case health
    case aiUsage
    case settings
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

            SettingsView()
                .tabItem {
                    Label("Settings", systemImage: "gearshape")
                }
                .tag(AppTab.settings)
        }
        .task {
            // Opening the app catches up Apple Health uploads even when another tab is selected.
            await healthModel.syncAndLoad()
        }
    }

    private static func initialTab() -> AppTab {
        #if DEBUG
        // Lets simulator runs and UI checks open a specific tab: -liosTab daily|mail|health|aiUsage|settings.
        switch UserDefaults.standard.string(forKey: "liosTab") {
        case "daily": return .daily
        case "mail": return .mail
        case "health": return .health
        case "settings": return .settings
        case "aiUsage": return .aiUsage
        default: return .daily
        }
        #else
        return .daily
        #endif
    }
}
