import AppKit
import Foundation
import Observation
import ServiceManagement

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

    var liveLog: String = ""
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

    private var scheduledSyncTask: Task<Void, Never>?
    private var watchProcess: Process?
    private var watchStdinPipe: Pipe?
    private var pendingWatchRpcs: [String: CheckedContinuation<Data?, Never>] = [:]
    private var watchRestartTask: Task<Void, Never>?
    private var isTerminating: Bool = false
    private var lastStatusRefreshDate: Date = .distantPast
    private var lastCatchupSyncMs: Int64 = 0
    private var cachedStateMtime: Date?
    private var cachedStateSize: Int64 = -1
    private var cachedUpgradesMtime: Date?
    private var cachedUpgradesSize: Int64 = -1
    private var cachedShardStampCount: Int = 0
    private var cachedCursorCount: Int = 0
    private var cachedPendingUpgrades: [PendingUpgradeItem] = []

    private static let logDateFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss"
        return fmt
    }()

    private static let testTimeFormatter: DateFormatter = {
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss"
        return fmt
    }()

    init(skipAutoStart: Bool = false) {
        let existed = AppConfig.configFileExists
        let cfg = AppConfig.load()
        self.hasSavedConfigFile = existed
        self.config = cfg
        self.apiToken = skipAutoStart ? "" : KeychainStore.loadToken()
        self.loginItemEnabled = Self.isLoginItemInstalled()
        self.wechatVersion = Self.detectWeChatVersion()

        if skipAutoStart {
            return
        }

        refreshPermissions()
        refreshQueue()

        let versionSuffix = wechatVersion.map { " · 微信 \($0)" } ?? ""
        let wxidSuffix = cfg.wxid.isEmpty ? "" : " · \(cfg.wxid)"
        appendLog("WxDbSync 已启动\(versionSuffix)\(wxidSuffix)", level: .info, module: "app")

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
                    }
                    // Only spawn a standalone wake catch-up subprocess when `watch` is not active.
                    if !self.realtimeRunning && self.config.autoSyncEnabled && !self.isSyncing {
                        await self.performSync(trigger: .wake)
                    } else {
                        self.scheduleNextSync()
                    }
                }
            }
        }

        Task {
            await refreshRemoteStatus()
            if self.config.realtimeEnabled && self.hasFullDiskAccess && !self.needsInitialSetup {
                self.startRealtimeWatcher()
            }
            // Run one startup catch-up subprocess when `watch` is not running to close offline gaps.
            if !self.realtimeRunning && self.config.autoSyncEnabled && self.hasFullDiskAccess && !self.needsInitialSetup {
                await self.performSync(trigger: .startup)
            } else {
                self.scheduleNextSync()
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
                fraction: nil,
                currentStepIndex: nil,
                currentStepName: nil,
                steps: nil,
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

    private var phaseErrorText: String? {
        if case .failed(let msg) = phase { return msg }
        return nil
    }

    private var detectedAuthErrorCode: Int? {
        if let code = remoteHTTPStatus, code == 401 || code == 503 {
            return code
        }
        let candidates = [remoteError, realtimeError, realtimeSpool?.last_error, phaseErrorText].compactMap { $0 }
        for text in candidates {
            if text.contains("401") || text.localizedCaseInsensitiveContains("unauthorized") {
                return 401
            }
            if text.contains("503") || text.localizedCaseInsensitiveContains("service unavailable") {
                return 503
            }
        }
        return nil
    }

    private var detectedOfflineReason: String? {
        if let err = remoteError, !err.isEmpty {
            return summarizeOfflineReason(err)
        }
        if let err = realtimeError, !err.isEmpty {
            return summarizeOfflineReason(err)
        }
        if let err = realtimeSpool?.last_error, !err.isEmpty {
            return summarizeOfflineReason(err)
        }
        if let err = phaseErrorText, !err.isEmpty {
            return summarizeOfflineReason(err)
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
        if let explicit = nextSyncDate {
            return explicit
        }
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
        let prefix = tok.prefix(4)
        let suffix = tok.suffix(4)
        return "\(prefix)••••••••\(suffix)"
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

    var wxDbBinaryPath: String {
        if let execDir = Bundle.main.executableURL?.deletingLastPathComponent() {
            let bundled = execDir.appendingPathComponent("wx-db").path
            if FileManager.default.isExecutableFile(atPath: bundled) {
                return bundled
            }
        }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        for candidate in ["\(home)/bin/wx-db", "\(home)/.local/bin/wx-db", "/usr/local/bin/wx-db"] {
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return "\(home)/bin/wx-db"
    }

    // MARK: - Configuration & Controls

    func saveConfiguration() {
        config.save()
        hasSavedConfigFile = true
        KeychainStore.saveToken(apiToken)
        refreshPermissions()
        refreshQueue()
        appendLog("已保存配置并更新钥匙串 Token", level: .info, module: "app")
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
        if !realtimeRunning && hasFullDiskAccess {
            await performSync(trigger: .startup)
        }
    }

    func toggleAutoSync(_ enabled: Bool) {
        guard config.autoSyncEnabled != enabled else { return }
        config.autoSyncEnabled = enabled
        config.save()
        hasSavedConfigFile = true
        appendLog(enabled ? "已开启定期兜底同步" : "已暂停定期兜底同步", level: .info, module: "sync")
        if config.realtimeEnabled && watchProcess != nil {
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

    func restartRealtimeWatcher() {
        stopRealtimeWatcher(waitForExit: false)
        startRealtimeWatcher()
    }

    func startRealtimeWatcher() {
        watchRestartTask?.cancel()
        watchRestartTask = nil
        guard !isTerminating, config.realtimeEnabled else {
            scheduleNextSync()
            return
        }
        if let existing = watchProcess, existing.isRunning {
            scheduleNextSync()
            return
        }
        refreshPermissions()
        guard hasFullDiskAccess else {
            realtimeError = "缺少完全磁盘访问权限，实时监听未启动"
            scheduleNextSync()
            return
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !serverURL.isEmpty, !wechatDir.isEmpty, !wxid.isEmpty else {
            realtimeError = "配置不完整，实时监听未启动"
            scheduleNextSync()
            return
        }

        let catchupIntervalSecs = config.autoSyncEnabled ? max(30, config.syncIntervalSeconds) : 0
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: wxDbBinaryPath)
        proc.arguments = [
            "wechat", "watch",
            "--wechat-dir", wechatDir,
            "--account", config.account,
            "--wxid", wxid,
            "--spool", config.spoolDir,
            "--server", serverURL,
            "--max-mem-mb", String(max(4, config.maxMemorySpoolMiB)),
            "--spill-after-secs", String(max(5, config.spillAfterSeconds)),
            "--flush-secs", String(max(1, config.flushIntervalSeconds)),
            "--sync-interval-secs", String(catchupIntervalSecs),
        ]
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        let tok = apiToken.trimmingCharacters(in: .whitespacesAndNewlines)
        if !tok.isEmpty {
            env["WX_DB_SYNC_TOKEN"] = tok
        }
        proc.environment = env

        let inPipe = Pipe()
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardInput = inPipe
        proc.standardOutput = outPipe
        proc.standardError = errPipe

        do {
            try proc.run()
        } catch {
            realtimeError = "启动实时监听失败：\(error.localizedDescription)"
            appendLog(realtimeError ?? "", level: .error, module: "watch")
            scheduleNextSync()
            return
        }

        watchProcess = proc
        watchStdinPipe = inPipe
        if !realtimeRunning { realtimeRunning = true }
        realtimeStartedAt = Date()
        if realtimeError != nil { realtimeError = nil }
        if realtimeCatchupError != nil { realtimeCatchupError = nil }
        lastCatchupSyncMs = 0
        // Cancel any standalone periodic `wechat sync` timer while `watch` handles catch-up in-process.
        scheduleNextSync()
        let catchupNote = catchupIntervalSecs > 0 ? "，进程内补同步 \(catchupIntervalSecs)s" : "，已关闭定期补同步"
        appendLog(
            "实时监听进程已启动（pid \(proc.processIdentifier)，上限 \(config.maxMemorySpoolMiB) MiB，断网 \(config.spillAfterSeconds)s 落盘\(catchupNote)）",
            level: .info,
            module: "watch"
        )

        // Concurrently drain stderr so pipe buffer saturation (16–64 KiB) can never deadlock watch.
        let errGroup = DispatchGroup()
        let errTailBox = LockedDataBuffer(maxBytes: 32 * 1024)
        errGroup.enter()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            defer { errGroup.leave() }
            let errHandle = errPipe.fileHandleForReading
            var lineBuf = Data()
            while true {
                let chunk = errHandle.availableData
                if chunk.isEmpty { break }
                errTailBox.append(chunk)

                lineBuf.append(chunk)
                while let nl = lineBuf.firstIndex(of: 0x0A) {
                    let lineData = lineBuf.subdata(in: 0 ..< nl)
                    lineBuf.removeSubrange(0 ... nl)
                    if let line = String(data: lineData, encoding: .utf8)?
                        .trimmingCharacters(in: .whitespacesAndNewlines),
                       !line.isEmpty
                    {
                        Task { @MainActor [weak self] in
                            self?.appendLog(line, level: .warn, module: "watch")
                        }
                    }
                }
            }
            if !lineBuf.isEmpty,
               let line = String(data: lineBuf, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
               !line.isEmpty
            {
                Task { @MainActor [weak self] in
                    self?.appendLog(line, level: .warn, module: "watch")
                }
            }
        }

        DispatchQueue.global(qos: .utility).async { [weak self] in
            let handle = outPipe.fileHandleForReading
            var buffer = Data()
            let dec = JSONDecoder()
            while true {
                let chunk = handle.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
                while let nl = buffer.firstIndex(of: 0x0A) {
                    let lineData = buffer.subdata(in: 0 ..< nl)
                    buffer.removeSubrange(0 ... nl)
                    if lineData.isEmpty { continue }
                    if let header = try? dec.decode(WatchRpcHeader.self, from: lineData),
                       header.type == "rpc_result"
                    {
                        Task { @MainActor [weak self] in
                            self?.handleWatchRpcResult(id: header.id, data: lineData)
                        }
                    } else if let status = try? dec.decode(WatchStatusLine.self, from: lineData) {
                        Task { @MainActor [weak self] in
                            self?.handleWatchStatus(status)
                        }
                    }
                }
            }
            errGroup.wait()
            let errData = errTailBox.snapshot()
            let errStr = String(data: errData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            proc.waitUntilExit()
            let code = proc.terminationStatus
            Task { @MainActor [weak self] in
                guard let self else { return }
                if self.watchProcess === proc {
                    self.watchProcess = nil
                    self.watchStdinPipe = nil
                    self.failAllPendingWatchRpcs()
                    if self.realtimeRunning { self.realtimeRunning = false }
                    self.realtimeStartedAt = nil
                    if self.realtimeWatchMode != nil { self.realtimeWatchMode = nil }
                    self.lastCatchupSyncMs = 0
                    self.scheduleNextSync()
                }
                if !self.isTerminating && self.config.realtimeEnabled && self.watchProcess == nil {
                    self.realtimeError = errStr.isEmpty ? "实时监听退出（码 \(code)），5 秒后自动重启" : errStr
                    self.lastRemoteErrorDate = Date()
                    self.appendLog("实时监听意外退出（码 \(code)），5 秒后自动重启", level: .warn, module: "watch")
                    self.watchRestartTask = Task { [weak self] in
                        try? await Task.sleep(for: .seconds(5))
                        guard let self, !Task.isCancelled else { return }
                        self.startRealtimeWatcher()
                    }
                }
            }
        }
    }

    func stopRealtimeWatcher(waitForExit: Bool) {
        watchRestartTask?.cancel()
        watchRestartTask = nil
        guard let proc = watchProcess else {
            if realtimeRunning { realtimeRunning = false }
            realtimeStartedAt = nil
            if realtimeWatchMode != nil { realtimeWatchMode = nil }
            lastCatchupSyncMs = 0
            scheduleNextSync()
            return
        }
        watchProcess = nil
        watchStdinPipe = nil
        failAllPendingWatchRpcs()
        if realtimeRunning { realtimeRunning = false }
        realtimeStartedAt = nil
        if realtimeWatchMode != nil { realtimeWatchMode = nil }
        lastCatchupSyncMs = 0
        if proc.isRunning {
            proc.terminate() // Sends SIGTERM so MemorySpool spills safely to disk.
            if waitForExit {
                let deadline = Date().addingTimeInterval(4.0)
                while proc.isRunning && Date() < deadline {
                    Thread.sleep(forTimeInterval: 0.05)
                }
            }
        }
        appendLog("已停止实时 WAL 监听", level: .info, module: "watch")
        scheduleNextSync()
    }

    private func handleWatchRpcResult(id: String, data: Data) {
        if let cont = pendingWatchRpcs.removeValue(forKey: id) {
            cont.resume(returning: data)
        }
    }

    private func failAllPendingWatchRpcs() {
        let pending = pendingWatchRpcs
        pendingWatchRpcs.removeAll()
        for (_, cont) in pending {
            cont.resume(returning: nil)
        }
    }

    private func sendWatchRpc<T: Decodable & Sendable>(
        cmd: String,
        as _: T.Type
    ) async -> WatchRpcResponse<T>? {
        guard let proc = watchProcess, proc.isRunning, let inPipe = watchStdinPipe else {
            return nil
        }
        let id = UUID().uuidString
        guard var payload = try? JSONEncoder().encode(WatchRpcRequest(id: id, cmd: cmd)) else {
            return nil
        }
        payload.append(0x0A)
        do {
            try inPipe.fileHandleForWriting.write(contentsOf: payload)
        } catch {
            return nil
        }
        let rawData: Data? = await withCheckedContinuation { cont in
            pendingWatchRpcs[id] = cont
        }
        guard let rawData else { return nil }
        return try? JSONDecoder().decode(WatchRpcResponse<T>.self, from: rawData)
    }

    private func handleWatchStatus(_ st: WatchStatusLine) {
        // Deduplicate every @Observable write so 15s heartbeats do not invalidate SwiftUI views.
        if realtimeMessageShards != st.message_shards {
            realtimeMessageShards = st.message_shards
        }
        if realtimeMediaShards != st.media_shards {
            realtimeMediaShards = st.media_shards
        }
        if realtimePendingMedia != st.pending_media {
            realtimePendingMedia = st.pending_media
        }
        if realtimePendingVoices != st.pending_voices {
            realtimePendingVoices = st.pending_voices
        }
        let prevRecalls = realtimeSpool?.recalls_captured_total ?? 0
        if realtimeSpool != st.spool {
            realtimeSpool = st.spool
            if st.spool.recalls_captured_total > prevRecalls {
                let diff = st.spool.recalls_captured_total - prevRecalls
                appendLog("捕获撤回事件，已在撤回前留存 \(diff) 条消息", level: .info, module: "watch")
            }
        }
        if realtimeWatchMode != st.watch_mode {
            realtimeWatchMode = st.watch_mode
        }
        let nextCatchupCount = st.catchup_syncs ?? 0
        if realtimeCatchupSyncs != nextCatchupCount {
            realtimeCatchupSyncs = nextCatchupCount
        }
        let prevCatchupError = realtimeCatchupError
        if realtimeCatchupError != st.catchup_error {
            realtimeCatchupError = st.catchup_error
            if let err = st.catchup_error, err != prevCatchupError {
                lastRemoteErrorDate = Date()
                if !err.contains("401") && !err.contains("503") && offlineSince == nil {
                    offlineSince = Date()
                }
                appendLog("定期补同步异常：\(err)", level: .error, module: "sync")
            }
        }
        let combinedError = st.catchup_error ?? st.spool.last_error
        if realtimeError != combinedError {
            realtimeError = combinedError
            if let err = combinedError {
                lastRemoteErrorDate = Date()
                if !err.contains("401") && !err.contains("503") && offlineSince == nil {
                    offlineSince = Date()
                }
            } else if remoteError == nil {
                offlineSince = nil
            }
        }

        if let catchupMs = st.last_catchup_sync_ms, catchupMs > lastCatchupSyncMs {
            lastCatchupSyncMs = catchupMs
            let catchupDate = Date(timeIntervalSince1970: TimeInterval(catchupMs) / 1000.0)
            if realtimeLastCatchupDate != catchupDate {
                realtimeLastCatchupDate = catchupDate
            }
            if let prev = lastSyncDate {
                if catchupDate > prev {
                    lastSyncDate = catchupDate
                }
            } else {
                lastSyncDate = catchupDate
            }
            if phase == .idle {
                phase = .succeeded
            }
            if st.catchup_error == nil {
                lastSuccessfulPushDate = catchupDate
                offlineSince = nil
                appendLog("进程内定期补同步完成（累计第 \(nextCatchupCount) 次）", level: .info, module: "sync")
                refreshQueue()
                if Date().timeIntervalSince(lastStatusRefreshDate) >= 15 {
                    lastStatusRefreshDate = Date()
                    Task { await refreshRemoteStatus() }
                }
            }
        }

        if st.type == "flush", let fl = st.flush {
            if let err = fl.error {
                lastRemoteErrorDate = Date()
                if !err.contains("401") && !err.contains("503") && offlineSince == nil {
                    offlineSince = Date()
                }
                let spillNote = fl.spilled_to_disk ? "（已自动溢写硬盘队列）" : ""
                appendLog("推送失败：\(err)\(spillNote)", level: .error, module: "push")
                if fl.spilled_to_disk {
                    refreshQueue()
                }
            } else if fl.mem_records_delivered > 0 || fl.disk_batches_delivered > 0 {
                let now = Date()
                lastSyncDate = now
                lastSuccessfulPushDate = now
                if remoteError == nil {
                    offlineSince = nil
                }
                let summary = "直推 \(fl.mem_records_delivered) 条记录，媒体 \(fl.mem_blobs_delivered)"
                    + (fl.disk_batches_delivered > 0 ? "，补传硬盘 \(fl.disk_batches_delivered) 批" : "")
                appendLog(summary, level: .info, module: "push")
                // Pure-memory flushes do not touch disk; only rescan disk queue when disk spillover drained.
                if fl.disk_batches_delivered > 0 || fl.spilled_to_disk {
                    refreshQueue()
                }
                if Date().timeIntervalSince(lastStatusRefreshDate) >= 15 {
                    lastStatusRefreshDate = Date()
                    Task { await refreshRemoteStatus() }
                }
            }
        } else if st.type == "ready" {
            let modeSuffix = st.watch_mode.map { "，监听模式=\($0)" } ?? ""
            appendLog("就绪：监听 \(st.message_shards) 个消息分片、\(st.media_shards) 个语音分片\(modeSuffix)", level: .info, module: "watch")
        }
    }

    // MARK: - Permissions & System Actions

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
        let service = SMAppService.mainApp
        let uid = getuid()
        // Always clean up legacy manual LaunchAgents so only SMAppService manages login startup.
        Self.runSimple("/bin/launchctl", ["bootout", "gui/\(uid)/com.wx-db.gui"])
        Self.runSimple("/bin/launchctl", ["bootout", "gui/\(uid)/com.wx-db.sync"])
        try? FileManager.default.removeItem(at: Self.guiLaunchAgentURL)

        do {
            if enabled {
                try service.register()
                loginItemEnabled = service.status == .enabled || service.status == .requiresApproval
                appendLog("已通过 macOS 系统登录项启用开机自启", level: .info, module: "app")
            } else {
                if service.status == .enabled || service.status == .requiresApproval {
                    try service.unregister()
                }
                loginItemEnabled = false
                appendLog("已关闭 WxDbSync 开机自启", level: .info, module: "app")
            }
        } catch {
            loginItemEnabled = Self.isLoginItemInstalled()
            appendLog("切换开机自启失败：\(error.localizedDescription)", level: .warn, module: "app")
        }
    }

    // MARK: - Remote Status & Non-Destructive Connection Test

    func testConnection(baseURL: String, token: String) async -> ConnectionTestResult {
        let testedAt = Date()
        let timeStr = Self.testTimeFormatter.string(from: testedAt)
        let base = baseURL
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard !base.isEmpty, let url = URL(string: "\(base)/api/sync/status") else {
            return ConnectionTestResult(
                succeeded: false,
                httpStatus: nil,
                latencyMs: nil,
                title: "无效的服务器地址",
                subtitle: "请填写完整的 http:// 或 https:// 地址 · \(timeStr)",
                testedAt: testedAt,
                remoteStatus: nil
            )
        }

        isTestingAPI = true
        defer { isTestingAPI = false }

        var req = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 10)
        let tok = token.trimmingCharacters(in: .whitespacesAndNewlines)
        if !tok.isEmpty {
            req.setValue("Bearer \(tok)", forHTTPHeaderField: "Authorization")
        }

        let start = Date()
        do {
            let (data, resp) = try await URLSession.shared.data(for: req)
            let elapsed = Int(Date().timeIntervalSince(start) * 1000)
            guard let http = resp as? HTTPURLResponse else {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: nil,
                    latencyMs: elapsed,
                    title: "非 HTTP 响应",
                    subtitle: "请检查服务器地址是否指向 wx-db 归档服务 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            if http.statusCode == 503 {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 503,
                    latencyMs: elapsed,
                    title: "503 · 服务端未开启同步接口",
                    subtitle: "请在服务端环境变量中配置 WX_DB_SYNC_TOKEN 后重试 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            if http.statusCode == 401 {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 401,
                    latencyMs: elapsed,
                    title: "401 · Token 无效或已吊销",
                    subtitle: "服务端拒绝了这个 Token，请在服务端重新生成后粘贴 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            guard (200 ..< 300).contains(http.statusCode) else {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: http.statusCode,
                    latencyMs: elapsed,
                    title: "HTTP \(http.statusCode) · 服务异常",
                    subtitle: "请检查归档服务端日志并稍后重试 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            let decoded = try JSONDecoder().decode(RemoteStatus.self, from: data)
            return ConnectionTestResult(
                succeeded: true,
                httpStatus: http.statusCode,
                latencyMs: elapsed,
                title: "连接成功 · \(elapsed) ms",
                subtitle: "服务端同步接口已开启 · \(timeStr) 测试",
                testedAt: testedAt,
                remoteStatus: decoded
            )
        } catch {
            let nsErr = error as NSError
            let isTimeout = nsErr.code == NSURLErrorTimedOut
            return ConnectionTestResult(
                succeeded: false,
                httpStatus: nil,
                latencyMs: nil,
                title: isTimeout ? "网络超时" : "连接失败",
                subtitle: isTimeout
                    ? "10 秒内未收到服务端响应，请检查网络或服务器地址 · \(timeStr)"
                    : "\(error.localizedDescription) · \(timeStr)",
                testedAt: testedAt,
                remoteStatus: nil
            )
        }
    }

    func refreshRemoteStatus() async {
        let result = await testConnection(baseURL: config.apiBaseURL, token: apiToken)
        remoteHTTPStatus = result.httpStatus
        remoteLatencyMs = result.latencyMs
        if result.succeeded, let status = result.remoteStatus {
            remoteStatus = status
            remoteError = nil
            lastRemoteRefreshDate = result.testedAt
            if realtimeError == nil {
                offlineSince = nil
            }
            if case .failed = phase {
                phase = .succeeded
            }
        } else {
            remoteError = result.title
            lastRemoteErrorDate = result.testedAt
            if result.httpStatus != 401 && result.httpStatus != 503 && offlineSince == nil {
                offlineSince = result.testedAt
            }
        }
    }

    // MARK: - Spool Queue Inspection

    func refreshQueue() {
        let spoolPath = config.spoolDir
        let prevMtime = cachedStateMtime
        let prevSize = cachedStateSize
        let prevUpgradesMtime = cachedUpgradesMtime
        let prevUpgradesSize = cachedUpgradesSize
        let prevShards = cachedShardStampCount
        let prevCursors = cachedCursorCount
        let prevUpgrades = cachedPendingUpgrades

        DispatchQueue.global(qos: .utility).async { [weak self] in
            let spool = URL(fileURLWithPath: spoolPath, isDirectory: true)
            var snap = SpoolQueueSnapshot()

            let outboxDir = spool.appendingPathComponent("outbox", isDirectory: true)
            if let files = try? FileManager.default.contentsOfDirectory(
                at: outboxDir,
                includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey]
            ) {
                snap.outboxBatches = files
                    .filter { ["jsonl", "ndjson", "zst"].contains($0.pathExtension.lowercased()) }
                    .sorted { $0.lastPathComponent < $1.lastPathComponent }
                    .map { url in
                        let vals = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
                        return OutboxBatchFile(
                            id: url.lastPathComponent,
                            name: url.lastPathComponent,
                            bytes: Int64(vals?.fileSize ?? 0),
                            modified: vals?.contentModificationDate ?? .distantPast
                        )
                    }
            }

            let stagedDir = spool.appendingPathComponent("staged", isDirectory: true)
            if let enumerator = FileManager.default.enumerator(
                at: stagedDir,
                includingPropertiesForKeys: [.isRegularFileKey, .fileSizeKey]
            ) {
                for case let fileURL as URL in enumerator {
                    let vals = try? fileURL.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
                    if vals?.isRegularFile == true {
                        snap.stagedFileCount += 1
                        snap.stagedTotalBytes += Int64(vals?.fileSize ?? 0)
                    }
                }
            }

            var nextMtime = prevMtime
            var nextSize = prevSize
            var nextUpgradesMtime = prevUpgradesMtime
            var nextUpgradesSize = prevUpgradesSize
            var nextShards = prevShards
            var nextCursors = prevCursors
            var nextUpgrades = prevUpgrades

            let upgradesURL = spool.appendingPathComponent("pending_upgrades.json")
            let hasSplitUpgrades = FileManager.default.fileExists(atPath: upgradesURL.path)

            let stateURL = spool.appendingPathComponent("state.json")
            if let vals = try? stateURL.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]) {
                let mtime = vals.contentModificationDate
                let size = Int64(vals.fileSize ?? 0)
                if mtime != prevMtime || size != prevSize {
                    if let data = try? Data(contentsOf: stateURL),
                       let state = try? JSONDecoder().decode(CollectorStateFile.self, from: data)
                    {
                        nextMtime = mtime
                        nextSize = size
                        nextShards = state.shard_stamps?.count ?? 0
                        nextCursors = state.cursors?.count ?? 0
                        if !hasSplitUpgrades {
                            nextUpgrades = state.pending_upgrades ?? []
                        }
                    }
                }
            }

            if hasSplitUpgrades,
               let vals = try? upgradesURL.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey])
            {
                let mtime = vals.contentModificationDate
                let size = Int64(vals.fileSize ?? 0)
                if mtime != prevUpgradesMtime || size != prevUpgradesSize {
                    if let data = try? Data(contentsOf: upgradesURL),
                       let list = try? JSONDecoder().decode([PendingUpgradeItem].self, from: data)
                    {
                        nextUpgradesMtime = mtime
                        nextUpgradesSize = size
                        nextUpgrades = list
                    }
                }
            }

            snap.shardStampCount = nextShards
            snap.cursorCount = nextCursors
            snap.pendingUpgrades = nextUpgrades

            let finalSnap = snap
            let finalMtime = nextMtime
            let finalSize = nextSize
            let finalUpgradesMtime = nextUpgradesMtime
            let finalUpgradesSize = nextUpgradesSize
            let finalShards = nextShards
            let finalCursors = nextCursors
            let finalUpgrades = nextUpgrades
            Task { @MainActor [weak self] in
                guard let self else { return }
                self.cachedStateMtime = finalMtime
                self.cachedStateSize = finalSize
                self.cachedUpgradesMtime = finalUpgradesMtime
                self.cachedUpgradesSize = finalUpgradesSize
                self.cachedShardStampCount = finalShards
                self.cachedCursorCount = finalCursors
                self.cachedPendingUpgrades = finalUpgrades
                self.queue = finalSnap
            }
        }
    }

    // MARK: - Manual Sync & Doctor

    func triggerSyncNow(trigger: SyncTrigger = .manual) {
        guard !isSyncing else { return }
        Task {
            await performSync(trigger: trigger)
        }
    }

    func runDoctor() {
        guard !isRunningDoctor else { return }
        refreshPermissions()
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !wechatDir.isEmpty, !wxid.isEmpty else {
            doctorError = "请先在「设置 › 数据源」填写微信账号目录和 WXID"
            appendLog("自检取消：\(doctorError ?? "")", level: .warn, module: "doctor")
            return
        }
        isRunningDoctor = true
        doctorError = nil
        let started = Date()
        let bin = wxDbBinaryPath
        let args = [
            "wechat", "doctor",
            "--wechat-dir", wechatDir,
            "--account", config.account,
            "--wxid", wxid,
        ]
        appendLog("开始只读自检：数据库解密、图片密钥与尾字节检测", level: .info, module: "doctor")
        Task {
            let rpcResp = await sendWatchRpc(cmd: "doctor", as: DoctorReport.self)
            var decodedReport: DoctorReport?
            var errorMessage: String?
            if let rpcResp {
                if rpcResp.ok, let rep = rpcResp.data {
                    decodedReport = rep
                } else {
                    errorMessage = rpcResp.error ?? "unknown"
                }
            } else {
                let result = await Self.runSubprocess(executable: bin, arguments: args)
                if result.exitCode == 0,
                   let data = result.stdout.data(using: .utf8),
                   let rep = try? JSONDecoder().decode(DoctorReport.self, from: data)
                {
                    decodedReport = rep
                } else {
                    let msg = result.stderr.isEmpty ? result.stdout : result.stderr
                    errorMessage = msg.trimmingCharacters(in: .whitespacesAndNewlines)
                }
            }

            let elapsed = Date().timeIntervalSince(started)
            isRunningDoctor = false
            lastDoctorDate = Date()
            lastDoctorDuration = elapsed
            refreshPermissions()
            if let rep = decodedReport {
                doctorReport = rep
                if rep.errors.isEmpty && rep.shards_decrypted == rep.shards_found {
                    appendLog("自检通过：解密 \(rep.shards_decrypted)/\(rep.shards_found) 个数据库，V2 密钥=\(rep.v2_key_detected ? "已发现" : "未发现")", level: .info, module: "doctor")
                } else {
                    for err in rep.errors {
                        appendLog(err, level: .error, module: "doctor")
                    }
                    if rep.errors.isEmpty {
                        appendLog("SQLCipher 解密 \(rep.shards_decrypted)/\(rep.shards_found) 通过", level: .error, module: "doctor")
                    }
                }
            } else {
                doctorError = errorMessage ?? "unknown"
                appendLog("自检失败：\(doctorError ?? "unknown")", level: .error, module: "doctor")
            }
        }
    }

    func clearLogs() {
        logEntries.removeAll()
        liveLog = ""
    }

    func copyLogsToPasteboard(onlyErrors: Bool) {
        let items = onlyErrors ? logEntries.filter { $0.level == .error } : logEntries
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss.SSS"
        let text = items.map { entry in
            "\(fmt.string(from: entry.timestamp)) \(entry.level.rawValue.padding(toLength: 5, withPad: " ", startingAt: 0)) \(entry.module) \(entry.message)"
        }.joined(separator: "\n")
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }

    private func performSync(trigger: SyncTrigger) async {
        refreshPermissions()
        guard hasFullDiskAccess else {
            let msg = "缺少 macOS 完全磁盘访问权限，请先在系统设置中勾选 WxDbSync"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !serverURL.isEmpty, !wechatDir.isEmpty, !wxid.isEmpty else {
            let msg = "请先在「设置」中填写归档服务器地址、微信账号目录和 WXID"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }

        // Cancel any pending fallback sleep while a sync is actively executing.
        scheduledSyncTask?.cancel()
        scheduledSyncTask = nil
        if nextSyncDate != nil {
            nextSyncDate = nil
        }

        isSyncing = true
        activeSyncTrigger = trigger
        activeSyncStartedAt = Date()
        phase = .syncing
        let started = activeSyncStartedAt ?? Date()
        appendLog("\(trigger.rawValue)同步开始", level: .info, module: "sync")

        var syncSucceeded = false
        var parsedReport: SyncReport?
        var errSummary = ""

        if let rpcResp = await sendWatchRpc(cmd: "sync_now", as: SyncReport.self) {
            if rpcResp.ok {
                syncSucceeded = true
                parsedReport = rpcResp.data
            } else {
                errSummary = (rpcResp.error ?? "实时守护进程同步失败")
                    .trimmingCharacters(in: .whitespacesAndNewlines)
            }
        } else {
            let bin = wxDbBinaryPath
            let args = [
                "wechat", "sync",
                "--wechat-dir", wechatDir,
                "--account", config.account,
                "--wxid", wxid,
                "--spool", config.spoolDir,
                "--server", serverURL,
            ]
            var extraEnv: [String: String] = [:]
            let tok = apiToken.trimmingCharacters(in: .whitespacesAndNewlines)
            if !tok.isEmpty {
                extraEnv["WX_DB_SYNC_TOKEN"] = tok
            }

            let res = await Self.runSubprocess(executable: bin, arguments: args, extraEnv: extraEnv)
            let trimmedErr = res.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmedErr.isEmpty && res.exitCode == 0 {
                appendLog(trimmedErr, level: .warn, module: "sync")
            }
            if res.exitCode == 0 {
                syncSucceeded = true
                parsedReport = Self.parseLastSyncReport(from: res.stdout)
            } else {
                let errText = (res.stderr.isEmpty ? res.stdout : res.stderr)
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                errSummary = errText.isEmpty ? "退出码 \(res.exitCode)" : errText
            }
        }

        let elapsed = Date().timeIntervalSince(started)
        isSyncing = false
        activeSyncStartedAt = nil
        let finishedAt = Date()
        lastSyncDate = finishedAt
        refreshQueue()

        if syncSucceeded {
            let parsed = parsedReport
            let recCount = parsed?.collected.records_extracted ?? 0
            let blobCount = parsed?.collected.blobs_staged ?? 0
            let batches = parsed?.batches_delivered ?? 0
            let isNoChange = batches == 0 && recCount == 0 && blobCount == 0
            let summary: String
            if isNoChange {
                summary = "无新增变更"
            } else if blobCount > 0 {
                summary = "提取 \(Self.formatDecimal(recCount)) 条 · 媒体 \(Self.formatDecimal(blobCount)) · 送达 \(Self.formatDecimal(batches)) 批"
            } else {
                summary = "提取 \(Self.formatDecimal(recCount)) 条 · 送达 \(Self.formatDecimal(batches)) 批"
            }
            phase = .succeeded
            lastSuccessfulPushDate = finishedAt
            offlineSince = nil
            appendLog("\(trigger.rawValue)同步完成：\(summary)（\(String(format: "%.1f s", elapsed))）", level: .info, module: "sync")
            history.insert(
                SyncHistoryEntry(
                    timestamp: finishedAt,
                    trigger: trigger,
                    durationSeconds: elapsed,
                    recordsExtracted: recCount,
                    blobsStaged: blobCount,
                    batchesDelivered: batches,
                    success: true,
                    summary: summary,
                    isNoChange: isNoChange
                ),
                at: 0
            )
            if history.count > 30 { history.removeLast() }
            await refreshRemoteStatus()
        } else {
            let shortErr = errSummary.isEmpty ? "同步失败" : String(errSummary.prefix(240))
            phase = .failed(shortErr)
            lastRemoteErrorDate = finishedAt
            if shortErr.contains("401") || shortErr.localizedCaseInsensitiveContains("unauthorized") {
                remoteHTTPStatus = 401
            } else if shortErr.contains("503") {
                remoteHTTPStatus = 503
            } else if offlineSince == nil {
                offlineSince = finishedAt
            }
            appendLog("同步失败：\(shortErr)", level: .error, module: "push")
            history.insert(
                SyncHistoryEntry(
                    timestamp: finishedAt,
                    trigger: trigger,
                    durationSeconds: elapsed,
                    recordsExtracted: 0,
                    blobsStaged: 0,
                    batchesDelivered: 0,
                    success: false,
                    summary: shortErr,
                    isNoChange: false
                ),
                at: 0
            )
            if history.count > 30 { history.removeLast() }
            await refreshRemoteStatus()
        }
        scheduleNextSync()
    }

    /// Schedules a single sleep directly to `nextSyncDate` instead of a 1-second polling loop,
    /// allowing macOS App Nap to engage cleanly. Skipped when `wechat watch` is active and
    /// handling periodic catch-up sync in-process.
    private func scheduleNextSync() {
        scheduledSyncTask?.cancel()
        scheduledSyncTask = nil
        guard !isTerminating, config.autoSyncEnabled, !realtimeRunning, !isSyncing else {
            if nextSyncDate != nil {
                nextSyncDate = nil
            }
            return
        }
        let interval = max(30, config.syncIntervalSeconds)
        let target = Date().addingTimeInterval(TimeInterval(interval))
        nextSyncDate = target
        scheduledSyncTask = Task { [weak self] in
            let delay = max(0, target.timeIntervalSinceNow)
            if delay > 0 {
                try? await Task.sleep(for: .seconds(delay))
            }
            guard let self, !Task.isCancelled, !self.isTerminating else { return }
            self.scheduledSyncTask = nil
            if self.nextSyncDate != nil {
                self.nextSyncDate = nil
            }
            guard self.config.autoSyncEnabled, !self.realtimeRunning else { return }
            if !self.isSyncing {
                await self.performSync(trigger: .scheduled)
            } else {
                self.scheduleNextSync()
            }
        }
    }

    private func appendLog(_ message: String, level: LogLevel = .info, module: String = "app") {
        let now = Date()
        logEntries.insert(
            LogEntry(timestamp: now, level: level, module: module, message: message),
            at: 0
        )
        if logEntries.count > 500 {
            logEntries.removeLast(logEntries.count - 500)
        }
        let line = "[\(Self.logDateFormatter.string(from: now))] \(message)\n"
        liveLog.append(line)
        if liveLog.count > 32_000 {
            liveLog = String(liveLog.suffix(24_000))
        }
    }

    private static func formatDecimal(_ n: Int) -> String {
        NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
    }

    private static func detectWeChatVersion() -> String? {
        let candidates = [
            "/Applications/WeChat.app/Contents/Info.plist",
            "\(FileManager.default.homeDirectoryForCurrentUser.path)/Applications/WeChat.app/Contents/Info.plist",
        ]
        for path in candidates {
            if let dict = NSDictionary(contentsOfFile: path),
               let version = dict["CFBundleShortVersionString"] as? String,
               !version.isEmpty
            {
                return version
            }
        }
        return nil
    }

    private static var guiLaunchAgentURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/LaunchAgents/com.wx-db.gui.plist")
    }

    private static func isLoginItemInstalled() -> Bool {
        let status = SMAppService.mainApp.status
        return status == .enabled || status == .requiresApproval
    }

    private static func runSimple(_ path: String, _ args: [String]) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try? p.run()
        p.waitUntilExit()
    }

    private static func parseLastSyncReport(from stdout: String) -> SyncReport? {
        // `wx-db wechat sync` may print remote ingest JSON objects before the final SyncReport JSON.
        let dec = JSONDecoder()
        if let data = stdout.data(using: .utf8),
           let direct = try? dec.decode(SyncReport.self, from: data)
        {
            return direct
        }
        // Scan from the last opening brace of a top-level `{` line.
        let lines = stdout.components(separatedBy: "\n")
        for idx in stride(from: lines.count - 1, through: 0, by: -1) {
            if lines[idx].trimmingCharacters(in: .whitespaces) == "{" {
                let tail = lines[idx...].joined(separator: "\n")
                if let data = tail.data(using: .utf8),
                   let rep = try? dec.decode(SyncReport.self, from: data)
                {
                    return rep
                }
            }
        }
        return nil
    }

    private struct SubprocessResult: Sendable {
        let exitCode: Int32
        let stdout: String
        let stderr: String
    }

    private static func runSubprocess(
        executable: String,
        arguments: [String],
        extraEnv: [String: String] = [:]
    ) async -> SubprocessResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: executable)
                proc.arguments = arguments
                var env = ProcessInfo.processInfo.environment
                env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
                for (k, v) in extraEnv {
                    env[k] = v
                }
                proc.environment = env

                let outPipe = Pipe()
                let errPipe = Pipe()
                proc.standardOutput = outPipe
                proc.standardError = errPipe

                do {
                    try proc.run()
                } catch {
                    continuation.resume(
                        returning: SubprocessResult(
                            exitCode: -1,
                            stdout: "",
                            stderr: "无法启动 \(executable): \(error.localizedDescription)"
                        )
                    )
                    return
                }

                // Concurrently drain stdout and stderr so large output on either pipe never deadlocks.
                let group = DispatchGroup()
                let errBox = LockedDataBuffer()
                group.enter()
                DispatchQueue.global(qos: .utility).async {
                    errBox.set(errPipe.fileHandleForReading.readDataToEndOfFile())
                    group.leave()
                }
                let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
                group.wait()
                proc.waitUntilExit()

                continuation.resume(
                    returning: SubprocessResult(
                        exitCode: proc.terminationStatus,
                        stdout: String(data: outData, encoding: .utf8) ?? "",
                        stderr: String(data: errBox.snapshot(), encoding: .utf8) ?? ""
                    )
                )
            }
        }
    }
}

private final class LockedDataBuffer: @unchecked Sendable {
    private let lock = NSLock()
    private let maxBytes: Int?
    private var storage = Data()

    init(maxBytes: Int? = nil) {
        self.maxBytes = maxBytes
    }

    func append(_ chunk: Data) {
        lock.lock()
        defer { lock.unlock() }
        storage.append(chunk)
        if let maxBytes, storage.count > maxBytes {
            storage.removeFirst(storage.count - maxBytes)
        }
    }

    func set(_ data: Data) {
        lock.lock()
        defer { lock.unlock() }
        storage = data
    }

    func snapshot() -> Data {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }
}
