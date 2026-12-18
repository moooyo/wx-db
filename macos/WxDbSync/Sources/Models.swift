import Foundation
import OSLog
import Security

/// Persisted non-secret collector & remote settings stored in `gui-config.json`.
struct AppConfig: Codable, Equatable, Sendable {
    var apiBaseURL: String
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
        case apiBaseURL, wechatDir, wxid, account, spoolDir
        case syncIntervalSeconds, autoSyncEnabled
        case realtimeEnabled, maxMemorySpoolMiB, spillAfterSeconds, flushIntervalSeconds
    }

    init(
        apiBaseURL: String,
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
            apiBaseURL: env["WX_DB_SERVER_URL"] ?? "http://127.0.0.1:8787",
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

    static func inferWxid(from directoryPath: String) -> String? {
        let name = URL(fileURLWithPath: directoryPath).lastPathComponent
        guard name.hasPrefix("wxid_") else { return nil }
        let parts = name.split(separator: "_")
        return parts.count >= 2 ? "\(parts[0])_\(parts[1])" : name
    }

    static var configFileURL: URL {
        let home = FileManager.default.homeDirectoryForCurrentUser
        return home
            .appendingPathComponent("Library/Application Support/wx-db", isDirectory: true)
            .appendingPathComponent("gui-config.json")
    }

    static var configFileExists: Bool {
        FileManager.default.fileExists(atPath: configFileURL.path)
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

    var serverHostDisplay: String {
        let trimmed = apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "未配置服务器" }
        if let url = URL(string: trimmed), let host = url.host, !host.isEmpty {
            if let port = url.port {
                return "\(host):\(port)"
            }
            return host
        }
        return trimmed
    }
}

/// Keychain storage for the HTTPS sync Bearer token (`WX_DB_SYNC_TOKEN`) and WeChat DB raw key.
enum KeychainStore {
    private static let service = "wx-db.sync-token"
    private static let account = "default"
    private static let wechatKeyService = "wx-db.wechat-key"
    private static let logger = Logger(subsystem: "com.wx-db.sync", category: "KeychainStore")

    /// Read the 64-hex WeChat SQLCipher raw key directly via Security.framework (`SecItemCopyMatching`)
    /// matching `crates/wx-collector/src/wechat/keychain.rs` (`service = "wx-db.wechat-key"`, `account`).
    /// Returns `nil` when absent so the Rust collector can still fall back to CLI/env lookup.
    static func loadWeChatKey(account: String) -> String? {
        let trimmedAccount = account.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedAccount.isEmpty else { return nil }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: wechatKeyService,
            kSecAttrAccount as String: trimmedAccount,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess,
              let data = result as? Data,
              let str = String(data: data, encoding: .utf8)
        else {
            return nil
        }
        let trimmedKey = str.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmedKey.isEmpty ? nil : trimmedKey
    }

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

    @discardableResult
    static func saveToken(_ token: String) -> OSStatus {
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        let baseQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let deleteStatus = SecItemDelete(baseQuery as CFDictionary)
        if deleteStatus != errSecSuccess && deleteStatus != errSecItemNotFound {
            logger.error("SecItemDelete failed with OSStatus \(deleteStatus)")
            return deleteStatus
        }
        guard !trimmed.isEmpty, let data = trimmed.data(using: .utf8) else {
            return errSecSuccess
        }
        var addQuery = baseQuery
        addQuery[kSecValueData as String] = data
        let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
        if addStatus != errSecSuccess {
            logger.error("SecItemAdd failed with OSStatus \(addStatus)")
        }
        return addStatus
    }
}

/// Matches `GET /api/sync/status` JSON returned by `wx-db web`.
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
    let last_catchup_sync_ms: Int64?
    let catchup_syncs: UInt64?
    let catchup_error: String?
    let watch_mode: String?
}

struct PendingUpgradeItem: Decodable, Identifiable, Equatable, Sendable {
    let msg_key: String
    let room_id: String
    let slot: String?
    let role: String
    let media_md5: String
    let current_quality: String
    let expires_ms: Int64
    let filename: String?

    init(
        msg_key: String,
        room_id: String,
        slot: String? = nil,
        role: String,
        media_md5: String,
        current_quality: String,
        expires_ms: Int64,
        filename: String? = nil
    ) {
        self.msg_key = msg_key
        self.room_id = room_id
        self.slot = slot
        self.role = role
        self.media_md5 = media_md5
        self.current_quality = current_quality
        self.expires_ms = expires_ms
        self.filename = filename
    }

