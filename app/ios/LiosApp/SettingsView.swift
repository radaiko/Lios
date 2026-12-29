import SwiftUI

@MainActor
final class ConnectorsModel: ObservableObject {
    @Published var connectors: [ConnectorInfo] = []
    @Published var errorText: String?

    private let client = ApiClient()

    /// Connectors by the area they feed, in the server's order.
    var groups: [(name: String, connectors: [ConnectorInfo])] {
        var names: [String] = []
        for connector in connectors where !names.contains(connector.group) {
            names.append(connector.group)
        }
        return names.map { name in (name, connectors.filter { $0.group == name }) }
    }

    func load() async {
        do {
            connectors = try await client.fetchConnectors()
            errorText = nil
        } catch {
            connectors = []
            errorText = error.localizedDescription
        }
    }
}

struct SettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var url = LiosConfig.serverUrl
    @State private var token = LiosConfig.token

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("Base URL (LAN/VPN, e.g. http://…:8080)", text: $url)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .onChange(of: url) { _, newValue in
                            LiosConfig.serverUrl = newValue
                        }
                    SecureField("Bearer token", text: $token)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .onChange(of: token) { _, newValue in
                            LiosConfig.token = newValue
                        }
                } header: {
                    Text("Server")
                } footer: {
                    Text("Saved automatically on this device. Use the LAN or VPN address of your Lios server.")
                }

                Section {
                    NavigationLink("Connectors") {
                        ConnectorsView()
                    }
                    NavigationLink("Local models") {
                        LocalModelsView()
                    }
                }
            }
            .navigationTitle("Settings")
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
    }
}

struct ConnectorsView: View {
    @StateObject private var model = ConnectorsModel()

    var body: some View {
        Form {
            ForEach(model.groups, id: \.name) { group in
                Section(group.name) {
                    ForEach(group.connectors) { connector in
                        NavigationLink {
                            ConnectorDetailView(connector: connector)
                        } label: {
                            HStack {
                                Text(connector.name)
                                Spacer()
                                StatusBadge(status: connector.status)
                            }
                        }
                    }
                }
            }
            if let errorText = model.errorText {
                Section {
                    Text("Could not load: \(errorText)")
                        .foregroundStyle(.orange)
                    Button("Try again") {
                        Task { await model.load() }
                    }
                }
            }
        }
        .navigationTitle("Connectors")
        .navigationBarTitleDisplayMode(.inline)
        // Runs again when returning from a connector.
        .task {
            await model.load()
        }
        .refreshable {
            await model.load()
        }
    }
}

struct ConnectorDetailView: View {
    @State var connector: ConnectorInfo
    /// Text typed but not yet saved, by field key.
    @State private var drafts: [String: String] = [:]
    @State private var isSaving = false
    @State private var errorText: String?
    @State private var showConnect = false
    @State private var confirmDisconnect = false
    @State private var newAccount = ""
    @AppStorage(HealthVisibility.weightKey) private var showWeight = true
    @AppStorage(HealthVisibility.sleepKey) private var showSleep = true
    @AppStorage(HealthVisibility.stepsKey) private var showSteps = true

    private let client = ApiClient()

    /// Only what differs from the saved settings. A cleared URL removes the app's value.
    private var changedValues: [String: String?] {
        var changes: [String: String?] = [:]
        for field in connector.fields {
            guard let draft = drafts[field.key]?.trimmingCharacters(in: .whitespacesAndNewlines) else {
                continue
            }
            if !draft.isEmpty {
                if draft != field.value {
                    changes[field.key] = draft
                }
            } else if field.kind == "multiline" {
                // Empty is a value of its own: the model is not used.
                if field.value?.isEmpty == false {
                    changes[field.key] = ""
                }
            } else if field.kind != "secret" && field.source == "app" {
                changes.updateValue(nil, forKey: field.key)
            }
        }
        return changes
    }

