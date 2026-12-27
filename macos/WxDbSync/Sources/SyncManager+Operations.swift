import AppKit
import Foundation

extension SyncManager {
    func triggerSyncOrRetry() {
        guard !appStatus.isSyncing, !isRetryingSync, !appStatus.isSetup else { return }
        if appStatus.isOffline || appStatus.isServerRejected {
            isRetryingSync = true
            retryFailedBanner = false
            Task { [weak self] in
                guard let self else { return }
                let result = await self.testConnection(baseURL: self.config.apiBaseURL, token: self.apiToken)
                self.applyRemoteStatusResult(result)
                self.isRetryingSync = false
                if result.succeeded {
                    self.clearStaleRealtimeErrors()
                    let kind: SyncKind = self.remainingBatchCount > 0 ? .backfill : .recovery
                    await self.performSync(trigger: kind)
                } else {
                    let msg: String
                    if result.httpStatus == 401 {
                        msg = "重试失败：401 Unauthorized"
                    } else if result.httpStatus == 503 {
                        msg = "重试失败：503 Service Unavailable"
                    } else {
                        msg = "重试失败：连接超时"
                    }
                    self.appendLog(msg, level: .error, module: "push")
                    self.retryFailedBanner = true
                    self.retryBannerTask?.cancel()
                    self.retryBannerTask = Task { [weak self] in
                        try? await Task.sleep(for: .seconds(5))
                        guard !Task.isCancelled else { return }
                        self?.retryFailedBanner = false
                    }
                }
            }
            return
        }
        triggerSyncNow(trigger: .manual)
    }

    func triggerSyncNow(trigger: SyncKind = .manual) {
        guard !isSyncing, watcherBackfillProgress == nil else { return }
        Task { await performSync(trigger: trigger) }
    }

