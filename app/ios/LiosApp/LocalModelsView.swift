import SwiftUI

/// A local model behind LiteLLM, as Mail and News can choose it.
struct LocalModel: Decodable, Identifiable {
    let name: String
    let model: String
    /// "app", "server" or "unset".
    let modelSource: String
    let keySource: String
    /// The connectors that have chosen it.
    let usedBy: [String]

    var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, model
        case modelSource = "model_source"
        case keySource = "key_source"
        case usedBy = "used_by"
    }
}

private struct LocalModelList: Decodable {
    let models: [LocalModel]
}

extension ApiClient {
    func fetchModels() async throws -> [LocalModel] {
        let data = try await data(for: request(path: "/v1/models", method: "GET"))
        return try LiosJSON.decoder().decode(LocalModelList.self, from: data).models
    }

    /// Nil removes the model, or for the default one what was entered in the app. A nil
    /// value removes just that.
    func changeModel(_ name: String, values: [String: String?]?) async throws -> [LocalModel] {
        let path = name.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? name
        var request = try request(path: "/v1/models/\(path)", method: values == nil ? "DELETE" : "PUT")
        if let values {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONEncoder().encode(["values": values])
        }
        // Mail and News try again before the server answers.
        request.timeoutInterval = 90
        let data = try await data(for: request)
        return try LiosJSON.decoder().decode(LocalModelList.self, from: data).models
    }
}

/// The local models: one row each, and adding another.
struct LocalModelsView: View {
    @State private var models: [LocalModel] = []
    @State private var newName = ""
    @State private var newModel = ""
    @State private var newKey = ""
    @State private var isSaving = false
    @State private var errorText: String?

    private let client = ApiClient()

    private var name: String { newName.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        Form {
            if let errorText {
                Section { Text(errorText).foregroundStyle(.red) }
            }
            Section {
                ForEach(models) { model in
                    NavigationLink {
                        LocalModelView(models: $models, model: model)
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(model.name)
                            Text(summary(model)).font(.footnote).foregroundStyle(.secondary)
                        }
                    }
                }
            } header: {
                Text("Models")
            } footer: {
                Text("Mail and News each choose one. Use local models only: mail text goes to them.")
            }
            Section("New model") {
                TextField("Name in Lios", text: $newName)
                    .autocorrectionDisabled()
                TextField("Model name in LiteLLM", text: $newModel)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                SecureField("Model key", text: $newKey)
                Button("Add model") {
                    Task { await add() }
                }
                .disabled(isSaving || name.isEmpty || newModel.isEmpty || newKey.isEmpty)
            }
        }
        .navigationTitle("Local models")
        .navigationBarTitleDisplayMode(.inline)
        .task { await load() }
    }

    private func summary(_ model: LocalModel) -> String {
        var parts = [model.model]
        if model.keySource == "unset" { parts.append("no key") }
        if !model.usedBy.isEmpty { parts.append("used by \(model.usedBy.joined(separator: ", "))") }
        return parts.joined(separator: " · ")
    }

    private func load() async {
        do {
            models = try await client.fetchModels()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }

    private func add() async {
        guard !models.contains(where: { $0.name == name }) else {
            errorText = "A model with this name exists already."
            return
        }
        isSaving = true
        defer { isSaving = false }
        do {
            models = try await client.changeModel(name, values: ["model": newModel, "key": newKey])
            newName = ""
            newModel = ""
            newKey = ""
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }
}

/// One model: its name in LiteLLM and its key.
struct LocalModelView: View {
    @Binding var models: [LocalModel]
    let model: LocalModel
    @State private var modelName: String
    @State private var key = ""
    @State private var isSaving = false
    @State private var errorText: String?
    @Environment(\.dismiss) private var dismiss

    private let client = ApiClient()

    init(models: Binding<[LocalModel]>, model: LocalModel) {
        _models = models
        self.model = model
        _modelName = State(initialValue: model.model)
    }

    /// Only what was typed.
    private var changes: [String: String?] {
        var changes: [String: String?] = [:]
        let typed = modelName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !typed.isEmpty && typed != model.model { changes["model"] = typed }
        if !key.isEmpty { changes["key"] = key }
        return changes
    }

    private var isDefault: Bool { model.name == "default" }

    var body: some View {
        Form {
            Section("Model name in LiteLLM") {
                TextField("Model name", text: $modelName)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            }
            Section {
                SecureField(model.keySource == "unset" ? "Enter value" : "Enter a new value to replace", text: $key)
            } header: {
                Text("Model key")
            } footer: {
                Text(model.keySource == "server" ? "Set in the server configuration."
                    : model.keySource == "app" ? "Set in the app." : "Not set.")
            }
            Section {
                Button("Save") {
                    Task { await apply(changes) }
                }
                .disabled(changes.isEmpty)
                if isDefault {
                    if model.modelSource == "app" || model.keySource == "app" {
                        Button("Remove values entered in the app", role: .destructive) {
                            Task { await apply(nil) }
                        }
                    }
                } else {
                    Button("Remove model", role: .destructive) {
                        Task { await apply(nil) }
                    }
                }
                if let errorText {
                    Text(errorText).foregroundStyle(.red)
                }
            }
        }
        .disabled(isSaving)
        .navigationTitle(model.name)
        .navigationBarTitleDisplayMode(.inline)
    }

    private func apply(_ values: [String: String?]?) async {
        isSaving = true
        defer { isSaving = false }
        do {
            models = try await client.changeModel(model.name, values: values)
            dismiss()
        } catch {
            errorText = error.localizedDescription
        }
    }
}