    var body: some View {
        Form {
            Section {
                Toggle("Active", isOn: Binding(
                    get: { connector.enabled },
                    set: { enabled in
                        Task { await apply(ConnectorChange(enabled: enabled)) }
                    }
                ))
                HStack {
                    Text("Status")
                    Spacer()
                    StatusBadge(status: connector.status)
                }
                if let error = connector.error {
                    Text(error)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                if let notice = connector.notice {
                    Label(notice, systemImage: "exclamationmark.triangle")
                        .font(.footnote)
                        .foregroundStyle(.orange)
                }
            } footer: {
                Text("When off, nothing is collected from this source and it is not shown. Its history is kept.")
            }

            if let errorText = errorText {
                Section {
                    Text(errorText)
                        .foregroundStyle(.red)
                }
            }

            ForEach(connector.fields) { field in
                Section {
                    input(field)
                    if field.source == "app" {
                        Button("Remove value entered in the app", role: .destructive) {
                            Task { await apply(ConnectorChange(values: [field.key: nil])) }
                        }
                    }
                } header: {
                    // A switch carries its own label.
                    if field.kind != "switch" { Text(field.label) }
                } footer: {
                    Text(footer(field))
                }
            }

            if !connector.fields.isEmpty {
                Section {
                    Button("Save") {
                        Task { await apply(ConnectorChange(values: changedValues)) }
                    }
                    .disabled(changedValues.isEmpty)
                }
            }

            if connector.id == "apple_health" {
                Section {
                    Toggle("Weight", isOn: $showWeight)
                    Toggle("Sleep", isOn: $showSleep)
                    Toggle("Steps", isOn: $showSteps)
                } header: {
                    Text("Health")
                } footer: {
                    Text("What the Health tab shows. Apple Health is read and uploaded as before.")
                }
            }

            if let accounts = connector.accounts {
                accountSections(accounts)
            }

            if let feeds = connector.feeds {
                FeedSections(connector: $connector, feeds: feeds)
            }

            if let instances = connector.instances {
                InstanceSections(connector: $connector, instances: instances)
                    .id(connector.id)
            }

            if connector.login {
                Section {
                    if connector.loggedIn == true {
                        Button("Disconnect \(connector.name)", role: .destructive) {
                            confirmDisconnect = true
                        }
                    } else {
                        Button("Connect \(connector.name)") {
                            showConnect = true
                        }
                    }
                } header: {
                    Text("Account")
                }
            }
        }
        .disabled(isSaving)
        .overlay {
            if isSaving {
                ProgressView()
            }
        }
        .navigationTitle(connector.name)
        .navigationBarTitleDisplayMode(.inline)
        .confirmationDialog(
            "Disconnect \(connector.name)? The server removes its login.",
            isPresented: $confirmDisconnect,
            titleVisibility: .visible
        ) {
            Button("Disconnect", role: .destructive) {
                Task { await disconnect() }
            }
        }
        .sheet(isPresented: $showConnect, onDismiss: { Task { await reload() } }) {
            if connector.id == "claude" {
                ClaudeConnectView(onConnected: {})
            } else {
                CodexConnectView(onConnected: {})
            }
        }
    }

    @ViewBuilder
    private func input(_ field: ConnectorField) -> some View {
        let text = Binding(
            get: { drafts[field.key] ?? field.value ?? "" },
            set: { drafts[field.key] = $0 }
        )
        if field.kind == "switch" {
            Toggle(field.label, isOn: Binding(
                get: { text.wrappedValue == "true" || text.wrappedValue == "1" },
                set: { text.wrappedValue = $0 ? "true" : "false" }
            ))
        } else if field.kind == "model" {
            Picker(field.label, selection: text) {
                ForEach(field.options ?? [], id: \.self) { Text($0).tag($0) }
            }
        } else if field.kind == "multiline" {
            TextEditor(text: text)
                .frame(minHeight: 160)
                .accessibilityLabel(field.label)
        } else if field.kind == "secret" {
            SecureField(field.source == "unset" ? "Enter value" : "Enter a new value to replace", text: text)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
        } else {
            TextField(field.kind == "url" ? "http://…" : "Enter value", text: text)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .keyboardType(field.kind == "url" ? .URL : field.kind == "number" ? .numberPad : .default)
        }
    }

    @ViewBuilder
    private func accountSections(_ accounts: [ConnectorAccount]) -> some View {
        Section {
            ForEach(accounts) { account in
                VStack(alignment: .leading, spacing: 4) {
                    Toggle(account.name, isOn: Binding(
                        get: { account.enabled },
                        set: { enabled in
                            Task { await apply(ConnectorChange(accounts: [account.name: enabled])) }
                        }
                    ))
                    if account.enabled {
                        StatusBadge(status: account.status)
                    }
                    if let error = account.error {
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                }
                .swipeActions {
                    Button("Remove", role: .destructive) {
                        Task { await apply(ConnectorChange(accounts: [account.name: nil])) }
                    }
                }
            }
            TextField("Account name on the mail server", text: $newAccount)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .submitLabel(.done)
                .onSubmit { addAccount() }
            Button("Add account") {
                addAccount()
            }
            .disabled(newAccount.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        } header: {
            Text("Accounts")
        } footer: {
            Text("Swipe to remove an account. Mail already fetched is kept.")
        }
    }

    private func addAccount() {
        let name = newAccount.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else { return }
        Task {
            await apply(ConnectorChange(accounts: [name: true]))
            if errorText == nil {
                newAccount = ""
            }
        }
    }

    private func footer(_ field: ConnectorField) -> String {
        let source = sourceText(field.source)
        switch field.key {
        case "model": return "Models are set up under Settings, Local models."
        case "prompt" where connector.id == "documents":
            let origin = field.source == "server" ? "Built in or set in the server configuration." : source
            return "\(origin) Say which documents need action. Empty turns classification off."
        case "url" where connector.id == "documents":
            return "\(source) The MCP server, not the Paperless web page."
        case "prompt":
            return "\(source) Say what you want to read. Empty shows every new item unfiltered."
        default: return source
        }
    }

    private func sourceText(_ source: String) -> String {
        switch source {
        case "app": return "Set in the app."
        case "server": return "Set in the server configuration."
        default: return "Not set."
        }
    }

    private func apply(_ change: ConnectorChange) async {
        await run {
            connector = try await client.updateConnector(connector.id, change: change)
            // Keep typed text when only the switch changed.
            for key in change.values.keys {
                drafts[key] = nil
            }
        }
    }

    private func disconnect() async {
        await run {
            connector = try await client.disconnectConnector(connector.id)
        }
    }

    private func reload() async {
        await run {
            let all = try await client.fetchConnectors()
            connector = all.first { $0.id == connector.id } ?? connector
        }
    }

    private func run(_ action: () async throws -> Void) async {
        isSaving = true
        defer { isSaving = false }
        do {
            try await action()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }
}
