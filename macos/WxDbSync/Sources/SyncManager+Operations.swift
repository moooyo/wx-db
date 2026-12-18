import AppKit
import Foundation

extension SyncManager {
    func triggerSyncNow(trigger: SyncTrigger = .manual) {
        guard !isSyncing else { return }
        Task { await performSync(trigger: trigger) }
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
        let account = config.account
        let keyHex = resolveWeChatKeyHex(for: account)
        let watcher = activeWatcher
        let backendRef = backend
        appendLog("开始只读自检：数据库解密、图片密钥与尾字节检测", level: .info, module: "doctor")
        Task {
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

    func performSync(trigger: SyncTrigger) async {
        refreshPermissions()
        guard hasFullDiskAccess else {
            let msg = "缺少 macOS 完全磁盘访问权限，请先在系统设置中勾选 WxDbSync"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }
        let runConfig = CollectorRunConfig(
            from: config,
            syncToken: apiToken,
            catchupIntervalSeconds: 0,
            keyHex: resolveWeChatKeyHex(for: config.account)
        )
        guard !runConfig.serverURL.isEmpty, !runConfig.wechatDir.isEmpty, !runConfig.wxid.isEmpty else {
            let msg = "请先在「设置」中填写归档服务器地址、微信账号目录和 WXID"
            phase = .failed(msg)
            appendLog(msg, level: .error, module: "sync")
            scheduleNextSync()
            return
        }

        scheduledSyncTask?.cancel()
        scheduledSyncTask = nil
        if nextSyncDate != nil { nextSyncDate = nil }

        isSyncing = true
        activeSyncTrigger = trigger
        activeSyncStartedAt = Date()
        phase = .syncing
        let started = activeSyncStartedAt ?? Date()
        appendLog("\(trigger.rawValue)同步开始", level: .info, module: "sync")

        var parsedReport: SyncReport?
        var errSummary = ""

        do {
            if let watcher = activeWatcher {
                pendingManualSyncEchoes += 1
                manualSyncEchoDeadline = .distantFuture
                defer { manualSyncEchoDeadline = Date().addingTimeInterval(2.0) }
                parsedReport = try await watcher.syncNow()
            } else {
                parsedReport = try await backend.runSyncOnce(config: runConfig) { [weak self] level, module, message in
                    Task { @MainActor [weak self] in
                        self?.appendLog(message, level: level, module: module)
                    }
                }
            }
        } catch {
            errSummary = error.localizedDescription.trimmingCharacters(in: .whitespacesAndNewlines)
        }

        let elapsed = Date().timeIntervalSince(started)
        isSyncing = false
        activeSyncStartedAt = nil
        let finishedAt = Date()
        lastSyncDate = finishedAt
        refreshQueue()

        if let parsed = parsedReport {
            let recCount = parsed.collected.records_extracted
            let blobCount = parsed.collected.blobs_staged
            let batches = parsed.batches_delivered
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
            phase = .failed(shortErr)
            lastRemoteErrorDate = finishedAt
            if let authCode = Self.detectAuthErrorCode(in: shortErr) {
                remoteHTTPStatus = authCode
            } else if offlineSince == nil {
                offlineSince = finishedAt
            }
            appendLog("同步失败：\(shortErr)", level: .error, module: "push")
            recordHistory(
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
                )
            )
            await refreshRemoteStatus()
        }
        scheduleNextSync()
    }

    private func recordHistory(_ entry: SyncHistoryEntry) {
        history.insert(entry, at: 0)
        if history.count > 30 { history.removeLast() }
    }

    private static func formatDecimal(_ n: Int) -> String {
        NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
    }
}
