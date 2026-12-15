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

    private var tickerTask: Task<Void, Never>?

    init() {
        let cfg = AppConfig.load()
        self.config = cfg
        self.apiToken = KeychainStore.loadToken()
        self.secondsUntilNextSync = max(30, cfg.syncIntervalSeconds)
        self.loginItemEnabled = Self.isLaunchAgentInstalled()

        refreshPermissions()
        refreshQueue()
        startTicker()

        Task {
            await refreshRemoteStatus()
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
            let plist = """
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0">
            <dict>
              <key>Label</key>
              <string>com.wx-db.gui</string>
              <key>ProgramArguments</key>
              <array>
                <string>/usr/bin/open</string>
                <string>-a</string>
                <string>\(appPath)</string>
              </array>
              <key>RunAtLoad</key>
              <true/>
            </dict>
            </plist>
            """
            try? FileManager.default.createDirectory(
                at: plistURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try? plist.write(to: plistURL, atomically: true, encoding: .utf8)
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
        guard let url = URL(string: "\(base)/api/status") else {
            remoteError = "无效的 API 地址"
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
            if http.statusCode == 401 {
                remoteError = "401 未授权：请填写有效的 API Token"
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
        let spool = URL(fileURLWithPath: config.spoolDir, isDirectory: true)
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

        let stateURL = spool.appendingPathComponent("state.json")
        if let data = try? Data(contentsOf: stateURL),
           let state = try? JSONDecoder().decode(CollectorStateFile.self, from: data)
        {
            snap.shardStampCount = state.shard_stamps?.count ?? 0
            snap.cursorCount = state.cursors?.count ?? 0
            snap.pendingUpgrades = state.pending_upgrades ?? []
        }

        queue = snap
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
        let sshHost = config.sshHost.trimmingCharacters(in: .whitespacesAndNewlines)
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !sshHost.isEmpty, !wechatDir.isEmpty, !wxid.isEmpty else {
            let msg = "请先在「配置」页填写 SSH 主机别名、微信账号目录和 WXID"
            phase = .failed(msg)
            appendLog(msg)
            return
        }

        isSyncing = true
        phase = .syncing
        secondsUntilNextSync = max(30, config.syncIntervalSeconds)
        let started = Date()
        appendLog("开始增量同步 -> \(sshHost):\(config.remoteRoot)")

        let bin = wxDbBinaryPath
        let args = [
            "wechat", "sync",
            "--wechat-dir", wechatDir,
            "--account", config.account,
            "--wxid", wxid,
            "--spool", config.spoolDir,
            "--ssh-host", sshHost,
            "--remote-root", config.remoteRoot,
            "--remote-bin", config.remoteBin,
        ]

        let res = await Self.runSubprocess(executable: bin, arguments: args)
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
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss"
        let line = "[\(fmt.string(from: Date()))] \(message)\n"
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

    private static func runSubprocess(executable: String, arguments: [String]) async -> SubprocessResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: executable)
                proc.arguments = arguments
                var env = ProcessInfo.processInfo.environment
                env["PATH"] = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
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

                let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
                let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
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