    func runDoctor() {
        guard !isRunningDoctor else { return }
        refreshPermissions()
        let wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        let wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !wechatDir.isEmpty, !wxid.isEmpty else {
            doctorError = "请先在「设置 › 数据源」选择微信账号"
            appendLog("自检取消：\(doctorError ?? "")", level: .warn, module: "doctor")
            return
        }
        isRunningDoctor = true
        doctorRunningStep = 0
        doctorError = nil
        let account = config.account
        let keyHex = resolveWeChatKeyHex(for: account)
        let watcher = activeWatcher
        let backendRef = backend
        appendLog("开始只读自检：数据库解密、图片密钥与尾字节检测", level: .info, module: "doctor")
        Task {
            let progressTask = Task {
                for step in 0 ..< 4 {
                    doctorRunningStep = step
                    try? await Task.sleep(for: .milliseconds(250))
                    if Task.isCancelled { return }
                }
            }
            var decodedReport: DoctorReport?
            var errorMessage: String?
            do {
                if let watcher {
                    decodedReport = try await watcher.doctor()
                } else {
                    decodedReport = try await backendRef.runDoctor(
                        wechatDir: wechatDir,
                        wxid: wxid,
                        account: account,
                        keyHex: keyHex
                    )
                }
            } catch {
                errorMessage = error.localizedDescription
            }

            progressTask.cancel()
            doctorRunningStep = nil
            isRunningDoctor = false
            lastDoctorDate = Date()
            refreshPermissions()
            if let rep = decodedReport {
                doctorReport = rep
                if rep.errors.isEmpty && rep.shards_decrypted == rep.shards_found && rep.v2_key_detected && rep.hasValidXorTailKey {
                    appendLog("自检通过：\(rep.shards_decrypted) 个数据库，图片密钥与尾字节正常", level: .info, module: "doctor")
                } else {
                    for err in rep.errors {
                        appendLog(err, level: .error, module: "doctor")
                    }
                    if rep.shards_decrypted < rep.shards_found && rep.errors.isEmpty {
                        appendLog("SQLCipher 解密 \(rep.shards_decrypted)/\(rep.shards_found) 通过", level: .error, module: "doctor")
                    }
                    if !rep.v2_key_detected {
                        appendLog("未找到图片 V2 AES 密钥", level: .error, module: "doctor")
                    }
                    if !rep.hasValidXorTailKey {
                        appendLog("未检测到图片 XOR 尾字节密钥", level: .error, module: "doctor")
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
    }

    func copyLogsToPasteboard(onlyErrors: Bool) {
        let items = onlyErrors ? logEntries.filter { $0.level == .error } : logEntries
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss.SSS"
        let text = items.map { entry in
            "\(fmt.string(from: entry.timestamp))  \(entry.level.rawValue)  \(entry.module)  \(entry.message)"
        }.joined(separator: "\n")
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }

    func performSync(trigger: SyncKind) async {
        refreshPermissions()
        guard hasFullDiskAccess else {
            isSyncing = false
            activeSyncStartedAt = nil
            activeSyncProgress = nil
            let msg = "缺少 macOS 完全磁盘访问权限，请先在系统设置中允许 WxDbSync"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }
        let runConfig = makeCollectorRunConfig(catchupIntervalSeconds: 0)
        guard !runConfig.serverURL.isEmpty, !runConfig.wechatDir.isEmpty, !runConfig.wxid.isEmpty else {
            isSyncing = false
            activeSyncStartedAt = nil
            activeSyncProgress = nil
            let msg = "请先在「设置」中填写归档服务器地址和微信账号"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }

        scheduledSyncTask?.cancel()
        scheduledSyncTask = nil
        if nextSyncDate != nil { nextSyncDate = nil }

        let started = (isSyncing && activeSyncTrigger == trigger ? activeSyncStartedAt : nil) ?? Date()
        isSyncing = true
        syncDoneFlash = false
        retryFailedBanner = false
        watcherBackfillProgress = nil
        activeSyncTrigger = trigger
        activeSyncStartedAt = started
        if activeSyncProgress?.kind != trigger || activeSyncProgress?.startedAt != started {
            activeSyncProgress = SyncProgress(kind: trigger, startedAt: started)
        }
        phase = .syncing
        appendLog("\(trigger.liveTitle)开始", level: .info, module: "sync")

        let initialPollTask: Task<Void, Never>?
        if trigger == .initial {
            initialPollTask = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(for: .milliseconds(3_500))
                    guard let self, !Task.isCancelled, self.isSyncing else { return }
                    await self.refreshRemoteStatus()
                }
            }
        } else {
            initialPollTask = nil
        }
        defer {
            initialPollTask?.cancel()
        }

        var parsedReport: SyncReport?
        var errSummary = ""

        do {
            if let watcher = activeWatcher {
                pendingManualSyncEchoes += 1
                manualSyncEchoDeadline = .distantFuture
                defer { manualSyncEchoDeadline = Date().addingTimeInterval(2.0) }
                parsedReport = try await watcher.syncNow()
            } else {
                parsedReport = try await backend.runSyncOnce(
                    config: runConfig,
                    onLog: { [weak self] level, module, message in
                        Task { @MainActor [weak self] in
                            self?.appendLog(message, level: level, module: module)
                        }
                    },
                    onProgress: { [weak self] update in
                        Task { @MainActor [weak self] in
                            self?.handleSyncProgress(update)
                        }
                    }
                )
            }
        } catch {
            errSummary = error.localizedDescription.trimmingCharacters(in: .whitespacesAndNewlines)
        }

        initialPollTask?.cancel()
        let elapsed = Date().timeIntervalSince(started)
        isSyncing = false
        activeSyncStartedAt = nil
        activeSyncProgress = nil
        let finishedAt = Date()
        refreshQueue()

        if let parsed = parsedReport {
            let recCount = parsed.collected.records_extracted + parsed.backfill_records_delivered
            let blobCount = parsed.collected.blobs_staged + parsed.backfill_blobs_uploaded
            let batches = parsed.batches_delivered
            let isNoChange = batches == 0 && recCount == 0 && blobCount == 0
            let summary: String
            if isNoChange {
                summary = "无变更"
            } else if blobCount > 0 {
                summary = "\(Self.formatDecimal(recCount)) 条记录，\(Self.formatDecimal(blobCount)) 个媒体"
            } else {
                summary = "\(Self.formatDecimal(recCount)) 条记录"
            }
            phase = .succeeded
            lastSyncDate = finishedAt
            lastSuccessfulPushDate = finishedAt
            lastSyncRecordCount = recCount
            clearStaleRealtimeErrors()
            offlineSince = nil
            triggerSyncDoneFlash()
            appendLog("\(trigger.liveTitle)完成：\(summary)，\(String(format: "%.1f s", elapsed))", level: .info, module: "sync")
            recordHistory(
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
                )
            )
            await refreshRemoteStatus()
        } else {
            let shortErr = errSummary.isEmpty ? "同步失败" : String(errSummary.prefix(240))
            let authCode = Self.detectAuthErrorCode(in: shortErr)
            let shortReason = Self.shortFailureTitle(for: shortErr)
            let isRemoteErr = Self.isRemoteConnectivityOrAuthError(shortErr)
            let detail = buildFailureDetail(for: shortErr, isRemoteErr: isRemoteErr, authCode: authCode)
            phase = .failed(shortErr)
            if let authCode {
                lastRemoteErrorDate = finishedAt
                remoteHTTPStatus = authCode
            } else if isRemoteErr {
                lastRemoteErrorDate = finishedAt
                if offlineSince == nil {
                    offlineSince = finishedAt
                }
            }
            appendLog("同步失败：\(shortErr)", level: .error, module: isRemoteErr ? "push" : "sync")
            recordHistory(
                SyncHistoryEntry(
                    timestamp: finishedAt,
                    trigger: trigger,
                    durationSeconds: elapsed,
                    recordsExtracted: 0,
                    blobsStaged: 0,
                    batchesDelivered: 0,
                    success: false,
                    summary: shortReason,
                    isNoChange: false,
                    failureDetail: detail
                )
            )
            await refreshRemoteStatus()
        }
        scheduleNextSync()
    }

    private func triggerSyncDoneFlash() {
        syncDoneFlash = true
        syncDoneFlashTask?.cancel()
        syncDoneFlashTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1.5))
            guard !Task.isCancelled else { return }
            self?.syncDoneFlash = false
        }
    }

    private func recordHistory(_ entry: SyncHistoryEntry) {
        history.insert(entry, at: 0)
        if history.count > 30 { history.removeLast() }
    }

    private static func formatDecimal(_ n: Int) -> String {
        NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
    }

    private static func shortFailureTitle(for raw: String) -> String {
        if let code = detectAuthErrorCode(in: raw) {
            return code == 503 ? "503 接口未开启" : "Sync Token 无效"
        }
        let lower = raw.lowercased()
        if lower.contains("timed out") || lower.contains("timeout") || raw.contains("超时") {
            return "网络超时"
        }
        if lower.contains("offline")
            || lower.contains("not connected")
            || lower.contains("connection refused")
            || lower.contains("cannot connect")
            || lower.contains("dns")
            || lower.contains("host unreachable")
            || lower.contains("error sending request")
            || lower.contains("bad gateway")
            || lower.contains("gateway timeout")
            || raw.contains("无法连接")
            || raw.contains("不可达")
        {
            return "服务器不可达"
        }
        if isRemoteConnectivityOrAuthError(raw) {
            return "推送失败"
        }
        return "同步失败"
    }

    private func buildFailureDetail(for raw: String, isRemoteErr: Bool, authCode: Int?) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let cause = trimmed.count > 120 ? "\(trimmed.prefix(120))…" : trimmed
        if let authCode {
            let disposition = authCode == 503
                ? "推送已暂停，数据已本地暂存，开启同步接口后将自动补传。"
                : "推送已暂停，本地采集不受影响，更新 Token 后将自动恢复。"
            return cause.isEmpty ? disposition : "\(disposition)（\(cause)）"
        }
        if isRemoteErr {
            let storedOnDisk = trimmed.lowercased().contains("disk spool")
                || remainingBatchCount > 0
                || (realtimeSpool?.has_disk_spillover ?? false)
                || !config.pureMemoryMode
            let disposition = storedOnDisk
                ? "数据已暂存硬盘队列，联网后将自动补传。"
                : "数据暂存在内存缓冲，联网后将自动重试。"
            return cause.isEmpty ? disposition : "\(disposition)（\(cause)）"
        }
        if !cause.isEmpty && cause != "同步失败" {
            return "本地采集未完成，请前往「诊断」排查：\(cause)"
        }
        return "本地采集未完成，请前往「诊断」查看详细日志。"
    }
}
