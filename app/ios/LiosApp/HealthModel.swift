import Foundation
import HealthKit

enum HealthAccessState: Equatable {
    case checking
    case unavailable
    case notAnswered
    case denied
    case noData
    case available
    case failed(String)
}

enum HealthSyncError: LocalizedError {
    case unavailable
    case denied
    case anchorStorageFailed

    var errorDescription: String? {
        switch self {
        case .unavailable:
            return "Apple Health is not available on this device."
        case .denied:
            return "Apple Health access was not allowed."
        case .anchorStorageFailed:
            return "The Apple Health sync anchor could not be saved."
        }
    }
}

@MainActor
final class HealthModel: ObservableObject {
    @Published var response: HealthResponse?
    @Published var errorText: String?
    @Published var uploadErrorText: String?
    @Published var activityErrorText: String?
    @Published var access: HealthAccessState = .checking
    @Published var isLoading = false
    @Published var isUploading = false
    @Published var lastLoadedAt: Date?
    @Published var lastSyncAt: Date?
    @Published private(set) var isSyncing = false

    private let client = ApiClient()
    private let store = HKHealthStore()
    private let anchorKey = "lios.health.anchor"
    private let anchorServerKey = "lios.health.anchorServerUrl"
    // Matches the server's MAX_BATCH for POST /v1/uploads/health.
    private let batchSize = 5000

    private struct AnchorQueryResult {
        let samples: [HKQuantitySample]
        let deletedIds: [String]
        let anchor: HKQueryAnchor?
    }

    private var weightType: HKQuantityType? {
        HKObjectType.quantityType(forIdentifier: .bodyMass)
    }

    private var stepType: HKQuantityType { HKQuantityType(.stepCount) }
    private var sleepType: HKCategoryType { HKCategoryType(.sleepAnalysis) }

    private var readTypes: Set<HKObjectType> {
        [HKQuantityType(.bodyMass), stepType, sleepType]
    }

    /// Upload new Apple Health weight samples and deletions, then load the server payload.
    func syncAndLoad() async {
        // Turned off in Settings: read and upload nothing. The sync anchor stays, so
        // turning it on again catches up.
        if (try? await client.fetchHealthLatest())?.status == "disabled" {
            uploadErrorText = nil
        } else {
            await syncHealth()
            await syncActivity()
        }
        await loadLatest()
    }

    func loadLatest() async {
        isLoading = true
        defer { isLoading = false }
        do {
            response = try await client.fetchHealthLatest()
            lastLoadedAt = Date()
            errorText = nil
        } catch {
            errorText = error.localizedDescription
        }
    }

    func effectiveStatus(_ response: HealthResponse, at clock: Date) -> String {
        guard response.status == "ok" else { return response.status }
        if errorText != nil {
            return "stale"
        }
        if let uploaded = response.lastUploadedAt,
           clock.timeIntervalSince(uploaded) > Double(response.staleAfterSeconds) {
            return "stale"
        }
        return response.status
    }