    var id: String {
        "\(msg_key):\(slot ?? "main"):\(role):\(media_md5):\(filename ?? "")"
    }

    var isVideo: Bool {
        role.lowercased().contains("video")
    }

    var roleDisplay: String {
        switch role.lowercased() {
        case let r where r.contains("video"): "视频"
        case let r where r.contains("voice"): "语音"
        case let r where r.contains("file"): "文件"
        case let r where r.contains("image"): "图片"
        default: role
        }
    }

    var roleIcon: String {
        switch role.lowercased() {
        case let r where r.contains("video"): "video"
        case let r where r.contains("voice"): "waveform"
        case let r where r.contains("file"): "doc"
        default: "photo"
        }
    }

    var qualityDisplay: String {
        switch current_quality.lowercased() {
        case "thumb", "thumbnail": "缩略图"
        case "cover", "poster", "frame": "封面帧"
        case "mid", "medium", "preview": "中图"
        case "orig", "original", "full": "原件"
        case "missing", "none", "": "待下载"
        default: current_quality
        }
    }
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

    var totalDiskBytes: Int64 {
        outboxBatches.reduce(0) { $0 + $1.bytes } + stagedTotalBytes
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
        case .syncing: "正在同步…"
        case .succeeded: "已同步"
        case .failed: "同步异常"
        }
    }
}

enum SyncTrigger: String, Equatable, Sendable {
    case manual = "手动"
    case scheduled = "定期"
    case startup = "启动"
    case wake = "唤醒"
}

struct SyncHistoryEntry: Identifiable, Equatable, Sendable {
    let id = UUID()
    let timestamp: Date
    let trigger: SyncTrigger
    let durationSeconds: Double
    let recordsExtracted: Int
    let blobsStaged: Int
    let batchesDelivered: Int
    let success: Bool
    let summary: String
    let isNoChange: Bool
}

enum SetupReason: Equatable, Sendable {
    case missingFullDiskAccess
    case missingServer
    case missingWeChatAccount

    var shortDescription: String {
        switch self {
        case .missingFullDiskAccess: "缺少完全磁盘访问权限"
        case .missingServer: "尚未配置归档服务器"
        case .missingWeChatAccount: "未检测到本地微信账号目录"
        }
    }
}

struct SyncProgress: Equatable, Sendable {
    let trigger: SyncTrigger
    let startedAt: Date
    let recordsExtracted: Int
    let pendingBlobs: Int
    let deliveredBatches: Int
}

enum AppHealth: Equatable, Sendable {
    case setupRequired(reason: SetupReason)
    case healthy
    case syncing(progress: SyncProgress)
    case offline(since: Date, reason: String)
    case authError(code: Int, timestamp: Date?, message: String)

    var isAuthError: Bool {
        if case .authError = self { return true }
        return false
    }

    var isSyncing: Bool {
        if case .syncing = self { return true }
        return false
    }

    var isSetupRequired: Bool {
        if case .setupRequired = self { return true }
        return false
    }
}

enum LogLevel: String, Equatable, Sendable {
    case info = "INFO"
    case warn = "WARN"
    case error = "ERROR"
}

struct LogEntry: Identifiable, Equatable, Sendable {
    let id = UUID()
    let timestamp: Date
    let level: LogLevel
    let module: String
    let message: String
}

struct ConnectionTestResult: Equatable, Sendable {
    let succeeded: Bool
    let httpStatus: Int?
    let latencyMs: Int?
    let title: String
    let subtitle: String
    let testedAt: Date
    let remoteStatus: RemoteStatus?
}

enum SidebarSection: String, CaseIterable, Identifiable {
    case overview = "概览"
    case history = "同步记录"
    case queue = "传输队列"
    case diagnostics = "诊断"

    var id: String { rawValue }

    var icon: String {
        switch self {
        case .overview: "square.grid.2x2"
        case .history: "clock"
        case .queue: "tray"
        case .diagnostics: "waveform.path.ecg"
        }
    }
}

enum SettingsTab: String, CaseIterable, Identifiable {
    case server = "服务器"
    case sync = "同步"
    case source = "数据源"

    var id: String { rawValue }

    var icon: String {
        switch self {
        case .server: "server.rack"
        case .sync: "arrow.triangle.2.circlepath"
        case .source: "folder"
        }
    }
}
