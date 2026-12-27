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
    var lastConnectionCheckDate: Date?
    var isTestingAPI: Bool = false
    var isCheckingConnection: Bool = false
    var connectionRunningStep: Int?

    var queue: SpoolQueueSnapshot = SpoolQueueSnapshot()
    var phase: SyncPhase = .idle
    var isSyncing: Bool = false
    var activeSyncTrigger: SyncKind = .manual
    var activeSyncStartedAt: Date?
    var activeSyncProgress: SyncProgress?
    var watcherBackfillProgress: SyncProgress?
    var lastSyncDate: Date?
    var lastSyncRecordCount: Int?
    var nextSyncDate: Date?
    var offlineSince: Date?
    var lastSpillDate: Date?
    var syncDoneFlash: Bool = false
    var isRetryingSync: Bool = false
    var retryFailedBanner: Bool = false

    static let pendingFDARelaunchKey = "WxDbSync.pendingFDARelaunchOnboarding"

    var hasFullDiskAccess: Bool = false
    var loginItemEnabled: Bool = false
    var doctorReport: DoctorReport?
    var doctorError: String?
    var isRunningDoctor: Bool = false
    var doctorRunningStep: Int?
    var lastDoctorDate: Date?
    var wechatVersion: String?
    var discoveredAccounts: [DiscoveredWeChatAccount] = []

    var logEntries: [LogEntry] = []
    var history: [SyncHistoryEntry] = []

    // Real-time WAL + memory-first spool watcher state
    var realtimeRunning: Bool = false
    var realtimeStartedAt: Date?
    var realtimeMessageShards: Int = 0
    var realtimeMediaShards: Int = 0
    var realtimeSpool: MemorySpoolStatus?
    var realtimeError: String?
    var realtimeWatchMode: String?
    var realtimeCatchupSyncs: UInt64 = 0
    var realtimeLastCatchupDate: Date?
    var realtimeCatchupError: String?
    var directPushPulseActive: Bool = false

    // UI navigation coordination across scenes
    var selectedSection: SidebarSection = .overview
    var selectedSettingsTab: SettingsTab = .sync
    var diagnosticsLogFilter: DiagnosticsLogFilter = .all
    var onboardingDismissed: Bool = false

    let backend: any CollectorBackend
    let wechatKeyLoader: @Sendable (String) -> String?
    let permissionProbe: (@Sendable (String) -> Bool)?
    let connectionTester: (@Sendable (String, String) async -> ConnectionTestResult)?
    private let queueReader = QueueStateReader()
    var scheduledSyncTask: Task<Void, Never>?
    var syncDoneFlashTask: Task<Void, Never>?
    var retryBannerTask: Task<Void, Never>?
    var directPulseTask: Task<Void, Never>?
    var activeWatcher: (any CollectorWatcherHandle)?
    var watchGeneration: UInt64 = 0
    var watchStartTask: Task<Void, Never>?
    var watchRestartTask: Task<Void, Never>?
    var stoppingWatcherTask: Task<Void, Never>?
    var consecutiveWatcherExits: Int = 0
    var isTerminating: Bool = false
    var lastStatusRefreshDate: Date = .distantPast
    var lastCatchupSyncMs: Int64 = 0
    var pendingManualSyncEchoes: Int = 0
    var manualSyncEchoDeadline: Date = .distantPast

    init(
        skipAutoStart: Bool = false,
        backend: any CollectorBackend = makeDefaultCollectorBackend(),
        wechatKeyLoader: (@Sendable (String) -> String?)? = nil,
        permissionProbe: (@Sendable (String) -> Bool)? = nil,
        connectionTester: (@Sendable (String, String) async -> ConnectionTestResult)? = nil
    ) {
        self.backend = backend
        self.permissionProbe = permissionProbe
        self.connectionTester = connectionTester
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

        let versionSuffix = wechatVersion.map { "，微信 \($0)" } ?? ""
        appendLog("WxDbSync 已启动\(versionSuffix)", level: .info, module: "app")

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

    func makeCollectorRunConfig(catchupIntervalSeconds: Int = 0) -> CollectorRunConfig {
        CollectorRunConfig(
            from: config,
            syncToken: apiToken,
            catchupIntervalSeconds: catchupIntervalSeconds,
            pureMemoryMode: config.pureMemoryMode,
            keyHex: resolveWeChatKeyHex(for: config.account)
        )
    }

    var hasPendingFDARelaunchOnboarding: Bool {
        UserDefaults.standard.bool(forKey: Self.pendingFDARelaunchKey)
    }

    func markPendingFDARelaunchOnboarding() {
        UserDefaults.standard.set(true, forKey: Self.pendingFDARelaunchKey)
    }

    func consumePendingFDARelaunchOnboarding() {
        UserDefaults.standard.removeObject(forKey: Self.pendingFDARelaunchKey)
    }

    func clearStaleRealtimeErrors() {
        if realtimeError != nil { realtimeError = nil }
        if realtimeCatchupError != nil { realtimeCatchupError = nil }
        if realtimeSpool?.last_error != nil {
            realtimeSpool?.last_error = nil
        }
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

    // MARK: - Unified Global State (HANDOFF §3 & §9)

    var setupNeed: SetupNeed? {
        if !hasFullDiskAccess {
            return .diskAccess
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        if serverURL.isEmpty
            || (!hasSavedConfigFile && apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && remoteStatus == nil)
        {
            return .server
        }
        if config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || config.wxid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        {
            return .wechatAccount
        }
        return nil
    }

    var needsInitialSetup: Bool {
        setupNeed != nil
    }

    var shouldPresentOnboardingOnLaunch: Bool {
        needsInitialSetup && !onboardingDismissed
    }

    var appStatus: AppStatus {
        if let need = setupNeed {
            return .setup(need)
        }
        if isSyncing {
            let progress = activeSyncProgress ?? SyncProgress(
                kind: activeSyncTrigger,
                startedAt: activeSyncStartedAt ?? Date()
            )
            return .syncing(progress)
        }
        if let backfill = watcherBackfillProgress {
            return .syncing(backfill)
        }
        if detectedOfflineReason != nil {
            return .offline(
                since: offlineSince ?? lastRemoteErrorDate ?? Date(),
                batches: remainingBatchCount
            )
        }
        if let code = detectedAuthErrorCode {
            return code == 503 ? .serviceUnavailable : .authError
        }
        if !config.realtimeEnabled {
            return .paused
        }
        return .healthy
    }

    var phaseErrorText: String? {
        if case .failed(let msg) = phase { return msg }
        return nil
    }

    static func detectAuthErrorCode(in text: String) -> Int? {
        let lower = text.lowercased()
        let hasStandalone401 = lower.range(of: #"\b401\b"#, options: .regularExpression) != nil
        if lower.range(of: #"\b(?:http|status)\s*[:=]?\s*401\b"#, options: .regularExpression) != nil
            || lower.range(of: #"\b401\s+(?:unauthorized|·|，)"#, options: .regularExpression) != nil
            || lower.contains("unauthorized")
            || (hasStandalone401 && (
                lower.contains("token")
                    || lower.contains("auth")
                    || text.contains("鉴权")
                    || text.contains("无效")
                    || text.contains("拒绝")
            ))
        {
            return 401
        }
        let hasStandalone503 = lower.range(of: #"\b503\b"#, options: .regularExpression) != nil
        if lower.range(of: #"\b(?:http|status)\s*[:=]?\s*503\b"#, options: .regularExpression) != nil
            || lower.range(of: #"\b503\s+(?:service unavailable|·|，)"#, options: .regularExpression) != nil
            || lower.contains("service unavailable")
            || (hasStandalone503 && (
                lower.contains("sync disabled")
                    || lower.contains("unavailable")
                    || text.contains("接口")
                    || text.contains("未开启")
            ))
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
        if lower.range(of: #"\bhttp\s+[45]\d\d\b"#, options: .regularExpression) != nil {
            return true
        }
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
            || lower.contains("https sync failed")
            || lower.contains("/api/sync/")
            || lower.contains("bad gateway")
            || lower.contains("gateway timeout")
            || lower.contains("host unreachable")
            || lower.contains("broken pipe")
            || lower.contains("tls handshake")
            || lower.contains("certificate")
            || text.contains("超时")
            || text.contains("无法连接")
            || text.contains("连接失败")
            || text.contains("不可达")
            || text.contains("网络")
    }

    var detectedAuthErrorCode: Int? {
        if let code = remoteHTTPStatus, code == 401 || code == 503 {
            return code
        }
        let spoolError = (realtimeRunning || config.realtimeEnabled) ? realtimeSpool?.last_error : nil
        let candidates = [remoteError, realtimeError, spoolError, phaseErrorText].compactMap { $0 }
        for text in candidates {
            if let code = Self.detectAuthErrorCode(in: text) {
                return code
            }
        }
        return nil
    }

    var detectedOfflineReason: String? {
        let spoolError = (realtimeRunning || config.realtimeEnabled) ? realtimeSpool?.last_error : nil
        for raw in [remoteError, spoolError] {
            if let err = raw, !err.isEmpty, Self.detectAuthErrorCode(in: err) == nil {
                return summarizeOfflineReason(err)
            }
        }
        for raw in [realtimeError, phaseErrorText] {
            if let err = raw,
               !err.isEmpty,
               Self.detectAuthErrorCode(in: err) == nil,
               Self.isRemoteConnectivityOrAuthError(err)
            {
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

    // MARK: - Derived Counters & Badges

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
        if !doc.hasValidXorTailKey {
            count += 1
        }
        return count
    }

    var diagnosticsBadgeCount: Int {
        let doctorCount = isRunningDoctor ? 0 : doctorFailureCount
        return doctorCount + (appStatus.isServerRejected ? 1 : 0)
    }

    var completedBackfillBatches: Int {
        if let progress = (isSyncing ? activeSyncProgress : watcherBackfillProgress), progress.isBackfill {
            return progress.completedBatches
        }
        return 0
    }

    func handleSyncProgress(_ update: CollectorProgressUpdate) {
        if isSyncing {
            let base = activeSyncProgress ?? SyncProgress(
                kind: activeSyncTrigger,
                startedAt: activeSyncStartedAt ?? Date()
            )
            activeSyncProgress = base.applying(update)
            return
        }
        if update.isBackfill {
            let base = watcherBackfillProgress ?? SyncProgress(
                kind: .backfill,
                startedAt: Date(),
                isBackfillMode: true
            )
            watcherBackfillProgress = base.applying(update)
        }
    }

    var remainingOutboxBatches: [OutboxBatchFile] {
        let drop = min(queue.outboxBatches.count, max(0, completedBackfillBatches))
        return Array(queue.outboxBatches.dropFirst(drop))
    }

    var remainingBatchCount: Int {
        remainingOutboxBatches.count
    }

    var queueBadgeCount: Int {
        remainingBatchCount
    }

    var totalWatchedShards: Int {
        realtimeMessageShards + realtimeMediaShards
    }

    var trackedTableCount: Int {
        queue.cursorCount
    }

    var nextCatchupDate: Date? {
        guard config.autoSyncEnabled else { return nil }
        if let explicit = nextSyncDate { return explicit }
        if realtimeRunning {
            let base = realtimeLastCatchupDate ?? realtimeStartedAt ?? lastSyncDate ?? Date()
            return base.addingTimeInterval(TimeInterval(max(30, config.syncIntervalSeconds)))
        }
        return nil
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
        remainingBatchCount > 0
            || (realtimeSpool?.has_disk_spillover ?? false)
            || (realtimeSpool?.pending_records ?? 0) > 0
            || (realtimeSpool?.pending_blobs ?? 0) > 0
    }

    var lastDiskSpillTime: Date? {
        if let explicit = lastSpillDate {
            return explicit
        }
        return queue.outboxBatches.map(\.modified).max()
    }

    var remainingDiskBytes: Int64 {
        remainingOutboxBatches.reduce(0) { $0 + $1.bytes } + queue.stagedTotalBytes
    }

    func mainHeaderSubtitle(now: Date = Date()) -> String {
        if retryFailedBanner {
            switch appStatus {
            case .offline:
                return "刚刚重试仍无法连接，联网后会自动补传"
            case .authError:
                return "刚刚重试仍返回 401，请更新 Token"
            case .serviceUnavailable:
                return "刚刚重试仍返回 503，请先在服务器开启同步接口"
            default:
                break
            }
        }

        switch appStatus {
        case .setup(let need):
            return need.subtitle
        case .syncing(let progress):
            return progress.activeSubtitle(trackedTables: trackedTableCount)
        case .offline(let since, let batches):
            let storage = batches > 0 ? "数据暂存在硬盘" : "数据暂存在内存"
            return "已离线 \(Format.span(since: since, now: now))，\(storage)，联网后自动补传"
        case .authError:
            return "服务器返回 401，推送已暂停；本地采集不受影响"
        case .serviceUnavailable:
            return "服务器返回 503，推送已暂停；本地采集不受影响"
        case .paused:
            if config.autoSyncEnabled {
                return "每 \(Format.intervalLabel(config.syncIntervalSeconds))同步一次，撤回的消息无法留存"
            }
            return "自动同步已全部关闭，只能手动同步"
        case .healthy:
            guard let last = lastSyncDate else {
                return "等待首次同步"
            }
            let elapsed = max(0, Int(now.timeIntervalSince(last)))
            if elapsed < 60 {
                if let count = lastSyncRecordCount, count > 0 {
                    return "上次同步：刚刚，\(Format.int(count)) 条记录"
                }
                return "上次同步：刚刚"
            }
            return "上次同步 \(Format.relativeAgo(last, now: now))"
        }
    }

    func panelShortSubtitle(now: Date = Date()) -> String {
        switch appStatus {
        case .offline(let since, _):
            return "已离线 \(Format.span(since: since, now: now))"
        case .authError, .serviceUnavailable:
            return "推送已暂停，数据已暂存"
        case .paused:
            if config.autoSyncEnabled {
                return "每 \(Format.intervalLabel(config.syncIntervalSeconds))同步一次"
            }
            return "只能手动同步"
        case .setup, .syncing, .healthy:
            return mainHeaderSubtitle(now: now)
        }
    }

    // MARK: - Configuration & Immediate-Apply Settings Helpers

    func saveConfiguration(restartWatcherIfNeeded: Bool = true) {
        config.save()
        hasSavedConfigFile = true
        let keychainStatus = KeychainStore.saveToken(apiToken)
        refreshPermissions()
        refreshQueue()
        if keychainStatus == errSecSuccess {
            appendLog("服务器设置已保存，连接与监听已刷新", level: .info, module: "app")
        } else {
            appendLog("已保存配置，但更新钥匙串 Token 失败（OSStatus \(keychainStatus)）", level: .error, module: "app")
        }
        guard restartWatcherIfNeeded else { return }
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
        scheduleNextSync()
    }

    func saveServerSettings(
        baseURL: String,
        token: String,
        verifiedResult: ConnectionTestResult?,
        forced: Bool = false
    ) {
        let wasAuthError = appStatus.isServerRejected
        let bufferedRecords = realtimeSpool?.pending_records ?? 0
        config.apiBaseURL = baseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        apiToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        config.save()
        hasSavedConfigFile = true
        let keychainStatus = KeychainStore.saveToken(apiToken)
        if keychainStatus != errSecSuccess {
            appendLog("已保存配置，但更新钥匙串 Token 失败（OSStatus \(keychainStatus)）", level: .error, module: "app")
        }
        if let verifiedResult {
            applyRemoteStatusResult(verifiedResult)
            if verifiedResult.succeeded {
                clearStaleRealtimeErrors()
                lastConnectionCheckDate = verifiedResult.testedAt
                appendLog("服务器设置已保存，连接与监听已刷新", level: .info, module: "app")
            } else if forced {
                appendLog("服务器设置已保存，尚未验证", level: .warn, module: "push")
            }
        } else if forced {
            appendLog("服务器设置已保存，尚未验证", level: .warn, module: "push")
        }
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
        scheduleNextSync()

        if verifiedResult?.succeeded == true && (wasAuthError || bufferedRecords > 0) && hasFullDiskAccess {
            triggerSyncNow(trigger: .recovery)
        }
    }

    func updateSyncInterval(_ seconds: Int) {
        guard config.syncIntervalSeconds != seconds else { return }
        config.syncIntervalSeconds = seconds
        persistAndApplySyncSettings()
    }

    func togglePureMemoryMode(_ enabled: Bool) {
        guard config.pureMemoryMode != enabled else { return }
        config.pureMemoryMode = enabled
        persistAndApplySyncSettings()
    }

    func updateMemorySpoolMiB(_ mib: Int) {
        guard config.maxMemorySpoolMiB != mib else { return }
        config.maxMemorySpoolMiB = mib
        persistAndApplySyncSettings()
    }

    func updateSpillAfterSeconds(_ seconds: Int) {
        guard config.spillAfterSeconds != seconds else { return }
        config.spillAfterSeconds = seconds
        persistAndApplySyncSettings()
    }

    func updateFlushIntervalSeconds(_ seconds: Int) {
        guard config.flushIntervalSeconds != seconds else { return }
        config.flushIntervalSeconds = seconds
        persistAndApplySyncSettings()
    }

    func selectWeChatAccount(dir: String, wxid: String) {
        let trimmedDir = dir.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedWxid = wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard config.wechatDir != trimmedDir || config.wxid != trimmedWxid else { return }
        config.wechatDir = trimmedDir
        config.wxid = trimmedWxid
        config.save()
        hasSavedConfigFile = true
        refreshPermissions()
        appendLog("已切换账号目录：\(trimmedWxid)，监听已重启", level: .info, module: "app")
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        }
    }

    func updateKeychainAccount(_ account: String) {
        let trimmed = account.trimmingCharacters(in: .whitespacesAndNewlines)
        guard config.account != trimmed else { return }
        config.account = trimmed
        config.save()
        hasSavedConfigFile = true
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        }
    }

    func updateSpoolDir(_ path: String) {
        let trimmed = path.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, config.spoolDir != trimmed else { return }
        config.spoolDir = trimmed
        config.save()
        hasSavedConfigFile = true
        refreshQueue()
        appendLog("暂存目录已更改", level: .info, module: "app")
        if config.realtimeEnabled && hasFullDiskAccess {
            restartRealtimeWatcher()
        }
    }

    private func persistAndApplySyncSettings() {
        config.save()
        hasSavedConfigFile = true
        if config.realtimeEnabled && hasFullDiskAccess && (activeWatcher != nil || watchStartTask != nil || watchRestartTask != nil) {
            restartRealtimeWatcher()
        } else {
            scheduleNextSync()
        }
    }

    func completeOnboarding(
        serverURL: String,
        token: String,
        enableRealtime: Bool,
        enableLoginItem: Bool,
        startInitialSync: Bool = true
    ) async {
        config.apiBaseURL = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        config.realtimeEnabled = enableRealtime
        apiToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        onboardingDismissed = true
        consumePendingFDARelaunchOnboarding()
        clearStaleRealtimeErrors()
        remoteError = nil
        remoteHTTPStatus = nil
        if enableLoginItem != loginItemEnabled {
            toggleLoginItem(enableLoginItem)
        }
        saveConfiguration()
        let canStartInitial = startInitialSync
            && hasFullDiskAccess
            && !config.apiBaseURL.isEmpty
            && !config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !config.wxid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        if canStartInitial {
            let started = Date()
            scheduledSyncTask?.cancel()
            scheduledSyncTask = nil
            if nextSyncDate != nil { nextSyncDate = nil }
            isSyncing = true
            syncDoneFlash = false
            retryFailedBanner = false
            watcherBackfillProgress = nil
            activeSyncTrigger = .initial
            activeSyncStartedAt = started
            activeSyncProgress = SyncProgress(kind: .initial, startedAt: started)
            phase = .syncing
            Task { await performSync(trigger: .initial) }
        } else {
            Task { await refreshRemoteStatus() }
        }
    }

    func toggleAutoSync(_ enabled: Bool) {
        guard config.autoSyncEnabled != enabled else { return }
        config.autoSyncEnabled = enabled
        config.save()
        hasSavedConfigFile = true
        appendLog(enabled ? "已开启定期兜底同步" : "已关闭定期兜底同步", level: .info, module: "sync")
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
        appendLog(enabled ? "实时监听已打开" : "实时监听已关闭", level: enabled ? .info : .warn, module: "watch")
        if enabled {
            startRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
        scheduleNextSync()
    }

    // MARK: - Permissions, Finder, Login Item & Remote Status

    func refreshPermissions() {
        if let permissionProbe {
            hasFullDiskAccess = permissionProbe(config.wechatDir)
            return
        }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let allAccounts = AppConfig.discoverWeChatAccounts(home: home)
        discoveredAccounts = allAccounts
        if config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
           let first = allAccounts.first
        {
            config.wechatDir = first.dir
            if config.wxid.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                config.wxid = first.wxid
            }
        }
        let dir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        if !dir.isEmpty {
            let probe = "\(dir)/db_storage"
            do {
                let entries = try FileManager.default.contentsOfDirectory(atPath: probe)
                if !entries.isEmpty {
                    hasFullDiskAccess = true
                    return
                }
            } catch {
                if Self.isPermissionDenied(error) {
                    hasFullDiskAccess = false
                    return
                }
            }
        }
        hasFullDiskAccess = Self.probeFullDiskAccess(home: home)
    }

    private static func isPermissionDenied(_ error: Error) -> Bool {
        let ns = error as NSError
        if ns.domain == NSCocoaErrorDomain && ns.code == NSFileReadNoPermissionError {
            return true
        }
        if ns.domain == NSPOSIXErrorDomain && (ns.code == Int(EPERM) || ns.code == Int(EACCES)) {
            return true
        }
        if let underlying = ns.userInfo[NSUnderlyingErrorKey] as? Error {
            return isPermissionDenied(underlying)
        }
        return false
    }

    /// Probes macOS Full Disk Access independently of whether WeChat has created a `wxid_*` folder.
    private static func probeFullDiskAccess(home: String) -> Bool {
        let fm = FileManager.default
        let wechatContainerProbes = [
            "\(home)/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files",
            "\(home)/Library/Containers/com.tencent.xinWeChat/Data",
        ]
        for path in wechatContainerProbes {
            do {
                _ = try fm.contentsOfDirectory(atPath: path)
                return true
            } catch {
                if isPermissionDenied(error) {
                    return false
                }
            }
        }

        let tccPath = "\(home)/Library/Application Support/com.apple.TCC/TCC.db"
        let fd = open(tccPath, O_RDONLY)
        if fd >= 0 {
            close(fd)
            return true
        }

        for protectedDir in ["\(home)/Library/Safari", "\(home)/Library/Messages"] {
            if (try? fm.contentsOfDirectory(atPath: protectedDir)) != nil {
                return true
            }
        }
        return false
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
        if let connectionTester {
            return await connectionTester(baseURL, token)
        }
        return await RemoteStatusClient.testConnection(baseURL: baseURL, token: token)
    }

    func refreshRemoteStatus() async {
        lastStatusRefreshDate = Date()
        let result = await testConnection(baseURL: config.apiBaseURL, token: apiToken)
        applyRemoteStatusResult(result)
    }

    func runDiagnosticsConnectionCheck() {
        guard !isCheckingConnection else { return }
        isCheckingConnection = true
        connectionRunningStep = 0
        Task {
            let result = await testConnection(baseURL: config.apiBaseURL, token: apiToken)
            applyRemoteStatusResult(result)
            lastConnectionCheckDate = result.testedAt

            // Advance progressively only after fresh results arrive, and never past a failed step.
            if detectedOfflineReason == nil {
                if result.succeeded {
                    connectionRunningStep = 1
                    try? await Task.sleep(for: .milliseconds(140))
                    connectionRunningStep = 2
                    try? await Task.sleep(for: .milliseconds(140))
                } else if result.httpStatus == 401 {
                    connectionRunningStep = 1
                    try? await Task.sleep(for: .milliseconds(140))
                } else if result.httpStatus == 503 {
                    connectionRunningStep = 2
                    try? await Task.sleep(for: .milliseconds(140))
                }
            }

            connectionRunningStep = nil
            isCheckingConnection = false
        }
    }

    func applyRemoteStatusResult(_ result: ConnectionTestResult) {
        remoteHTTPStatus = result.httpStatus
        remoteLatencyMs = result.latencyMs
        lastConnectionCheckDate = result.testedAt
        if result.succeeded, let status = result.remoteStatus {
            remoteStatus = status
            remoteError = nil
            lastRemoteRefreshDate = result.testedAt
            clearStaleRealtimeErrors()
            if case .failed(let msg) = phase, Self.isRemoteConnectivityOrAuthError(msg) {
                phase = .succeeded
            }
            if detectedOfflineReason == nil {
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

    func flashDirectPushPulse() {
        directPushPulseActive = true
        directPulseTask?.cancel()
        directPulseTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1.8))
            guard !Task.isCancelled else { return }
            self?.directPushPulseActive = false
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

extension DoctorReport {
    var hasValidXorTailKey: Bool {
        guard let key = xor_tail_key else { return false }
        return (0 ... 255).contains(key)
    }
}
