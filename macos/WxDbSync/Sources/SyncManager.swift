import AppKit
import Foundation
import Observation

@MainActor
@Observable
final class SyncManager {
    var config: AppConfig
    var apiToken: String
    var hasSavedConfigFile: Bool

    var remoteStatus: RemoteStatus?
    var remoteLatencyMs: Int?
    var remoteError: String?
    var remoteHTTPStatus: Int?
    var lastRemoteRefreshDate: Date?
    var lastRemoteErrorDate: Date?
    var lastSuccessfulPushDate: Date?
    var isTestingAPI: Bool = false

    var queue: SpoolQueueSnapshot = SpoolQueueSnapshot()
    var phase: SyncPhase = .idle
    var isSyncing: Bool = false
    var activeSyncTrigger: SyncTrigger = .manual
    var activeSyncStartedAt: Date?
    var lastSyncDate: Date?
    var nextSyncDate: Date?
    var offlineSince: Date?

    var hasFullDiskAccess: Bool = false
    var lastPermissionCheckDate: Date?
    var loginItemEnabled: Bool = false
    var doctorReport: DoctorReport?
    var doctorError: String?
    var isRunningDoctor: Bool = false
    var lastDoctorDate: Date?
    var lastDoctorDuration: Double?
    var wechatVersion: String?

    var logEntries: [LogEntry] = []
    var history: [SyncHistoryEntry] = []

    // Real-time WAL + memory-first spool watcher state
    var realtimeRunning: Bool = false
    var realtimeStartedAt: Date?
    var realtimeMessageShards: Int = 0
    var realtimeMediaShards: Int = 0
    var realtimePendingMedia: Int = 0
    var realtimePendingVoices: Int = 0
    var realtimeSpool: MemorySpoolStatus?
    var realtimeError: String?
    var realtimeWatchMode: String?
    var realtimeCatchupSyncs: UInt64 = 0
    var realtimeLastCatchupDate: Date?
    var realtimeCatchupError: String?

    // UI navigation coordination across scenes
    var selectedSection: SidebarSection = .overview
    var selectedSettingsTab: SettingsTab = .sync
    var onboardingDismissed: Bool = false

    let backend: any CollectorBackend
    let wechatKeyLoader: @Sendable (String) -> String?
    private let queueReader = QueueStateReader()
    var scheduledSyncTask: Task<Void, Never>?
    var activeWatcher: (any CollectorWatcherHandle)?
    var watchGeneration: UInt64 = 0
    var watchStartTask: Task<Void, Never>?
    var watchRestartTask: Task<Void, Never>?
    var stoppingWatcherTask: Task<Void, Never>?
    var isTerminating: Bool = false
    var lastStatusRefreshDate: Date = .distantPast
    var lastCatchupSyncMs: Int64 = 0
    var pendingManualSyncEchoes: Int = 0
    var manualSyncEchoDeadline: Date = .distantPast

    init(
        skipAutoStart: Bool = false,
        backend: any CollectorBackend = makeDefaultCollectorBackend(),
        wechatKeyLoader: (@Sendable (String) -> String?)? = nil
    ) {
        self.backend = backend
        if let wechatKeyLoader {
            self.wechatKeyLoader = wechatKeyLoader
        } else if skipAutoStart {
            self.wechatKeyLoader = { _ in nil }
        } else {
            self.wechatKeyLoader = { KeychainStore.loadWeChatKey(account: $0) }
        }
        let existed = AppConfig.configFileExists
        let cfg = AppConfig.load()
        self.hasSavedConfigFile = existed
        self.config = cfg
        self.apiToken = skipAutoStart ? "" : KeychainStore.loadToken()
        self.loginItemEnabled = LoginItemService.isInstalled()
        self.wechatVersion = LoginItemService.detectWeChatVersion()

        if skipAutoStart {
            return
        }

        refreshPermissions()
        refreshQueue()

        let versionSuffix = wechatVersion.map { " · 微信 \($0)" } ?? ""
        let wxidSuffix = cfg.wxid.isEmpty ? "" : " · \(cfg.wxid)"
        appendLog("WxDbSync 已启动\(versionSuffix)\(wxidSuffix)", level: .info, module: "app")

        registerLifecycleObservers()

        Task {
            await refreshRemoteStatus()
            if self.config.realtimeEnabled && self.hasFullDiskAccess && !self.needsInitialSetup {
                self.startRealtimeWatcher()
            } else if self.config.autoSyncEnabled && self.hasFullDiskAccess && !self.needsInitialSetup {
                await self.performSync(trigger: .startup)
            } else {
                self.scheduleNextSync()
            }
        }
    }

