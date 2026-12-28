import SwiftUI

/// Home Assistant instances or service checks: one row each, and adding another.
struct InstanceSections: View {
    @Binding var connector: ConnectorInfo
    let instances: [ConnectorInstance]
    @State private var newName = ""
    @State private var errorText: String?

    private let client = ApiClient()

    private var isChecks: Bool { connector.id == "checks" }

    var body: some View {
        Section {
            ForEach(instances) { instance in
                NavigationLink {
                    InstanceView(connector: $connector, name: instance.name)
                } label: {
                    HStack {
                        Text(instance.name)
                        Spacer()
                        StatusBadge(status: instance.status)
                    }
                }
            }
            TextField(isChecks ? "Name of a new check" : "Name of a new instance", text: $newName)
                .autocorrectionDisabled()
                .submitLabel(.done)
                .onSubmit { add() }
            Button(isChecks ? "Add check" : "Add instance") { add() }
                .disabled(trimmed.isEmpty)
            if let errorText {
                Text(errorText).foregroundStyle(.red)
            }
        } header: {
            Text(isChecks ? "Checks" : "Instances")
        } footer: {
            Text(isChecks
                ? "Each check asks one address and reports whether it answers as expected."
                : "Each instance has its own address, token and entities. Lios only reads from them.")
        }
    }

    private var trimmed: String {
        newName.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func add() {
        let name = trimmed
        guard !name.isEmpty else { return }
        Task {
            do {
                connector = try await client.updateConnector(
                    connector.id, change: ConnectorChange(instances: [name: InstanceChange()]))
                newName = ""
                errorText = nil
            } catch {
                errorText = error.localizedDescription
            }
        }
    }
}

/// One instance: its address, token and which entity fills which role.
struct InstanceView: View {
    @Binding var connector: ConnectorInfo
    let name: String
    /// Text typed but not yet saved, by field or role key.
    @State private var drafts: [String: String] = [:]
    @State private var isSaving = false
    @State private var errorText: String?
    @State private var confirmRemove = false
    @Environment(\.dismiss) private var dismiss

    private let client = ApiClient()

    private var instance: ConnectorInstance? {
        connector.instances?.first { $0.name == name }
    }

    var body: some View {
        Form {
            if let instance {
                content(instance)
            }
        }
        .disabled(isSaving)
        .overlay {
            if isSaving { ProgressView() }
        }
        .navigationTitle(name)
        .navigationBarTitleDisplayMode(.inline)
        .confirmationDialog(
            connector.id == "checks" ? "Remove \(name)?" : "Remove \(name)? Its history is kept.",
            isPresented: $confirmRemove,
            titleVisibility: .visible
        ) {
            Button("Remove", role: .destructive) {
                Task {
                    if await apply(nil) { dismiss() }
                }
            }
        }
    }

    @ViewBuilder
    private func content(_ instance: ConnectorInstance) -> some View {
        Section {
            Toggle("Active", isOn: Binding(
                get: { instance.enabled },
                set: { enabled in
                    Task { await apply(InstanceChange(enabled: enabled)) }
                }
            ))
            HStack {
                Text("Status")
                Spacer()
                StatusBadge(status: instance.status)
            }
            if let error = instance.error {
                Text(error).font(.footnote).foregroundStyle(.secondary)
            }
        }

        ForEach(instance.fields) { field in
            Section {
                input(field)
                if field.source == "app" {
                    Button("Remove value entered in the app", role: .destructive) {
                        Task { await apply(InstanceChange(values: [field.key: nil])) }
                    }
                }
            } header: {
                // A switch carries its own label.
                if field.kind != "switch" { Text(field.label) }
            } footer: {
                Text(sourceText(field.source))
            }
        }

        if !instance.roles.isEmpty {
            roles(instance, section: "car", title: "Car entities")
            roles(instance, section: "solar", title: "Solar entities")
        }

        Section {
            Button("Save") {
                Task { await apply(changes(instance)) }
            }
            .disabled(drafts.isEmpty)
            // Next to Save: the form is long.
            if let errorText {
                Text(errorText).foregroundStyle(.red)
            }
            Button(connector.id == "checks" ? "Remove check" : "Remove instance", role: .destructive) {
                confirmRemove = true
            }
        }
    }

    private func input(_ field: ConnectorField) -> some View {
        let text = draft(field.key, saved: field.value ?? "")
        return Group {
            if field.kind == "switch" {
                Toggle(field.label, isOn: Binding(
                    get: { text.wrappedValue == "true" || text.wrappedValue == "1" },
                    set: { text.wrappedValue = $0 ? "true" : "false" }
                ))
            } else if field.kind == "secret" {
                SecureField(field.source == "unset" ? "Enter value" : "Enter a new value to replace", text: text)
            } else {
                TextField(field.kind == "url" ? "http://…" : "Default", text: text)
                    .keyboardType(field.kind == "url" ? .URL : field.kind == "number" ? .numberPad : .default)
            }
        }
        .textInputAutocapitalization(.never)
        .autocorrectionDisabled()
    }

    private func roles(_ instance: ConnectorInstance, section: String, title: String) -> some View {
        Section {
            ForEach(instance.roles.filter { $0.section == section }) { role in
                VStack(alignment: .leading, spacing: 2) {
                    Text(role.label).font(.caption).foregroundStyle(.secondary)
                    TextField(
                        role.multiple ? "entity_id, one per line" : "entity_id",
                        text: draft(role.key, saved: role.entities.joined(separator: "\n")),
                        axis: role.multiple ? .vertical : .horizontal
                    )
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                }
            }
        } header: {
            Text(title)
        } footer: {
            Text("Every entity is optional. Without one the value shows as not configured.")
        }
    }

    private func draft(_ key: String, saved: String) -> Binding<String> {
        Binding(
            get: { drafts[key] ?? saved },
            set: { drafts[key] = $0 }
        )
    }

    /// What was typed. A cleared URL removes the app's value; a cleared role unsets it.
    private func changes(_ instance: ConnectorInstance) -> InstanceChange {
        var change = InstanceChange()
        for field in instance.fields {
            guard let draft = drafts[field.key]?.trimmingCharacters(in: .whitespacesAndNewlines) else {
                continue
            }
            if !draft.isEmpty {
                if draft != field.value { change.values[field.key] = draft }
            } else if field.kind != "secret" && field.source == "app" {
                change.values.updateValue(nil, forKey: field.key)
            }
        }
        for role in instance.roles {
            guard let draft = drafts[role.key] else { continue }
            let ids = draft.split(whereSeparator: { $0.isWhitespace || $0 == "," }).map(String.init)
            if ids != role.entities { change.roles[role.key] = ids }
        }
        return change
    }

    private func sourceText(_ source: String) -> String {
        switch source {
        case "app": return "Set in the app."
        case "server": return "Set in the server configuration."
        default: return "Not set."
        }
    }

    /// A nil change removes the instance.
    @discardableResult
    private func apply(_ change: InstanceChange?) async -> Bool {
        isSaving = true
        defer { isSaving = false }
        do {
            var update = ConnectorChange()
            update.instances.updateValue(change, forKey: name)
            connector = try await client.updateConnector(connector.id, change: update)
            // Keep typed text when only the switch changed.
            if change?.enabled == nil { drafts = [:] }
            errorText = nil
            return true
        } catch {
            errorText = error.localizedDescription
            return false
        }
    }
}
