import Foundation
import HealthKit

enum HealthAccessState: Equatable {
    case checking
    case unavailable
    case denied
    case noData
    case available
    case failed(String)
}

enum HealthSyncError: LocalizedError {
    case unavailable
    case denied

    var errorDescription: String? {
        switch self {
        case .unavailable:
            return "Apple Health is not available on this device."
        case .denied:
            return "Apple Health access was not allowed."
        }
    }
}

@MainActor
final class HealthModel: ObservableObject {
    @Published var response: HealthResponse?
    @Published var errorText: String?
    @Published var uploadErrorText: String?
    @Published var access: HealthAccessState = .checking
    @Published var isLoading = false
    @Published var isUploading = false
    @Published var lastLoadedAt: Date?
    @Published var lastSyncAt: Date?
    @Published private(set) var isSyncing = false

    private let client = ApiClient()
    private let store = HKHealthStore()
    private let markKey = "lios.health.lastUploadedAt"
    // Matches the server's MAX_BATCH for POST /v1/uploads/health.
    private let batchSize = 5000

    private var weightType: HKQuantityType? {
        HKObjectType.quantityType(forIdentifier: .bodyMass)
    }

    /// Upload new Apple Health weight samples, then load the server's Health payload.
    func syncAndLoad() async {
        await syncHealth()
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

    private func serverConfigured() -> Bool {
        !LiosConfig.serverUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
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
            try await ensureAuthorization(type)
            if let mark = loadMark() {
                let newSamples = try await querySamples(after: mark)
                if newSamples.isEmpty {
                    // No new samples: re-upload the latest one (idempotent) so the server
                    // knows the app checked in and does not mark the data stale.
                    guard let latest = try await queryLatestSample() else {
                        access = .noData
                        lastSyncAt = Date()
                        return
                    }
                    access = .available
                    _ = try await client.uploadHealth([makeItem(latest)])
                    lastSyncAt = Date()
                    return
                }
                access = .available
                try await uploadInBatches(newSamples.map(makeItem))
            } else {
                // First sync: backfill the whole Health history in batches.
                let allSamples = try await querySamples(after: nil)
                guard !allSamples.isEmpty else {
                    access = .noData
                    lastSyncAt = Date()
                    return
                }
                access = .available
                try await uploadInBatches(allSamples.map(makeItem))
            }
            lastSyncAt = Date()
        } catch let error as HealthSyncError {
            if case .denied = error {
                access = .denied
            } else {
                access = .unavailable
            }
            uploadErrorText = error.localizedDescription
        } catch {
            uploadErrorText = error.localizedDescription
            if access == .checking {
                access = .failed(error.localizedDescription)
            }
        }
    }

    private func ensureAuthorization(_ type: HKQuantityType) async throws {
        if store.authorizationStatus(for: type) == .sharingDenied {
            throw HealthSyncError.denied
        }
        let shouldRequest = try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Bool, Error>) in
            store.getRequestStatusForAuthorization(toShare: [], read: [type]) { status, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: status == .shouldRequest)
                }
            }
        }
        guard shouldRequest else { return }
        let success = try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<Bool, Error>) in
            store.requestAuthorization(toShare: [], read: [type]) { success, error in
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

    private func querySamples(after: Date?) async throws -> [HKQuantitySample] {
        guard let type = weightType else { return [] }
        let predicate = after.map {
            HKQuery.predicateForSamples(withStart: $0, end: nil, options: [])
        }
        return try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<[HKQuantitySample], Error>) in
            let query = HKSampleQuery(
                sampleType: type,
                predicate: predicate,
                limit: HKObjectQueryNoLimit,
                sortDescriptors: [
                    NSSortDescriptor(key: HKSampleSortIdentifierStartDate, ascending: true)
                ]
            ) { _, samples, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: (samples as? [HKQuantitySample]) ?? [])
                }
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

    private func uploadInBatches(_ items: [HealthUploadItem]) async throws {
        var start = 0
        while start < items.count {
            let end = min(start + batchSize, items.count)
            let batch = Array(items[start..<end])
            _ = try await client.uploadHealth(batch)
            // Advance the high-water mark only after the batch was accepted, so a
            // failed upload resumes from the last accepted sample (re-uploads are
            // idempotent on the server).
            if let last = batch.map(\.measuredAt).max() {
                if let existing = loadMark(), existing >= last {
                    // keep the existing mark
                } else {
                    saveMark(last)
                }
            }
            start = end
        }
    }

    private func loadMark() -> Date? {
        guard let seconds = UserDefaults.standard.object(forKey: markKey) as? Double else {
            return nil
        }
        return Date(timeIntervalSince1970: seconds)
    }

    private func saveMark(_ date: Date) {
        UserDefaults.standard.set(date.timeIntervalSince1970, forKey: markKey)
    }
}
