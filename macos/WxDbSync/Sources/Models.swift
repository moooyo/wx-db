import Foundation
import Security

/// Persisted non-secret collector & remote settings stored in `gui-config.json`.
struct AppConfig: Codable, Equatable, Sendable {
    var apiBaseURL: String
    var sshHost: String
    var remoteRoot: String
    var remoteBin: String
    var wechatDir: String
    var wxid: String
    var account: String
    var spoolDir: String
    var syncIntervalSeconds: Int
    var autoSyncEnabled: Bool
    var realtimeEnabled: Bool
    var maxMemorySpoolMiB: Int
    var spillAfterSeconds: Int
    var flushIntervalSeconds: Int

    enum CodingKeys: String, CodingKey {
        case apiBaseURL, sshHost, remoteRoot, remoteBin, wechatDir, wxid, account, spoolDir
        case syncIntervalSeconds, autoSyncEnabled
        case realtimeEnabled, maxMemorySpoolMiB, spillAfterSeconds, flushIntervalSeconds
    }

    init(
        apiBaseURL: String,
        sshHost: String,
        remoteRoot: String,
        remoteBin: String,
        wechatDir: String,
        wxid: String,
        account: String,
        spoolDir: String,
        syncIntervalSeconds: Int,
        autoSyncEnabled: Bool,
        realtimeEnabled: Bool = true,
        maxMemorySpoolMiB: Int = 64,
        spillAfterSeconds: Int = 60,
        flushIntervalSeconds: Int = 5
    ) {
        self.apiBaseURL = apiBaseURL
        self.sshHost = sshHost
        self.remoteRoot = remoteRoot
        self.remoteBin = remoteBin
        self.wechatDir = wechatDir
        self.wxid = wxid
        self.account = account
        self.spoolDir = spoolDir
        self.syncIntervalSeconds = syncIntervalSeconds
        self.autoSyncEnabled = autoSyncEnabled
        self.realtimeEnabled = realtimeEnabled
        self.maxMemorySpoolMiB = maxMemorySpoolMiB
        self.spillAfterSeconds = spillAfterSeconds
        self.flushIntervalSeconds = flushIntervalSeconds
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = AppConfig.defaultConfig()
        apiBaseURL = try c.decodeIfPresent(String.self, forKey: .apiBaseURL) ?? d.apiBaseURL
        sshHost = try c.decodeIfPresent(String.self, forKey: .sshHost) ?? d.sshHost
        remoteRoot = try c.decodeIfPresent(String.self, forKey: .remoteRoot) ?? d.remoteRoot
        remoteBin = try c.decodeIfPresent(String.self, forKey: .remoteBin) ?? d.remoteBin
        wechatDir = try c.decodeIfPresent(String.self, forKey: .wechatDir) ?? d.wechatDir
        wxid = try c.decodeIfPresent(String.self, forKey: .wxid) ?? d.wxid
        account = try c.decodeIfPresent(String.self, forKey: .account) ?? d.account
        spoolDir = try c.decodeIfPresent(String.self, forKey: .spoolDir) ?? d.spoolDir
        syncIntervalSeconds = try c.decodeIfPresent(Int.self, forKey: .syncIntervalSeconds) ?? d.syncIntervalSeconds
        autoSyncEnabled = try c.decodeIfPresent(Bool.self, forKey: .autoSyncEnabled) ?? d.autoSyncEnabled
        realtimeEnabled = try c.decodeIfPresent(Bool.self, forKey: .realtimeEnabled) ?? true
        maxMemorySpoolMiB = try c.decodeIfPresent(Int.self, forKey: .maxMemorySpoolMiB) ?? 64
        spillAfterSeconds = try c.decodeIfPresent(Int.self, forKey: .spillAfterSeconds) ?? 60
        flushIntervalSeconds = try c.decodeIfPresent(Int.self, forKey: .flushIntervalSeconds) ?? 5
    }

    static func defaultConfig() -> AppConfig {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let env = ProcessInfo.processInfo.environment
        let detected = discoverWeChatAccount(home: home)
        return AppConfig(
            apiBaseURL: env["WX_DB_API_URL"] ?? "http://127.0.0.1:8787",
            sshHost: env["WX_DB_SSH_HOST"] ?? "",
            remoteRoot: env["WX_DB_REMOTE_ROOT"] ?? "/data/wx-db",
            remoteBin: env["WX_DB_REMOTE_BIN"] ?? "/usr/local/bin/wx-db",
            wechatDir: env["WX_DB_WECHAT_DIR"] ?? detected.dir,
            wxid: env["WX_DB_WXID"] ?? detected.wxid,
            account: env["WX_DB_ACCOUNT"] ?? "personal",
            spoolDir: env["WX_DB_SPOOL_DIR"] ?? "\(home)/Library/Application Support/wx-db",
            syncIntervalSeconds: 1800,
            autoSyncEnabled: true,
            realtimeEnabled: true,
            maxMemorySpoolMiB: 64,
            spillAfterSeconds: 60,
            flushIntervalSeconds: 5
        )
    }

    static func discoverWeChatAccount(home: String) -> (dir: String, wxid: String) {
        let base = "\(home)/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files"
        if let items = try? FileManager.default.contentsOfDirectory(atPath: base) {
            for name in items.sorted() where name.hasPrefix("wxid_") {
                let full = "\(base)/\(name)"
                let parts = name.split(separator: "_")
                let wxid = parts.count >= 2 ? "\(parts[0])_\(parts[1])" : name
                return (full, wxid)
            }
        }
        return ("", "")
    }

    static var configFileURL: URL {
        let home = FileManager.default.homeDirectoryForCurrentUser
        return home
            .appendingPathComponent("Library/Application Support/wx-db", isDirectory: true)
            .appendingPathComponent("gui-config.json")
    }

