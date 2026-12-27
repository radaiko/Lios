import Foundation

enum MailBucket: String, CaseIterable, Identifiable {
    case important
    case actionNeeded = "action_needed"
    case fyi
    case newsletter
    case unclassified

    var id: String { rawValue }

    /// The categories an owner can choose.
    static let choices: [MailBucket] = [.important, .actionNeeded, .fyi, .newsletter]

    var title: String {
        switch self {
        case .important: return "Important"
        case .actionNeeded: return "Action needed"
        case .fyi: return "FYI"
        case .newsletter: return "Newsletter"
        case .unclassified: return "Unclassified"
        }
    }
}

struct MailAccountStatus: Decodable, Identifiable {
    let account: String
    let status: String
    let errorKind: String?
    let reason: String?
    let lastSuccessAt: Date?
    /// `nil` when this account has never been fetched.
    let counts: [String: Int]?

    var id: String { account }

    enum CodingKeys: String, CodingKey {
        case account
        case status
        case errorKind = "error_kind"
        case reason
        case lastSuccessAt = "last_success_at"
        case counts
    }
}

struct MailClassifierStatus: Decodable {
    let status: String
    let reason: String?
}

struct MailItem: Decodable, Identifiable, Hashable {
    let account: String
    let emailId: String
    let subject: String
    let sender: String
    let receivedAt: Date
    let snippet: String?
    var bucket: String
    var readState: String
    /// "archive" or "delete" when that was asked for and failed.
    let failedAction: String?
    let isNew: Bool

    var id: String { "\(account)/\(emailId)" }

    enum CodingKeys: String, CodingKey {
        case account
        case emailId = "email_id"
        case subject
        case sender
        case receivedAt = "received_at"
        case snippet
        case bucket
        case readState = "read_state"
        case failedAction = "failed_action"
        case isNew = "new"
    }
}

struct MailResponse: Decodable {
    /// Kept as sent, to hand back unchanged.
    let generatedAt: String
    let enabled: Bool
    let since: String?
    let accounts: [MailAccountStatus]
    let counts: [String: Int]?
    let complete: Bool
    let classifier: MailClassifierStatus
    var items: [MailItem]

    enum CodingKeys: String, CodingKey {
        case generatedAt = "generated_at"
        case enabled
        case since
        case accounts
        case counts
        case complete
        case classifier
        case items
    }
}

struct MailReadResponse: Decodable {
    struct Result: Decodable {
        let readState: String

        enum CodingKeys: String, CodingKey {
            case readState = "read_state"
        }
    }

    let items: [Result]
}
