import AppKit
import Foundation
import Observation

@MainActor
@Observable
final class SyncManager {
    var config: AppConfig
    var apiToken: String
    var remoteStatus: RemoteStatus?
    var remoteLatencyMs: Int?
    var remoteError: String?
    var isTestingAPI: Bool = false

    var queue: SpoolQueueSnapshot = SpoolQueueSnapshot()
    var phase: SyncPhase = .idle
    var isSyncing: Bool = false
    var lastSyncDate: Date?
    var secondsUntilNextSync: Int = 180

    var hasFullDiskAccess: Bool = false
    var loginItemEnabled: Bool = false
    var doctorReport: DoctorReport?
    var doctorError: String?
    var isRunningDoctor: Bool = false

    var liveLog: String = ""
    var history: [SyncHistoryEntry] = []

    // Real-time WAL + memory-first spool watcher state
    var realtimeRunning: Bool = false
    var realtimeMessageShards: Int = 0
    var realtimeMediaShards: Int = 0
    var realtimePendingMedia: Int = 0
    var realtimePendingVoices: Int = 0
    var realtimeSpool: MemorySpoolStatus?
    var realtimeError: String?

    private var tickerTask: Task<Void, Never>?
    private var watchProcess: Process?
    private var watchRestartTask: Task<Void, Never>?
    private var isTerminating: Bool = false
    private var lastStatusRefreshDate: Date = .distantPast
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

