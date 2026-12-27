import SwiftUI

enum AppTab: Hashable {
    case daily
    case health
    case aiUsage
    case settings
}

struct RootTabView: View {
    @State private var selectedTab: AppTab = Self.initialTab()
    @StateObject private var healthModel = HealthModel()

    var body: some View {
        TabView(selection: $selectedTab) {
            DailyView()
                .tabItem {
                    Label("Daily", systemImage: "sun.max")
                }
                .tag(AppTab.daily)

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
        // Lets simulator runs and UI checks open a specific tab: -liosTab daily|health|aiUsage|settings.
        switch UserDefaults.standard.string(forKey: "liosTab") {
        case "daily": return .daily
        case "health": return .health
        case "settings": return .settings
        default: return .aiUsage
        }
        #else
        return .aiUsage
        #endif
    }
}

struct DailyView: View {
    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 10) {
                Text("Car, solar, finance, infrastructure and mail will appear here as those sections are added.")
                    .foregroundStyle(.secondary)
                Text("AI Usage and Health are ready in their tabs.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Spacer()
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
            .toolbar(.hidden, for: .navigationBar)
        }
    }
}