    static func load() -> AppConfig {
        guard let data = try? Data(contentsOf: configFileURL),
              let cfg = try? JSONDecoder().decode(AppConfig.self, from: data)
        else {
            return .defaultConfig()
        }
        return cfg
    }

    func save() {
        let dir = Self.configFileURL.deletingLastPathComponent()
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try? FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dir.path)
        let enc = JSONEncoder()
        enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        if let data = try? enc.encode(self) {
            try? data.write(to: Self.configFileURL, options: .atomic)
            try? FileManager.default.setAttributes(
                [.posixPermissions: 0o600],
                ofItemAtPath: Self.configFileURL.path
            )
        }
    }
}

/// Keychain storage for the remote HTTP API Bearer token (never persisted in plaintext JSON).
enum KeychainStore {
    private static let service = "wx-db.api-token"
    private static let account = "default"

    static func loadToken() -> String {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess,
              let data = result as? Data,
              let str = String(data: data, encoding: .utf8)
        else {
            return ""
        }
        return str.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    static func saveToken(_ token: String) {
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        let baseQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(baseQuery as CFDictionary)
        guard !trimmed.isEmpty, let data = trimmed.data(using: .utf8) else { return }
        var addQuery = baseQuery
        addQuery[kSecValueData as String] = data
        SecItemAdd(addQuery as CFDictionary, nil)
    }
}

/// Matches `GET /api/status` JSON returned by `wx-db web`.
struct RemoteStatus: Decodable, Equatable, Sendable {
    let archive_uid: String
    let account: String
    let messages: Int
    let contacts: Int
    let blobs_present: Int
    let blobs_missing: Int
    let blobs_purged: Int
    let articles_total: Int
    let articles_pending: Int
    let moments: Int
    let statements: Int
    let index_dirty: Int
    let last_message_ts: Int?
    let last_verify_ms: Int?
    let last_backup_ms: Int?
    let corrupt_blobs: Int
}

struct DoctorReport: Decodable, Equatable, Sendable {
    let wechat_dir: String
    let shards_found: Int
    let shards_decrypted: Int
    let v2_key_detected: Bool
    let xor_tail_key: Int?
    let errors: [String]
}

struct CollectReport: Decodable, Sendable {
    let records_extracted: Int
    let blobs_staged: Int
    let shards_scanned: Int
    let shards_skipped: Int
    let batch_file: String?
}

struct SyncReport: Decodable, Sendable {
    let collected: CollectReport
    let batches_delivered: Int
}

struct MemorySpoolStatus: Decodable, Equatable, Sendable {
    let mem_bytes: Int64
    let max_mem_bytes: Int64
    let pending_records: Int
    let pending_blobs: Int
    let has_disk_spillover: Bool
    let delivered_records_total: Int
    let delivered_blobs_total: Int
    let spills_total: Int
    let recalls_captured_total: Int
    let last_error: String?
}

struct WatchFlushOutcome: Decodable, Equatable, Sendable {
    let disk_batches_delivered: Int
    let mem_records_delivered: Int
    let mem_blobs_delivered: Int
    let spilled_to_disk: Bool
    let error: String?
}

struct WatchStatusLine: Decodable, Equatable, Sendable {
    let type: String
    let ts_ms: Int64
    let message_shards: Int
    let media_shards: Int
    let pending_media: Int
    let pending_voices: Int
    let spool: MemorySpoolStatus
    let flush: WatchFlushOutcome?
}

struct PendingUpgradeItem: Decodable, Identifiable, Equatable, Sendable {
    let msg_key: String
    let room_id: String
    let role: String
    let media_md5: String
    let current_quality: String
    let expires_ms: Int64

    var id: String { "\(msg_key):\(media_md5)" }
}

struct CollectorStateFile: Decodable, Sendable {
    let source_batch: String?
    let shard_stamps: [String: AnyCodableStub]?
    let cursors: [String: AnyCodableStub]?
    let pending_upgrades: [PendingUpgradeItem]?
}

struct AnyCodableStub: Decodable, Sendable {}

struct OutboxBatchFile: Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let bytes: Int64
    let modified: Date
}

struct SpoolQueueSnapshot: Equatable, Sendable {
    var outboxBatches: [OutboxBatchFile] = []
    var stagedFileCount: Int = 0
    var stagedTotalBytes: Int64 = 0
    var shardStampCount: Int = 0
    var cursorCount: Int = 0
    var pendingUpgrades: [PendingUpgradeItem] = []

    var totalPendingWork: Int {
        outboxBatches.count + stagedFileCount
    }
}

enum SyncPhase: Equatable, Sendable {
    case idle
    case syncing
    case succeeded
    case failed(String)

    var label: String {
        switch self {
        case .idle: "待命"
        case .syncing: "正在增量同步…"
        case .succeeded: "已同步"
        case .failed: "同步异常"
        }
    }
}

struct SyncHistoryEntry: Identifiable, Equatable, Sendable {
    let id = UUID()
    let timestamp: Date
    let durationSeconds: Double
    let recordsExtracted: Int
    let blobsStaged: Int
    let batchesDelivered: Int
    let success: Bool
    let summary: String
}

enum SidebarSection: String, CaseIterable, Identifiable {
    case overview = "概览"
    case queue = "任务队列"
    case logs = "日志与诊断"
    case settings = "配置"

    var id: String { rawValue }

    var icon: String {
        switch self {
        case .overview: "sparkles.rectangle.stack"
        case .queue: "tray.full"
        case .logs: "terminal"
        case .settings: "slider.horizontal.3"
        }
    }
}
