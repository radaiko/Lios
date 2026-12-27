import SwiftUI

enum AppTab: Hashable {
    case daily
    case health
    case aiUsage
    case settings
}

struct RootTabView: View {
    @State private var selectedTab: AppTab = .aiUsage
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
}

struct DailyView: View {
    var body: some View {
        NavigationStack {
            ContentUnavailableView {
                Label("Daily overview", systemImage: "sun.max")
            } description: {
                Text("Car, solar, finance, infrastructure and mail will appear here as those sections are added.")
            } actions: {
                Text("AI Usage is ready now in its own tab.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            .navigationTitle("Daily")
        }
    }
}