    func resolveWeChatKeyHex(for account: String) -> String? {
        if let envKey = ProcessInfo.processInfo.environment["WX_DB_WECHAT_KEY"]?
            .trimmingCharacters(in: .whitespacesAndNewlines),
           !envKey.isEmpty
        {
            return envKey
        }
        guard let key = wechatKeyLoader(account)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !key.isEmpty
        else {
            return nil
        }
        return key
    }

    private func registerLifecycleObservers() {
        NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.isTerminating = true
                self?.scheduledSyncTask?.cancel()
                self?.scheduledSyncTask = nil
                self?.stopRealtimeWatcher(waitForExit: true)
            }
        }

        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, !self.isTerminating, self.hasFullDiskAccess else { return }
                self.appendLog("Mac 已唤醒，5 秒后检查同步状态", level: .info, module: "power")
                Task { [weak self] in
                    try? await Task.sleep(for: .seconds(5))
                    guard let self, !self.isTerminating else { return }
                    if self.config.realtimeEnabled && !self.realtimeRunning {
                        self.startRealtimeWatcher()
                    } else if !self.realtimeRunning && self.config.autoSyncEnabled && !self.isSyncing {
                        await self.performSync(trigger: .wake)
                    } else {
                        self.scheduleNextSync()
                    }
                }
            }
        }
    }

    // MARK: - Derived Global State

    var needsInitialSetup: Bool {
        if !hasFullDiskAccess { return true }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        if serverURL.isEmpty || wechatDir.isEmpty || wxid.isEmpty {
            return true
        }
        if !hasSavedConfigFile && apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && remoteStatus == nil {
            return true
        }
        return false
    }

    var shouldPresentOnboardingOnLaunch: Bool {
        needsInitialSetup && !onboardingDismissed
    }

    var appHealth: AppHealth {
        if isSyncing {
            let progress = SyncProgress(
                trigger: activeSyncTrigger,
                startedAt: activeSyncStartedAt ?? Date(),
                recordsExtracted: realtimeSpool?.pending_records ?? 0,
                pendingBlobs: realtimeSpool?.pending_blobs ?? queue.stagedFileCount,
                deliveredBatches: 0
            )
            return .syncing(progress: progress)
        }
        if !hasFullDiskAccess {
            return .setupRequired(reason: .missingFullDiskAccess)
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        if serverURL.isEmpty || (!hasSavedConfigFile && apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && remoteStatus == nil) {
            return .setupRequired(reason: .missingServer)
        }
        if config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || config.wxid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return .setupRequired(reason: .missingWeChatAccount)
        }
        if let code = detectedAuthErrorCode {
            let msg = remoteError ?? realtimeError ?? phaseErrorText ?? "HTTP \(code)"
            return .authError(code: code, timestamp: lastRemoteErrorDate, message: msg)
        }
        if let offlineReason = detectedOfflineReason {
            return .offline(since: offlineSince ?? lastRemoteErrorDate ?? Date(), reason: offlineReason)
        }
        return .healthy
    }

    var phaseErrorText: String? {
        if case .failed(let msg) = phase { return msg }
        return nil
    }

    static func detectAuthErrorCode(in text: String) -> Int? {
        let lower = text.lowercased()
        if lower.range(of: #"\b(?:http|status)\s*[:=]?\s*401\b"#, options: .regularExpression) != nil
            || lower.range(of: #"\b401\s+(?:unauthorized|·)"#, options: .regularExpression) != nil
            || lower.contains("unauthorized")
        {
            return 401
        }
        if lower.range(of: #"\b(?:http|status)\s*[:=]?\s*503\b"#, options: .regularExpression) != nil
            || lower.range(of: #"\b503\s+(?:service unavailable|·)"#, options: .regularExpression) != nil
            || lower.contains("service unavailable")
        {
            return 503
        }
        return nil
    }

    static func isRemoteConnectivityOrAuthError(_ text: String) -> Bool {
        if detectAuthErrorCode(in: text) != nil {
            return true
        }
        let lower = text.lowercased()
        return lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("cannot connect")
            || lower.contains("connection refused")
            || lower.contains("connection reset")
            || lower.contains("offline")
            || lower.contains("not connected")
            || lower.contains("dns")
            || lower.contains("network")
            || lower.contains("error sending request")
            || text.contains("超时")
            || text.contains("无法连接")
            || text.contains("网络")
    }

    private var detectedAuthErrorCode: Int? {
        if let code = remoteHTTPStatus, code == 401 || code == 503 {
            return code
        }
        let candidates = [remoteError, realtimeError, realtimeSpool?.last_error, phaseErrorText].compactMap { $0 }
        for text in candidates {
            if let code = Self.detectAuthErrorCode(in: text) {
                return code
            }
        }
        return nil
    }

    private var detectedOfflineReason: String? {
        for raw in [remoteError, realtimeError, realtimeSpool?.last_error, phaseErrorText] {
            if let err = raw, !err.isEmpty {
                return summarizeOfflineReason(err)
            }
        }
        return nil
    }

    private func summarizeOfflineReason(_ raw: String) -> String {
        let lower = raw.lowercased()
        if lower.contains("timed out") || lower.contains("timeout") || raw.contains("超时") {
            return "连接超时"
        }
        if lower.contains("cannot connect") || lower.contains("connection refused") || raw.contains("无法连接") {
            return "无法连接服务器"
        }
        if lower.contains("offline") || lower.contains("not connected") || lower.contains("dns") || lower.contains("host") {
            return "网络不可达"
        }
        return String(raw.prefix(48))
    }

    var doctorFailureCount: Int {
        if doctorError != nil { return 1 }
        guard let doc = doctorReport else { return 0 }
        var count = 0
        if doc.shards_decrypted < doc.shards_found || !doc.errors.isEmpty {
            count += max(1, doc.errors.count)
        }
        if !doc.v2_key_detected {
            count += 1
        }
        return count
    }

    var diagnosticsBadgeCount: Int {
        doctorFailureCount + (appHealth.isAuthError ? 1 : 0)
    }

    var queueBadgeCount: Int {
        queue.outboxBatches.count
    }

    var nextCatchupDate: Date? {
        guard config.autoSyncEnabled else { return nil }
        if let explicit = nextSyncDate { return explicit }
        if realtimeRunning {
            let base = realtimeLastCatchupDate ?? lastSyncDate ?? realtimeStartedAt ?? Date()
            return base.addingTimeInterval(TimeInterval(max(30, config.syncIntervalSeconds)))
        }
        return nil
    }

    var maskedTokenDisplay: String {
        let tok = apiToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !tok.isEmpty else { return "未设置" }
        if tok.count <= 8 {
            return String(repeating: "•", count: tok.count)
        }
        return "\(tok.prefix(4))••••••••\(tok.suffix(4))"
    }

    var memoryUsedBytes: Int64 {
        realtimeSpool?.mem_bytes ?? 0
    }

    var memoryMaxBytes: Int64 {
        if let sp = realtimeSpool, sp.max_mem_bytes > 0 {
            return sp.max_mem_bytes
        }
        return Int64(max(4, config.maxMemorySpoolMiB)) * 1024 * 1024
    }

    var memoryUsageFraction: Double {
        let maxB = Double(max(1, memoryMaxBytes))
        return min(1.0, max(0.0, Double(memoryUsedBytes) / maxB))
    }

    var hasBacklog: Bool {
        queue.outboxBatches.count > 0
            || (realtimeSpool?.has_disk_spillover ?? false)
            || (realtimeSpool?.pending_records ?? 0) > 0
            || (realtimeSpool?.pending_blobs ?? 0) > 0
    }

    // MARK: - Configuration & Controls

    func saveConfiguration() {
        config.save()
        hasSavedConfigFile = true
        let keychainStatus = KeychainStore.saveToken(apiToken)
        refreshPermissions()
        refreshQueue()
        if keychainStatus == errSecSuccess {
            appendLog("已保存配置并更新钥匙串 Token", level: .info, module: "app")
        } else {
            appendLog("已保存配置，但更新钥匙串 Token 失败（OSStatus \(keychainStatus)）", level: .error, module: "app")
        }
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
        scheduleNextSync()
    }

    func applyConfiguration(newConfig: AppConfig, newToken: String, loginItem: Bool? = nil) async {
        config = newConfig
        apiToken = newToken
        if let loginItem, loginItem != loginItemEnabled {
            toggleLoginItem(loginItem)
        }
        saveConfiguration()
        await refreshRemoteStatus()
    }

    func completeOnboarding(
        serverURL: String,
        token: String,
        enableRealtime: Bool,
        enableLoginItem: Bool
    ) async {
        config.apiBaseURL = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        config.realtimeEnabled = enableRealtime
        apiToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        onboardingDismissed = true
        if enableLoginItem != loginItemEnabled {
            toggleLoginItem(enableLoginItem)
        }
        saveConfiguration()
        await refreshRemoteStatus()
        if !config.realtimeEnabled && hasFullDiskAccess {
            await performSync(trigger: .startup)
        }
    }

    func toggleAutoSync(_ enabled: Bool) {
        guard config.autoSyncEnabled != enabled else { return }
        config.autoSyncEnabled = enabled
        config.save()
        hasSavedConfigFile = true
        appendLog(enabled ? "已开启定期兜底同步" : "已暂停定期兜底同步", level: .info, module: "sync")
        if config.realtimeEnabled && (activeWatcher != nil || watchStartTask != nil || watchRestartTask != nil) {
            restartRealtimeWatcher()
        } else {
            scheduleNextSync()
        }
    }

    func toggleRealtime(_ enabled: Bool) {
        guard config.realtimeEnabled != enabled else { return }
        config.realtimeEnabled = enabled
        config.save()
        hasSavedConfigFile = true
        if enabled {
            startRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
        scheduleNextSync()
    }

    // MARK: - Permissions, Finder, Login Item & Remote Status

    func refreshPermissions() {
        lastPermissionCheckDate = Date()
        if config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let home = FileManager.default.homeDirectoryForCurrentUser.path
            let detected = AppConfig.discoverWeChatAccount(home: home)
            if !detected.dir.isEmpty {
                config.wechatDir = detected.dir
                if config.wxid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    config.wxid = detected.wxid
                }
            }
        }
        let dir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !dir.isEmpty else {
            hasFullDiskAccess = false
            return
        }
        let probe = "\(dir)/db_storage"
        if let entries = try? FileManager.default.contentsOfDirectory(atPath: probe) {
            hasFullDiskAccess = !entries.isEmpty
        } else {
            hasFullDiskAccess = false
        }
    }

    func openFullDiskAccessSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles") {
            NSWorkspace.shared.open(url)
        }
    }

    func revealSpoolInFinder() {
        let spoolURL = URL(fileURLWithPath: config.spoolDir, isDirectory: true)
        try? FileManager.default.createDirectory(at: spoolURL, withIntermediateDirectories: true)
        NSWorkspace.shared.activateFileViewerSelecting([spoolURL])
    }

    func revealOutboxInFinder() {
        let outboxURL = URL(fileURLWithPath: config.spoolDir, isDirectory: true)
            .appendingPathComponent("outbox", isDirectory: true)
        if FileManager.default.fileExists(atPath: outboxURL.path) {
            NSWorkspace.shared.activateFileViewerSelecting([outboxURL])
        } else {
            revealSpoolInFinder()
        }
    }

    func toggleLoginItem(_ enabled: Bool) {
        let outcome = LoginItemService.setEnabled(enabled)
        loginItemEnabled = outcome.enabled
        appendLog(outcome.logMessage, level: outcome.logLevel, module: "app")
    }

    func testConnection(baseURL: String, token: String) async -> ConnectionTestResult {
        isTestingAPI = true
        defer { isTestingAPI = false }
        return await RemoteStatusClient.testConnection(baseURL: baseURL, token: token)
    }

    func refreshRemoteStatus() async {
        lastStatusRefreshDate = Date()
        let result = await testConnection(baseURL: config.apiBaseURL, token: apiToken)
        applyRemoteStatusResult(result)
    }

    func applyRemoteStatusResult(_ result: ConnectionTestResult) {
        remoteHTTPStatus = result.httpStatus
        remoteLatencyMs = result.latencyMs
        if result.succeeded, let status = result.remoteStatus {
            remoteStatus = status
            remoteError = nil
            lastRemoteRefreshDate = result.testedAt
            if case .failed(let msg) = phase, Self.isRemoteConnectivityOrAuthError(msg) {
                phase = .succeeded
            }
            if realtimeError == nil && phaseErrorText == nil {
                offlineSince = nil
            }
        } else {
            remoteError = result.title
            lastRemoteErrorDate = result.testedAt
            if result.httpStatus != 401 && result.httpStatus != 503 && offlineSince == nil {
                offlineSince = result.testedAt
            }
        }
    }

    func refreshQueue() {
        let spoolPath = config.spoolDir
        let reader = queueReader
        Task { [weak self] in
            let snap = await reader.readSnapshot(spoolPath: spoolPath)
            self?.queue = snap
        }
    }

    /// Schedules a single sleep directly to `nextSyncDate` so macOS App Nap can engage cleanly.
    func scheduleNextSync() {
        scheduledSyncTask?.cancel()
        scheduledSyncTask = nil
        guard !isTerminating, config.autoSyncEnabled, !realtimeRunning, !isSyncing else {
            if nextSyncDate != nil { nextSyncDate = nil }
            return
        }
        let interval = max(30, config.syncIntervalSeconds)
        let target = Date().addingTimeInterval(TimeInterval(interval))
        nextSyncDate = target
        scheduledSyncTask = Task { [weak self] in
            let delay = max(0, target.timeIntervalSinceNow)
            if delay > 0 { try? await Task.sleep(for: .seconds(delay)) }
            guard let self, !Task.isCancelled, !self.isTerminating else { return }
            self.scheduledSyncTask = nil
            if self.nextSyncDate != nil { self.nextSyncDate = nil }
            guard self.config.autoSyncEnabled, !self.realtimeRunning else { return }
            if !self.isSyncing {
                await self.performSync(trigger: .scheduled)
            } else {
                self.scheduleNextSync()
            }
        }
    }

    func appendLog(_ message: String, level: LogLevel = .info, module: String = "app") {
        let now = Date()
        logEntries.insert(
            LogEntry(timestamp: now, level: level, module: module, message: message),
            at: 0
        )
        if logEntries.count > 500 {
            logEntries.removeLast(logEntries.count - 500)
        }
    }
}