    init() {
        let cfg = AppConfig.load()
        self.config = cfg
        self.apiToken = KeychainStore.loadToken()
        self.secondsUntilNextSync = max(30, cfg.syncIntervalSeconds)
        self.loginItemEnabled = Self.isLaunchAgentInstalled()

        refreshPermissions()
        refreshQueue()
        startTicker()

        NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.isTerminating = true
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
                self.appendLog("检测到系统从休眠唤醒，5 秒后执行补同步")
                Task { [weak self] in
                    try? await Task.sleep(for: .seconds(5))
                    guard let self, !self.isTerminating else { return }
                    if self.config.realtimeEnabled && !self.realtimeRunning {
                        self.startRealtimeWatcher()
                    }
                    if self.config.autoSyncEnabled && !self.isSyncing {
                        self.secondsUntilNextSync = max(30, self.config.syncIntervalSeconds)
                        await self.performSync()
                    }
                }
            }
        }

        Task {
            await refreshRemoteStatus()
            if self.config.realtimeEnabled && self.hasFullDiskAccess {
                // Run one catch-up sync on startup so offline/sleep gaps are closed,
                // then keep real-time WAL watcher running continuously.
                self.startRealtimeWatcher()
                await self.performSync()
            }
        }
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

    func saveConfiguration() {
        config.save()
        KeychainStore.saveToken(apiToken)
        secondsUntilNextSync = max(30, config.syncIntervalSeconds)
        refreshPermissions()
        refreshQueue()
        appendLog("已保存配置并更新钥匙串 Token")
        if config.realtimeEnabled {
            restartRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
    }

    func toggleRealtime(_ enabled: Bool) {
        config.realtimeEnabled = enabled
        config.save()
        if enabled {
            startRealtimeWatcher()
        } else {
            stopRealtimeWatcher(waitForExit: false)
        }
    }

    func restartRealtimeWatcher() {
        stopRealtimeWatcher(waitForExit: false)
        startRealtimeWatcher()
    }

    func startRealtimeWatcher() {
        watchRestartTask?.cancel()
        watchRestartTask = nil
        guard !isTerminating, config.realtimeEnabled else { return }
        if let existing = watchProcess, existing.isRunning {
            return
        }
        refreshPermissions()
        guard hasFullDiskAccess else {
            realtimeError = "缺少完全磁盘访问权限，实时监听未启动"
            return
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !serverURL.isEmpty, !wechatDir.isEmpty, !wxid.isEmpty else {
            realtimeError = "配置不完整，实时监听未启动"
            return
        }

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
        ]
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        let tok = apiToken.trimmingCharacters(in: .whitespacesAndNewlines)
        if !tok.isEmpty {
            env["WX_DB_SYNC_TOKEN"] = tok
        }
        proc.environment = env

        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe

        do {
            try proc.run()
        } catch {
            realtimeError = "启动实时监听失败：\(error.localizedDescription)"
            appendLog(realtimeError ?? "")
            return
        }

        watchProcess = proc
        realtimeRunning = true
        realtimeError = nil
        appendLog("已启动实时 WAL + 内存 Spool 监听（上限 \(config.maxMemorySpoolMiB) MiB，断网 \(config.spillAfterSeconds)s 落盘）")

        // Concurrently drain stderr so pipe buffer saturation (16–64 KiB) can never deadlock watch.
        let errGroup = DispatchGroup()
        let errLock = NSLock()
        var errTail = Data()
        let maxErrTailBytes = 32 * 1024
        errGroup.enter()
        DispatchQueue.global(qos: .utility).async { [weak self] in
            defer { errGroup.leave() }
            let errHandle = errPipe.fileHandleForReading
            var lineBuf = Data()
            while true {
                let chunk = errHandle.availableData
                if chunk.isEmpty { break }
                errLock.lock()
                errTail.append(chunk)
                if errTail.count > maxErrTailBytes {
                    errTail.removeFirst(errTail.count - maxErrTailBytes)
                }
                errLock.unlock()

                lineBuf.append(chunk)
                while let nl = lineBuf.firstIndex(of: 0x0A) {
                    let lineData = lineBuf.subdata(in: 0 ..< nl)
                    lineBuf.removeSubrange(0 ... nl)
                    if let line = String(data: lineData, encoding: .utf8)?
                        .trimmingCharacters(in: .whitespacesAndNewlines),
                       !line.isEmpty
                    {
                        Task { @MainActor [weak self] in
                            self?.appendLog("[watch stderr] \(line)")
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
                    self?.appendLog("[watch stderr] \(line)")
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
                    if let status = try? dec.decode(WatchStatusLine.self, from: lineData) {
                        Task { @MainActor [weak self] in
                            self?.handleWatchStatus(status)
                        }
                    }
                }
            }
            errGroup.wait()
            errLock.lock()
            let errData = errTail
            errLock.unlock()
            let errStr = String(data: errData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            proc.waitUntilExit()
            let code = proc.terminationStatus
            Task { @MainActor [weak self] in
                guard let self else { return }
                if self.watchProcess === proc {
                    self.watchProcess = nil
                }
                self.realtimeRunning = false
                if !self.isTerminating && self.config.realtimeEnabled {
                    self.realtimeError = errStr.isEmpty ? "实时监听退出（码 \(code)），5 秒后自动重启" : errStr
                    self.appendLog("实时监听意外退出（码 \(code)），5 秒后重试")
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
            realtimeRunning = false
            return
        }
        watchProcess = nil
        realtimeRunning = false
        if proc.isRunning {
            proc.terminate() // Sends SIGTERM so MemorySpool spills safely to disk.
            if waitForExit {
                let deadline = Date().addingTimeInterval(4.0)
                while proc.isRunning && Date() < deadline {
                    Thread.sleep(forTimeInterval: 0.05)
                }
            }
        }
        appendLog("已停止实时 WAL 监听")
    }

    private func handleWatchStatus(_ st: WatchStatusLine) {
        realtimeMessageShards = st.message_shards
        realtimeMediaShards = st.media_shards
        realtimePendingMedia = st.pending_media
        realtimePendingVoices = st.pending_voices
        realtimeSpool = st.spool
        realtimeError = st.spool.last_error

        if st.type == "flush", let fl = st.flush {
            if let err = fl.error {
                let spillNote = fl.spilled_to_disk ? "（已自动溢写本地 Spool 保底）" : ""
                appendLog("[实时] 推送失败：\(err)\(spillNote)")
                if fl.spilled_to_disk {
                    refreshQueue()
                }
            } else if fl.mem_records_delivered > 0 || fl.disk_batches_delivered > 0 {
                lastSyncDate = Date()
                let summary = "实时直推：\(fl.mem_records_delivered) 条记录，\(fl.mem_blobs_delivered) 个媒体"
                    + (fl.disk_batches_delivered > 0 ? "，补传硬盘 \(fl.disk_batches_delivered) 批" : "")
                appendLog("[实时] \(summary)")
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
            appendLog("[实时] 就绪：监听 \(st.message_shards) 个消息分片、\(st.media_shards) 个语音分片")
        }
    }

    func refreshPermissions() {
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

    func openWebArchive() {
        let raw = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        if let url = URL(string: raw) {
            NSWorkspace.shared.open(url)
        }
    }

    func toggleLoginItem(_ enabled: Bool) {
        let plistURL = Self.guiLaunchAgentURL
        let uid = getuid()
        if enabled {
            let appPath = Bundle.main.bundlePath
            let plistObj: [String: Any] = [
                "Label": "com.wx-db.gui",
                "ProgramArguments": ["/usr/bin/open", "-a", appPath],
                "RunAtLoad": true,
            ]
            try? FileManager.default.createDirectory(
                at: plistURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            if let plistData = try? PropertyListSerialization.data(
                fromPropertyList: plistObj,
                format: .xml,
                options: 0
            ) {
                try? plistData.write(to: plistURL, options: .atomic)
            }
            Self.runSimple("/bin/launchctl", ["bootout", "gui/\(uid)/com.wx-db.gui"])
            Self.runSimple("/bin/launchctl", ["bootstrap", "gui/\(uid)", plistURL.path])
            // Disable the old headless CLI launchd job so only one sync scheduler runs.
            Self.runSimple("/bin/launchctl", ["bootout", "gui/\(uid)/com.wx-db.sync"])
            loginItemEnabled = true
            appendLog("已启用 WxDbSync 登录自启动")
        } else {
            Self.runSimple("/bin/launchctl", ["bootout", "gui/\(uid)/com.wx-db.gui"])
            try? FileManager.default.removeItem(at: plistURL)
            loginItemEnabled = false
            appendLog("已关闭 WxDbSync 登录自启动")
        }
    }

    func refreshRemoteStatus() async {
        let base = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines).trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: "\(base)/api/sync/status") else {
            remoteError = "无效的服务器地址"
            return
        }
        isTestingAPI = true
        defer { isTestingAPI = false }

        var req = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 10)
        let tok = apiToken.trimmingCharacters(in: .whitespacesAndNewlines)
        if !tok.isEmpty {
            req.setValue("Bearer \(tok)", forHTTPHeaderField: "Authorization")
        }

        let start = Date()
        do {
            let (data, resp) = try await URLSession.shared.data(for: req)
            let elapsed = Int(Date().timeIntervalSince(start) * 1000)
            guard let http = resp as? HTTPURLResponse else {
                remoteError = "非 HTTP 响应"
                return
            }
            if http.statusCode == 503 {
                remoteError = "503 同步接口未启用：请在服务端设置 WX_DB_SYNC_TOKEN"
                remoteLatencyMs = elapsed
                return
            }
            if http.statusCode == 401 {
                remoteError = "401 未授权：请填写有效的 Sync Token"
                remoteLatencyMs = elapsed
                return
            }
            guard (200 ..< 300).contains(http.statusCode) else {
                remoteError = "服务端返回 HTTP \(http.statusCode)"
                remoteLatencyMs = elapsed
                return
            }
            let decoded = try JSONDecoder().decode(RemoteStatus.self, from: data)
            remoteStatus = decoded
            remoteLatencyMs = elapsed
            remoteError = nil
        } catch {
            remoteError = error.localizedDescription
        }
    }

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
                    .filter { $0.pathExtension == "jsonl" }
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

    func triggerSyncNow() {
        guard !isSyncing else { return }
        Task {
            await performSync()
        }
    }

    func runDoctor() {
        guard !isRunningDoctor else { return }
        refreshPermissions()
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !wechatDir.isEmpty, !wxid.isEmpty else {
            doctorError = "请先在「配置」页填写微信账号目录和 WXID"
            appendLog("诊断取消：\(doctorError ?? "")")
            return
        }
        isRunningDoctor = true
        doctorError = nil
        let bin = wxDbBinaryPath
        let args = [
            "wechat", "doctor",
            "--wechat-dir", wechatDir,
            "--account", config.account,
            "--wxid", wxid,
        ]
        appendLog("运行诊断：wx-db wechat doctor")
        Task {
            let result = await Self.runSubprocess(executable: bin, arguments: args)
            isRunningDoctor = false
            refreshPermissions()
            if result.exitCode == 0,
               let data = result.stdout.data(using: .utf8),
               let rep = try? JSONDecoder().decode(DoctorReport.self, from: data)
            {
                doctorReport = rep
                appendLog("诊断通过：解密 \(rep.shards_decrypted)/\(rep.shards_found) 个分片，V2 密钥=\(rep.v2_key_detected)")
            } else {
                let msg = result.stderr.isEmpty ? result.stdout : result.stderr
                doctorError = msg.trimmingCharacters(in: .whitespacesAndNewlines)
                appendLog("诊断失败：\(doctorError ?? "unknown")")
            }
        }
    }

    private func performSync() async {
        refreshPermissions()
        guard hasFullDiskAccess else {
            let msg = "缺少 macOS 完全磁盘访问权限，请先在系统设置中勾选 WxDbSync"
            phase = .failed(msg)
            appendLog(msg)
            return
        }
        let serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !serverURL.isEmpty, !wechatDir.isEmpty, !wxid.isEmpty else {
            let msg = "请先在「配置」页填写同步服务器地址、微信账号目录和 WXID"
            phase = .failed(msg)
            appendLog(msg)
            return
        }

        isSyncing = true
        phase = .syncing
        secondsUntilNextSync = max(30, config.syncIntervalSeconds)
        let started = Date()
        appendLog("开始 HTTPS 增量同步 -> \(serverURL)")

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
        let elapsed = Date().timeIntervalSince(started)
        isSyncing = false
        lastSyncDate = Date()
        refreshQueue()

        if !res.stderr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            appendLog("[stderr] \(res.stderr.trimmingCharacters(in: .whitespacesAndNewlines))")
        }

        if res.exitCode == 0 {
            let parsed = Self.parseLastSyncReport(from: res.stdout)
            let recCount = parsed?.collected.records_extracted ?? 0
            let blobCount = parsed?.collected.blobs_staged ?? 0
            let batches = parsed?.batches_delivered ?? 0
            let summary = batches > 0
                ? "同步完成：提取 \(recCount) 条，媒体 \(blobCount) 个，送达 \(batches) 批"
                : "无新增变更（快速跳过）"
            phase = .succeeded
            appendLog("\(summary)（耗时 \(String(format: "%.1fs", elapsed))）")
            history.insert(
                SyncHistoryEntry(
                    timestamp: Date(),
                    durationSeconds: elapsed,
                    recordsExtracted: recCount,
                    blobsStaged: blobCount,
                    batchesDelivered: batches,
                    success: true,
                    summary: summary
                ),
                at: 0
            )
            if history.count > 30 { history.removeLast() }
            await refreshRemoteStatus()
        } else {
            let errText = (res.stderr.isEmpty ? res.stdout : res.stderr)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let shortErr = errText.isEmpty ? "退出码 \(res.exitCode)" : String(errText.prefix(240))
            phase = .failed(shortErr)
            appendLog("同步失败：\(shortErr)")
            history.insert(
                SyncHistoryEntry(
                    timestamp: Date(),
                    durationSeconds: elapsed,
                    recordsExtracted: 0,
                    blobsStaged: 0,
                    batchesDelivered: 0,
                    success: false,
                    summary: shortErr
                ),
                at: 0
            )
            if history.count > 30 { history.removeLast() }
        }
    }

    private func startTicker() {
        tickerTask?.cancel()
        tickerTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard let self else { break }
                if self.config.autoSyncEnabled && !self.isSyncing {
                    if self.secondsUntilNextSync > 1 {
                        self.secondsUntilNextSync -= 1
                    } else {
                        self.secondsUntilNextSync = max(30, self.config.syncIntervalSeconds)
                        await self.performSync()
                    }
                }
            }
        }
    }

    private func appendLog(_ message: String) {
        let line = "[\(Self.logDateFormatter.string(from: Date()))] \(message)\n"
        liveLog.append(line)
        if liveLog.count > 32_000 {
            liveLog = String(liveLog.suffix(24_000))
        }
    }

    private static var guiLaunchAgentURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/LaunchAgents/com.wx-db.gui.plist")
    }

    private static func isLaunchAgentInstalled() -> Bool {
        FileManager.default.fileExists(atPath: guiLaunchAgentURL.path)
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
                var errData = Data()
                group.enter()
                DispatchQueue.global(qos: .utility).async {
                    errData = errPipe.fileHandleForReading.readDataToEndOfFile()
                    group.leave()
                }
                let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
                group.wait()
                proc.waitUntilExit()

                continuation.resume(
                    returning: SubprocessResult(
                        exitCode: proc.terminationStatus,
                        stdout: String(data: outData, encoding: .utf8) ?? "",
                        stderr: String(data: errData, encoding: .utf8) ?? ""
                    )
                )
            }
        }
    }
}
