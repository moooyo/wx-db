import Foundation
import OSLog
import Security

/// Discovered local WeChat account directory inside `xwechat_files`.
struct DiscoveredWeChatAccount: Identifiable, Equatable, Sendable {
    let dir: String
    let wxid: String
    var id: String { dir }
}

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
    var pureMemoryMode: Bool
    var maxMemorySpoolMiB: Int
    var spillAfterSeconds: Int
    var flushIntervalSeconds: Int

    enum CodingKeys: String, CodingKey {
        case apiBaseURL, wechatDir, wxid, account, spoolDir
        case syncIntervalSeconds, autoSyncEnabled
        case realtimeEnabled, pureMemoryMode, maxMemorySpoolMiB, spillAfterSeconds, flushIntervalSeconds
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
        pureMemoryMode: Bool = true,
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
        self.pureMemoryMode = pureMemoryMode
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
        pureMemoryMode = try c.decodeIfPresent(Bool.self, forKey: .pureMemoryMode) ?? true
        maxMemorySpoolMiB = try c.decodeIfPresent(Int.self, forKey: .maxMemorySpoolMiB) ?? 64
        spillAfterSeconds = try c.decodeIfPresent(Int.self, forKey: .spillAfterSeconds) ?? 60
        flushIntervalSeconds = try c.decodeIfPresent(Int.self, forKey: .flushIntervalSeconds) ?? 5
    }

    static var defaultSpoolDirPath: String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return "\(home)/Library/Application Support/WxDbSync/spool"
    }

    static var documentsSpoolDirPath: String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return "\(home)/Documents/WxDbSync"
    }

    static func defaultConfig() -> AppConfig {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let env = ProcessInfo.processInfo.environment
        let detected = discoverWeChatAccount(home: home)
        return AppConfig(
            apiBaseURL: env["WX_DB_SERVER_URL"] ?? "",
            wechatDir: env["WX_DB_WECHAT_DIR"] ?? detected.dir,
            wxid: env["WX_DB_WXID"] ?? detected.wxid,
            account: env["WX_DB_ACCOUNT"] ?? "personal",
            spoolDir: env["WX_DB_SPOOL_DIR"] ?? defaultSpoolDirPath,
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: true,
            pureMemoryMode: true,
            maxMemorySpoolMiB: 64,
            spillAfterSeconds: 60,
            flushIntervalSeconds: 5
        )
    }

    static func discoverWeChatAccounts(home: String) -> [DiscoveredWeChatAccount] {
        let base = "\(home)/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files"
        guard let items = try? FileManager.default.contentsOfDirectory(atPath: base) else {
            return []
        }
        return items.sorted()
            .filter { $0.hasPrefix("wxid_") }
            .map { name in
                let full = "\(base)/\(name)"
                let parts = name.split(separator: "_")
                let wxid = parts.count >= 2 ? "\(parts[0])_\(parts[1])" : name
                return DiscoveredWeChatAccount(dir: full, wxid: wxid)
            }
    }

    static func discoverWeChatAccount(home: String) -> (dir: String, wxid: String) {
        if let first = discoverWeChatAccounts(home: home).first {
            return (first.dir, first.wxid)
        }
        return ("", "")
    }

    static func inferWxid(from directoryPath: String) -> String? {
        let name = URL(fileURLWithPath: directoryPath).lastPathComponent
        guard name.hasPrefix("wxid_") else { return nil }
        let parts = name.split(separator: "_")
        return parts.count >= 2 ? "\(parts[0])_\(parts[1])" : name
    }

    static func isValidServerURL(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              !trimmed.contains(where: \.isWhitespace),
              let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              let host = components.host,
              !host.isEmpty
        else {
            return false
        }
        if scheme == "https" {
            return host.contains(".") || host == "localhost"
        }
        if scheme == "http" {
            return host == "127.0.0.1" || host == "localhost" || host == "::1"
        }
        return false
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
        Self.hostDisplay(for: apiBaseURL)
    }

    static func hostDisplay(for rawURL: String) -> String {
        let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "未配置服务器" }
        if let url = URL(string: trimmed), let host = url.host, !host.isEmpty {
            if let port = url.port {
                return "\(host):\(port)"
            }
            return host
        }
        return trimmed
    }

    var spoolDisplayName: String {
        let normalized = URL(fileURLWithPath: spoolDir).standardizedFileURL.path
        let defaultNorm = URL(fileURLWithPath: Self.defaultSpoolDirPath).standardizedFileURL.path
        let docsNorm = URL(fileURLWithPath: Self.documentsSpoolDirPath).standardizedFileURL.path
        if normalized == defaultNorm {
            return "默认位置"
        }
        if normalized == docsNorm {
            return "文稿 / WxDbSync"
        }
        let last = URL(fileURLWithPath: normalized).lastPathComponent
        return last.isEmpty ? normalized : last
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
    let backfill_records_delivered: Int
    let backfill_blobs_uploaded: Int

    init(
        collected: CollectReport,
        batches_delivered: Int,
        backfill_records_delivered: Int = 0,
        backfill_blobs_uploaded: Int = 0
    ) {
        self.collected = collected
        self.batches_delivered = batches_delivered
        self.backfill_records_delivered = backfill_records_delivered
        self.backfill_blobs_uploaded = backfill_blobs_uploaded
    }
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

    var isImage: Bool {
        role.lowercased().contains("image")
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
}

enum SyncKind: String, Equatable, Sendable {
    case manual = "手动"
    case scheduled = "定期"
    case startup = "启动"
    case wake = "唤醒"
    case backfill = "补传"
    case initial = "首次"
    case recovery = "恢复"

    var liveTitle: String {
        switch self {
        case .backfill: "补传积压数据"
        default: "\(rawValue)同步"
        }
    }
}

typealias SyncTrigger = SyncKind

enum SyncStepStage: Equatable, Hashable, Sendable {
    case cursor
    case extract
    case media
    case batches
    case ack

    static func orderedSteps(isBackfill: Bool) -> [SyncStepStage] {
        isBackfill
            ? [.cursor, .media, .batches, .ack]
            : [.cursor, .extract, .media, .ack]
    }

    func title(isBackfill: Bool) -> String {
        switch self {
        case .cursor: isBackfill ? "连接服务器" : "读取游标"
        case .extract: "提取变更"
        case .media: "上传媒体"
        case .batches: "补传批次"
        case .ack: "送达确认"
        }
    }

    func stepIndex(isBackfill: Bool) -> Int {
        Self.orderedSteps(isBackfill: isBackfill).firstIndex(of: self) ?? 0
    }
}

/// Strongly-typed progress snapshot bridged from the embedded Rust `wx-collector` engine.
struct CollectorProgressUpdate: Equatable, Sendable {
    let isBackfill: Bool
    let stage: SyncStepStage
    let fraction: Double
    let trackedTables: Int
    let completedShards: Int
    let totalShards: Int
    let extractedRecords: Int
    let completedMedia: Int
    let totalMedia: Int
    let uploadedMediaBytes: Int64
    let totalMediaBytes: Int64
    let completedBatches: Int
    let totalBatches: Int
}

struct SyncProgress: Equatable, Sendable {
    let kind: SyncKind
    let startedAt: Date
    let isBackfillMode: Bool
    let step: SyncStepStage?
    let fraction: Double?
    let trackedTables: Int
    let completedShards: Int
    let totalShards: Int
    let completedRecords: Int
    let totalRecords: Int
    let completedMedia: Int
    let totalMedia: Int
    let uploadedMediaBytes: Int64
    let totalMediaBytes: Int64
    let completedBatches: Int
    let totalBatches: Int

    init(
        kind: SyncKind,
        startedAt: Date,
        isBackfillMode: Bool? = nil,
        step: SyncStepStage? = nil,
        fraction: Double? = nil,
        trackedTables: Int = 0,
        completedShards: Int = 0,
        totalShards: Int = 0,
        completedRecords: Int = 0,
        totalRecords: Int = 0,
        completedMedia: Int = 0,
        totalMedia: Int = 0,
        uploadedMediaBytes: Int64 = 0,
        totalMediaBytes: Int64 = 0,
        completedBatches: Int = 0,
        totalBatches: Int = 0
    ) {
        self.kind = kind
        self.startedAt = startedAt
        self.isBackfillMode = isBackfillMode ?? (kind == .backfill)
        self.step = step
        self.fraction = fraction
        self.trackedTables = trackedTables
        self.completedShards = completedShards
        self.totalShards = totalShards
        self.completedRecords = completedRecords
        self.totalRecords = totalRecords
        self.completedMedia = completedMedia
        self.totalMedia = totalMedia
        self.uploadedMediaBytes = uploadedMediaBytes
        self.totalMediaBytes = totalMediaBytes
        self.completedBatches = completedBatches
        self.totalBatches = totalBatches
    }

    var isBackfill: Bool { isBackfillMode }
    var isInitial: Bool { kind == .initial }

    var liveTitle: String {
        isBackfillMode ? "补传积压数据" : kind.liveTitle
    }

    var percent: Int? {
        guard let fraction else { return nil }
        return min(99, max(0, Int((fraction * 100).rounded())))
    }

    func applying(_ update: CollectorProgressUpdate) -> SyncProgress {
        SyncProgress(
            kind: kind,
            startedAt: startedAt,
            isBackfillMode: update.isBackfill,
            step: update.stage,
            fraction: update.fraction,
            trackedTables: update.trackedTables,
            completedShards: update.completedShards,
            totalShards: update.totalShards,
            completedRecords: update.extractedRecords,
            totalRecords: 0,
            completedMedia: update.completedMedia,
            totalMedia: update.totalMedia,
            uploadedMediaBytes: update.uploadedMediaBytes,
            totalMediaBytes: update.totalMediaBytes,
            completedBatches: update.completedBatches,
            totalBatches: update.totalBatches
        )
    }

    func stepNote(for stage: SyncStepStage, trackedTables fallbackTables: Int) -> String {
        let currentIndex = step?.stepIndex(isBackfill: isBackfill) ?? -1
        let stageIndex = stage.stepIndex(isBackfill: isBackfill)
        switch stage {
        case .cursor:
            if isBackfill {
                return totalBatches > 0 ? "\(totalBatches) 批待传" : "已连接"
            }
            let tables = trackedTables > 0 ? trackedTables : fallbackTables
            return tables > 0 ? "\(Format.int(tables)) 张表" : "检查分片"

        case .extract:
            if totalRecords > 0 {
                return "\(Format.int(completedRecords)) / \(Format.int(totalRecords)) 条"
            }
            if totalShards > 0 {
                if stageIndex < currentIndex {
                    return "\(Format.int(completedRecords)) 条"
                }
                if stageIndex == currentIndex {
                    if completedRecords > 0 {
                        return "\(Format.int(completedRecords)) 条 · \(completedShards)/\(totalShards) 分片"
                    }
                    return "\(completedShards) / \(totalShards) 分片"
                }
                return "\(totalShards) 个分片"
            }
            return completedRecords > 0 ? "\(Format.int(completedRecords)) 条" : ""

        case .media:
            if stageIndex > currentIndex {
                return totalMedia > 0 ? "\(Format.int(totalMedia)) 个" : ""
            }
            if stageIndex == currentIndex {
                if totalMedia == 0 {
                    return "检查去重"
                }
                if totalMedia == 1 && totalMediaBytes >= 16 * 1024 * 1024 {
                    return "\(Format.mbDecimal(uploadedMediaBytes)) / \(Format.mbDecimal(totalMediaBytes)) MB"
                }
                return "\(Format.int(completedMedia)) / \(Format.int(totalMedia)) 个"
            }
            return totalMedia > 0
                ? "\(Format.int(completedMedia)) / \(Format.int(totalMedia)) 个"
                : "无需上传"

        case .batches:
            return "\(completedBatches) / \(totalBatches) 批"

        case .ack:
            return stageIndex == currentIndex ? "等待回执" : ""
        }
    }

    func activeSubtitle(trackedTables: Int) -> String {
        if let step {
            let name = step.title(isBackfill: isBackfill)
            let note = stepNote(for: step, trackedTables: trackedTables)
            return note.isEmpty ? name : "\(name)，\(note)"
        }
        return "\(kind.rawValue)触发，\(Format.hms(startedAt)) 开始"
    }
}

struct SyncHistoryEntry: Identifiable, Equatable, Sendable {
    let id = UUID()
    let timestamp: Date
    let trigger: SyncKind
    let durationSeconds: Double
    let recordsExtracted: Int
    let blobsStaged: Int
    let batchesDelivered: Int
    let success: Bool
    let summary: String
    let isNoChange: Bool
    let failureDetail: String?

    init(
        timestamp: Date,
        trigger: SyncKind,
        durationSeconds: Double,
        recordsExtracted: Int,
        blobsStaged: Int,
        batchesDelivered: Int,
        success: Bool,
        summary: String,
        isNoChange: Bool,
        failureDetail: String? = nil
    ) {
        self.timestamp = timestamp
        self.trigger = trigger
        self.durationSeconds = durationSeconds
        self.recordsExtracted = recordsExtracted
        self.blobsStaged = blobsStaged
        self.batchesDelivered = batchesDelivered
        self.success = success
        self.summary = summary
        self.isNoChange = isNoChange
        self.failureDetail = failureDetail
    }
}

enum SetupNeed: Equatable, Sendable {
    case diskAccess
    case server
    case wechatAccount

    var subtitle: String {
        switch self {
        case .diskAccess: "还没有完全磁盘访问权限"
        case .server: "还没有连接归档服务器"
        case .wechatAccount: "没有找到本机微信账号"
        }
    }
}

/// Unified global state model driving the menu bar icon, panel, status header, flow band, and badges.
/// Priority order (top to bottom): setup > syncing > offline > authError / serviceUnavailable > paused > healthy.
enum AppStatus: Equatable, Sendable {
    case setup(SetupNeed)
    case syncing(SyncProgress)
    case offline(since: Date, batches: Int)
    case authError
    case serviceUnavailable
    case paused
    case healthy

    var isSetup: Bool {
        if case .setup = self { return true }
        return false
    }

    var isSyncing: Bool {
        if case .syncing = self { return true }
        return false
    }

    var isOffline: Bool {
        if case .offline = self { return true }
        return false
    }

    var isAuthError: Bool {
        if case .authError = self { return true }
        return false
    }

    var isServiceUnavailable: Bool {
        if case .serviceUnavailable = self { return true }
        return false
    }

    var isServerRejected: Bool {
        isAuthError || isServiceUnavailable
    }

    var isPaused: Bool {
        if case .paused = self { return true }
        return false
    }

    var title: String {
        switch self {
        case .setup:
            "需要完成设置"
        case .syncing(let progress):
            if progress.isInitial {
                "正在首次同步"
            } else if progress.isBackfill {
                "正在补传"
            } else {
                "正在同步"
            }
        case .offline:
            "服务器不可达"
        case .authError:
            "Sync Token 无效"
        case .serviceUnavailable:
            "同步接口未开启"
        case .paused:
            "实时监听已关闭"
        case .healthy:
            "同步运行正常"
        }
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

enum DiagnosticsLogFilter: Hashable, Sendable {
    case all
    case errorsOnly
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

enum ServerVerificationOutcome: Equatable, Sendable {
    case verifying(host: String)
    case testOK(latencyMs: Int)
    case saved
    case unauthorized401
    case unavailable503
    case timeout
    case badURL

    var isRunning: Bool {
        if case .verifying = self { return true }
        return false
    }

    var isSuccess: Bool {
        switch self {
        case .testOK, .saved: true
        default: false
        }
    }

    var isFailure: Bool {
        switch self {
        case .unauthorized401, .unavailable503, .timeout, .badURL: true
        default: false
        }
    }

    var canForceSave: Bool {
        switch self {
        case .unauthorized401, .unavailable503, .timeout: true
        default: false
        }
    }

    var highlightsURL: Bool {
        switch self {
        case .timeout, .badURL: true
        default: false
        }
    }

    var highlightsToken: Bool {
        switch self {
        case .unauthorized401, .unavailable503: true
        default: false
        }
    }

    var title: String {
        switch self {
        case .verifying: "正在验证"
        case .testOK(let ms): "连接成功，\(ms) ms"
        case .saved: "已保存并生效"
        case .unauthorized401: "401，Token 无效"
        case .unavailable503: "503，同步接口未开启"
        case .timeout: "连接超时"
        case .badURL: "地址格式不对"
        }
    }

    var subtitle: String {
        switch self {
        case .verifying(let host): host
        case .testOK: "同步接口已开启"
        case .saved: "连接与监听已刷新"
        case .unauthorized401: "在服务器重新生成，再粘贴到这里"
        case .unavailable503: "在服务器配置 WX_DB_SYNC_TOKEN 后重试"
        case .timeout: "检查网络，或确认地址是否正确"
        case .badURL: "需要以 https:// 开头"
        }
    }

    var onboardingErrorNote: String? {
        switch self {
        case .unauthorized401: "Token 无效。请在服务器重新生成，再粘贴到这里。"
        case .unavailable503: "服务器未开启同步接口（503）。请先在服务器开启后再试。"
        case .timeout: "连接超时。检查网络，或确认地址是否正确。"
        case .badURL: "地址需要以 https:// 开头。"
        case .verifying, .testOK, .saved: nil
        }
    }

    static func from(connectionResult: ConnectionTestResult) -> ServerVerificationOutcome {
        if connectionResult.succeeded {
            return .testOK(latencyMs: connectionResult.latencyMs ?? 0)
        }
        if connectionResult.httpStatus == 401 {
            return .unauthorized401
        }
        if connectionResult.httpStatus == 503 {
            return .unavailable503
        }
        return .timeout
    }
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