    private func normalizedServerUrl() -> String {
        LiosConfig.serverUrl.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func serverConfigured() -> Bool {
        !normalizedServerUrl().isEmpty
            && !LiosConfig.token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    private func syncHealth() async {
        guard !isSyncing else { return }
        guard HKHealthStore.isHealthDataAvailable(), let type = weightType else {
            access = .unavailable
            return
        }
        // Nothing can be uploaded without a configured server; keep the local state quiet.
        guard serverConfigured() else { return }

        isSyncing = true
        defer { isSyncing = false }
        isUploading = true
        defer { isUploading = false }
        uploadErrorText = nil

        do {
            try await ensureAuthorization()
            let serverUrl = normalizedServerUrl()
            let anchor = loadAnchor(for: serverUrl)
            let result = try await anchoredQuery(type: type, anchor: anchor)
            let items = result.samples.map(makeItem)
            let deletedIds = result.deletedIds

            if items.isEmpty && deletedIds.isEmpty {
                // No changes since the anchor: re-upload the latest sample (idempotent) so
                // the server knows the app checked in and the data does not turn stale.
                guard let latest = try await queryLatestSample() else {
                    access = .noData
                    lastSyncAt = Date()
                    return
                }
                access = .available
                _ = try await client.uploadHealth([makeItem(latest)], deletedIds: [])
                lastSyncAt = Date()
                return
            }

            access = .available
            try await uploadInBatches(items: items, deletedIds: deletedIds)
            // Persist the anchor only once every batch of this query was accepted by
            // the server. A failed upload re-queries from the old anchor and re-sends
            // batches idempotently.
            if let newAnchor = result.anchor {
                try saveAnchor(newAnchor, serverUrl: serverUrl)
            }
            lastSyncAt = Date()
        } catch let error as HKError where error.code == .errorAuthorizationNotDetermined {
            // The permission sheet was closed without an answer, for example because the
            // app was left while it was open. Not a failure: the next sync asks again.
            access = .notAnswered
        } catch let error as HealthSyncError {
            if case .denied = error {
                access = .denied
            } else {
                access = .unavailable
            }
            uploadErrorText = error.localizedDescription
        } catch {
            if access == .checking {
                access = .failed(error.localizedDescription)
            } else {
                uploadErrorText = error.localizedDescription
            }
        }
    }

    /// Steps and sleep of the last 35 days, replacing what the server holds for them.
    /// Trackers rewrite these after the fact, so there is no anchor to follow.
    private func syncActivity() async {
        guard HKHealthStore.isHealthDataAvailable(), serverConfigured() else { return }
        activityErrorText = nil
        let calendar = Calendar.current
        let today = calendar.startOfDay(for: Date())
        guard let since = calendar.date(byAdding: .day, value: -35, to: today) else { return }
        do {
            try await ensureAuthorization()
            try await uploadActivity(
                try await hourlySteps(since: since),
                metrics: ["steps"], since: since)
            try await uploadActivity(
                try await sleepSamples(since: since),
                metrics: ["sleep_asleep", "sleep_core", "sleep_deep", "sleep_rem"], since: since)
        } catch let error as HKError where error.code == .errorAuthorizationNotDetermined {
            access = .notAnswered
        } catch {
            activityErrorText = error.localizedDescription
        }
    }

    private func uploadActivity(
        _ items: [HealthUploadItem],
        metrics: [String],
        since: Date
    ) async throws {
        // Nothing read can also mean no access: keep what the server has.
        guard !items.isEmpty else { return }
        var replace: HealthReplace? = HealthReplace(metrics: metrics, from: since)
        for start in stride(from: 0, to: items.count, by: batchSize) {
            let batch = Array(items[start..<min(start + batchSize, items.count)])
            _ = try await client.uploadHealth(batch, deletedIds: [], replace: replace)
            replace = nil
        }
    }

    /// Hourly totals as Health computes them, so iPhone and Watch are not counted twice.
    private func hourlySteps(since: Date) async throws -> [HealthUploadItem] {
        try await withCheckedThrowingContinuation { continuation in
            let query = HKStatisticsCollectionQuery(
                quantityType: stepType,
                quantitySamplePredicate: HKQuery.predicateForSamples(
                    withStart: since, end: nil, options: .strictStartDate),
                options: .cumulativeSum,
                anchorDate: since,
                intervalComponents: DateComponents(hour: 1)
            )
            query.initialResultsHandler = { _, collection, error in
                if let error = error as? HKError, error.code == .errorNoData {
                    continuation.resume(returning: [])
                    return
                }
                if let error {
                    continuation.resume(throwing: error)
                    return
                }
                let items = (collection?.statistics() ?? []).compactMap { hour -> HealthUploadItem? in
                    guard let sum = hour.sumQuantity() else { return nil }
                    return HealthUploadItem(
                        id: "steps-\(Int(hour.startDate.timeIntervalSince1970))",
                        metric: "steps",
                        value: sum.doubleValue(for: .count()).rounded(),
                        unit: "count",
                        measuredAt: hour.startDate
                    )
                }
                continuation.resume(returning: items)
            }
            store.execute(query)
        }
    }

    /// Time asleep only; time in bed and awake are not uploaded.
    private func sleepSamples(since: Date) async throws -> [HealthUploadItem] {
        try await withCheckedThrowingContinuation { continuation in
            let query = HKSampleQuery(
                sampleType: sleepType,
                predicate: HKQuery.predicateForSamples(
                    withStart: since, end: nil, options: .strictStartDate),
                limit: HKObjectQueryNoLimit,
                sortDescriptors: nil
            ) { _, samples, error in
                if let error {
                    continuation.resume(throwing: error)
                    return
                }
                let items = (samples as? [HKCategorySample] ?? []).compactMap {
                    sample -> HealthUploadItem? in
                    let metric: String
                    switch HKCategoryValueSleepAnalysis(rawValue: sample.value) {
                    case .asleepUnspecified: metric = "sleep_asleep"
                    case .asleepCore: metric = "sleep_core"
                    case .asleepDeep: metric = "sleep_deep"
                    case .asleepREM: metric = "sleep_rem"
                    default: return nil
                    }
                    let minutes = sample.endDate.timeIntervalSince(sample.startDate) / 60
                    guard minutes > 0, minutes <= 1440 else { return nil }
                    return HealthUploadItem(
                        id: sample.uuid.uuidString,
                        metric: metric,
                        value: minutes,
                        unit: "min",
                        measuredAt: sample.startDate
                    )
                }
                continuation.resume(returning: items)
            }
            store.execute(query)
        }
    }

    private func ensureAuthorization() async throws {
        // Asking again is harmless once access was decided; HealthKit only shows the
        // prompt while the read status is still undetermined.
        let success = try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Bool, Error>) in
            // All at once, so that there is one permission sheet.
            store.requestAuthorization(toShare: [], read: readTypes) { success, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: success)
                }
            }
        }
        if !success {
            throw HealthSyncError.denied
        }
    }

    private func anchoredQuery(
        type: HKQuantityType,
        anchor: HKQueryAnchor?
    ) async throws -> AnchorQueryResult {
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<AnchorQueryResult, Error>) in
            let query = HKAnchoredObjectQuery(
                type: type,
                predicate: nil,
                anchor: anchor,
                limit: HKObjectQueryNoLimit
            ) { _, samples, deletedObjects, newAnchor, error in
                if let error {
                    continuation.resume(throwing: error)
                    return
                }
                let quantitySamples = (samples as? [HKQuantitySample]) ?? []
                let deletedIds = (deletedObjects ?? []).map { $0.uuid.uuidString }
                continuation.resume(returning: AnchorQueryResult(
                    samples: quantitySamples,
                    deletedIds: deletedIds,
                    anchor: newAnchor
                ))
            }
            store.execute(query)
        }
    }

    private func queryLatestSample() async throws -> HKQuantitySample? {
        guard let type = weightType else { return nil }
        return try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<HKQuantitySample?, Error>) in
            let query = HKSampleQuery(
                sampleType: type,
                predicate: nil,
                limit: 1,
                sortDescriptors: [
                    NSSortDescriptor(key: HKSampleSortIdentifierStartDate, ascending: false)
                ]
            ) { _, samples, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: (samples as? [HKQuantitySample])?.first)
                }
            }
            store.execute(query)
        }
    }

    private func makeItem(_ sample: HKQuantitySample) -> HealthUploadItem {
        let kg = sample.quantity.doubleValue(for: HKUnit.gramUnit(with: .kilo))
        return HealthUploadItem(
            id: sample.uuid.uuidString,
            metric: "weight",
            value: kg,
            unit: "kg",
            measuredAt: sample.startDate
        )
    }

    private func uploadInBatches(
        items: [HealthUploadItem],
        deletedIds: [String]
    ) async throws {
        var sampleStart = 0
        var deleteStart = 0
        while sampleStart < items.count || deleteStart < deletedIds.count {
            let sampleEnd = min(sampleStart + batchSize, items.count)
            let deleteEnd = min(deleteStart + batchSize, deletedIds.count)
            let sampleBatch = sampleStart < sampleEnd
                ? Array(items[sampleStart..<sampleEnd]) : []
            let deleteBatch = deleteStart < deleteEnd
                ? Array(deletedIds[deleteStart..<deleteEnd]) : []
            _ = try await client.uploadHealth(sampleBatch, deletedIds: deleteBatch)
            sampleStart = sampleEnd
            deleteStart = deleteEnd
        }
    }

    private func loadAnchor(for serverUrl: String) -> HKQueryAnchor? {
        let defaults = UserDefaults.standard
        guard defaults.string(forKey: anchorServerKey) == serverUrl,
              let data = defaults.data(forKey: anchorKey) else {
            clearAnchor()
            return nil
        }
        do {
            return try NSKeyedUnarchiver.unarchivedObject(
                ofClass: HKQueryAnchor.self,
                from: data
            )
        } catch {
            clearAnchor()
            return nil
        }
    }

    private func saveAnchor(_ anchor: HKQueryAnchor, serverUrl: String) throws {
        do {
            let data = try NSKeyedArchiver.archivedData(
                withRootObject: anchor,
                requiringSecureCoding: true
            )
            let defaults = UserDefaults.standard
            defaults.set(data, forKey: anchorKey)
            defaults.set(serverUrl, forKey: anchorServerKey)
        } catch {
            throw HealthSyncError.anchorStorageFailed
        }
    }

    private func clearAnchor() {
        let defaults = UserDefaults.standard
        defaults.removeObject(forKey: anchorKey)
        defaults.removeObject(forKey: anchorServerKey)
    }
}
