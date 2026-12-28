import SwiftUI

/// Documents added since Lios started looking, those needing action highlighted.
struct DocumentsView: View {
    @ObservedObject var model: DocumentsModel
    @State private var opened: Int? = Self.initialDocument()

    var body: some View {
        List {
            if let error = model.errorText {
                Section { warning("Could not refresh: \(error)") }
            }
            if let response = model.response {
                content(response)
            }
        }
        .navigationTitle("Documents")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable { await model.load() }
        .navigationDestination(item: $opened) { id in
            DocumentDetailView(model: model, id: id)
        }
    }

    @ViewBuilder
    private func content(_ response: DocumentsResponse) -> some View {
        if !response.enabled {
            Section { Text("Documents is turned off in Settings.").foregroundStyle(.secondary) }
        } else {
            status(response)
            Section {
                if response.items.isEmpty {
                    Text(emptyText(response)).foregroundStyle(.secondary)
                }
                ForEach(response.items) { item in
                    Button {
                        opened = item.id
                    } label: {
                        DocumentRow(item: item)
                    }
                    .buttonStyle(.plain)
                }
            } header: {
                if let new = response.newCount, let action = response.needsActionCount {
                    Text("\(new) new · \(action) need\(action == 1 ? "s" : "") action")
                }
            }
        }
    }

    @ViewBuilder
    private func status(_ response: DocumentsResponse) -> some View {
        let unread = !["ok", "pending"].contains(response.source.status)
        if unread || response.ai.status == "needs_key" || response.ai.status == "failing" {
            Section {
                if unread {
                    warning("Paperless: \(response.source.error ?? "not up to date")")
                }
                if response.ai.status == "needs_key" {
                    warning("Not classified: needs model key.")
                } else if response.ai.status == "failing" {
                    warning("Classification is failing; \(response.ai.pending) not classified yet.")
                }
            }
        }
    }

    /// Why the list is empty; "nothing new" only when the server was read.
    private func emptyText(_ response: DocumentsResponse) -> String {
        if response.newCount == nil { return "Paperless has not been read yet." }
        return response.source.status == "ok" ? "Nothing new." : "Nothing to show."
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .foregroundStyle(.orange)
    }

    private static func initialDocument() -> Int? {
        #if DEBUG
        // Lets simulator runs open one document, once: -liosDocument <id>.
        let id = UserDefaults.standard.integer(forKey: "liosDocument")
        return id > 0 ? id : nil
        #else
        return nil
        #endif
    }
}

private struct DocumentRow: View {
    let item: DocumentItem

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: item.needsAction == true ? "exclamationmark.circle.fill" : "doc")
                .foregroundStyle(item.needsAction == true ? Color.orange : Color.secondary)
                .accessibilityLabel(item.needsAction == true ? "Needs action" : "Document")
            VStack(alignment: .leading, spacing: 4) {
                Text(item.name)
                    .font(.subheadline.weight(item.new ? .semibold : .regular))
                    .foregroundStyle(item.new ? Color.primary : Color.secondary)
                if item.needsAction == true, let reason = item.reason {
                    Text(reason).font(.footnote).foregroundStyle(.orange)
                } else if item.needsAction == nil {
                    Text("Not classified yet").font(.footnote).foregroundStyle(.secondary)
                }
                Text([item.correspondent, item.dateText].compactMap { $0 }.joined(separator: " · "))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

/// One document's details. Opening it is what counts as seen.
private struct DocumentDetailView: View {
    @ObservedObject var model: DocumentsModel
    let id: Int

    private var item: DocumentItem? {
        model.response?.items.first { $0.id == id }
    }

    var body: some View {
        List {
            if let item {
                Section {
                    Text(item.name).font(.headline)
                    if item.needsAction == true {
                        Label(
                            item.actions.isEmpty
                                ? "Needs action"
                                : "Needs action: \(item.actions.joined(separator: ", "))",
                            systemImage: "exclamationmark.circle.fill"
                        )
                        .foregroundStyle(.orange)
                    }
                    Text(item.needsAction == nil ? "Not classified yet" : item.reason ?? "")
                        .foregroundStyle(.secondary)
                }
                Section {
                    row("From", item.correspondent)
                    row("Type", item.documentType)
                    row("Date", item.dateText)
                    row("Added", item.addedAt.formatted(date: .abbreviated, time: .shortened))
                    row("Tags", item.tags.isEmpty ? nil : item.tags.joined(separator: ", "))
                }
                if !item.snippet.isEmpty {
                    Section("Beginning of the text") {
                        Text(item.snippet).font(.footnote)
                    }
                }
                if let url = item.url.flatMap(URL.init(string:)) {
                    Section {
                        Link("Open in Paperless", destination: url)
                    }
                }
            }
        }
        .navigationTitle("Document")
        .navigationBarTitleDisplayMode(.inline)
        // Again once the list has arrived.
        .task(id: item != nil) { await model.markSeen(id) }
    }

    @ViewBuilder
    private func row(_ label: String, _ value: String?) -> some View {
        if let value {
            LabeledContent(label, value: value)
        }
    }
}
