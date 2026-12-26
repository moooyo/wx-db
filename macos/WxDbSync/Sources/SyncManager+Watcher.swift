import Foundation

extension SyncManager {
    func restartRealtimeWatcher() {
        watchGeneration &+= 1
        let generation = watchGeneration
        watchStartTask?.cancel()
        watchStartTask = nil
        watchRestartTask?.cancel()
        watchRestartTask = nil

        let oldHandle = activeWatcher
        activeWatcher = nil
        if realtimeRunning { realtimeRunning = false }
        realtimeStartedAt = nil
        if realtimeWatchMode != nil { realtimeWatchMode = nil }
        lastCatchupSyncMs = 0
        pendingManualSyncEchoes = 0
        manualSyncEchoDeadline = .distantPast
        watcherBackfillProgress = nil

        let previousStop = stoppingWatcherTask
        if let oldHandle {
            appendLog("已停止实时 WAL 监听", level: .info, module: "watch")
            stoppingWatcherTask = Task.detached(priority: .userInitiated) {
                if let previousStop {
                    await previousStop.value
                }
                oldHandle.stop(waitForExit: true)
            }
        }

        guard let waitTask = stoppingWatcherTask else {
            startRealtimeWatcher()
            return
        }

        scheduleNextSync()
        watchRestartTask = Task { [weak self] in
            await waitTask.value
            guard let self, !Task.isCancelled, self.watchGeneration == generation, !self.isTerminating else {
                return
            }
            if self.stoppingWatcherTask == waitTask {
                self.stoppingWatcherTask = nil
            }
            self.watchRestartTask = nil
            self.startRealtimeWatcher()
        }
    }

    func startRealtimeWatcher() {
        watchRestartTask?.cancel()
        watchRestartTask = nil
        guard !isTerminating, config.realtimeEnabled else {
            scheduleNextSync()
            return
        }
        if activeWatcher != nil || watchStartTask != nil {
            scheduleNextSync()
            return
        }
        refreshPermissions()
        guard hasFullDiskAccess else {
            scheduleNextSync()
            return
        }
        let catchupIntervalSecs = config.autoSyncEnabled ? max(30, config.syncIntervalSeconds) : 0
        let runConfig = CollectorRunConfig(
            from: config,
            syncToken: apiToken,
            catchupIntervalSeconds: catchupIntervalSecs,
            keyHex: resolveWeChatKeyHex(for: config.account)
        )
        guard !runConfig.serverURL.isEmpty, !runConfig.wechatDir.isEmpty, !runConfig.wxid.isEmpty else {
            scheduleNextSync()
            return
        }

        watchGeneration &+= 1
        let generation = watchGeneration
        let backendRef = backend
        let pendingStop = stoppingWatcherTask
        let callbacks = CollectorWatchCallbacks(
            onLog: { [weak self] level, module, message in
                Task { @MainActor [weak self] in
                    guard let self, self.watchGeneration == generation else { return }
                    self.appendLog(message, level: level, module: module)
                }
            },
            onStatus: { [weak self] status in
                Task { @MainActor [weak self] in
                    guard let self, self.watchGeneration == generation else { return }
                    self.handleWatchStatus(status)
                }
            },
            onProgress: { [weak self] update in
                Task { @MainActor [weak self] in
                    guard let self, self.watchGeneration == generation else { return }
                    self.handleSyncProgress(update)
                }
            },
            onExited: { [weak self] errorMessage in
                Task { @MainActor [weak self] in
                    self?.handleWatcherExited(generation: generation, errorMessage: errorMessage)
                }
            }
        )

        watchStartTask = Task { [weak self] in
            if let pendingStop {
                await pendingStop.value
                guard !Task.isCancelled,
                      let manager = self,
                      manager.watchGeneration == generation,
                      !manager.isTerminating
                else {
                    return
                }
                if manager.stoppingWatcherTask == pendingStop {
                    manager.stoppingWatcherTask = nil
                }
            }
            do {
                let handle = try await backendRef.startWatcher(config: runConfig, callbacks: callbacks)
                guard let self else {
                    Task.detached(priority: .userInitiated) { handle.stop(waitForExit: true) }
                    return
                }
                if self.watchGeneration != generation || self.isTerminating {
                    Task.detached(priority: .userInitiated) { handle.stop(waitForExit: true) }
                    return
                }
                self.watchStartTask = nil
                self.activeWatcher = handle
                self.consecutiveWatcherExits = 0
                if !self.realtimeRunning { self.realtimeRunning = true }
                self.realtimeStartedAt = Date()
                if self.realtimeError != nil { self.realtimeError = nil }
                if self.realtimeCatchupError != nil { self.realtimeCatchupError = nil }
                self.lastCatchupSyncMs = 0
                self.scheduleNextSync()
                let catchupNote = catchupIntervalSecs > 0 ? "，内置补同步 \(catchupIntervalSecs)s" : "，已关闭定期补同步"
                self.appendLog(
                    "实时监听已启动（上限 \(runConfig.maxMemoryMiB) MiB，断网 \(runConfig.spillAfterSeconds)s 落盘\(catchupNote)）",
                    level: .info,
                    module: "watch"
                )
            } catch {
                guard let self, self.watchGeneration == generation else { return }
                self.watchStartTask = nil
                let msg = "启动实时监听失败：\(error.localizedDescription)"
                self.appendLog(msg, level: .error, module: "watch")
                self.scheduleNextSync()
            }
        }
    }

    func stopRealtimeWatcher(waitForExit: Bool) {
        watchGeneration &+= 1
        watchStartTask?.cancel()
        watchStartTask = nil
        watchRestartTask?.cancel()
        watchRestartTask = nil

        let handle = activeWatcher
        activeWatcher = nil
        if realtimeRunning { realtimeRunning = false }
        realtimeStartedAt = nil
        if realtimeWatchMode != nil { realtimeWatchMode = nil }
        lastCatchupSyncMs = 0
        pendingManualSyncEchoes = 0
        manualSyncEchoDeadline = .distantPast
        watcherBackfillProgress = nil

        if let handle {
            handle.stop(waitForExit: waitForExit)
            appendLog("已停止实时 WAL 监听", level: .info, module: "watch")
        }
        scheduleNextSync()
    }

    func handleWatcherExited(generation: UInt64, errorMessage: String?) {
        guard watchGeneration == generation else { return }
        activeWatcher = nil
        watchStartTask = nil
        if realtimeRunning { realtimeRunning = false }
        realtimeStartedAt = nil
        if realtimeWatchMode != nil { realtimeWatchMode = nil }
        lastCatchupSyncMs = 0
        pendingManualSyncEchoes = 0
        manualSyncEchoDeadline = .distantPast
        watcherBackfillProgress = nil
        scheduleNextSync()

        // HANDOFF §9: Keep global status unchanged during auto-restart; log WARN first, ERROR on consecutive failures.
        if !isTerminating && config.realtimeEnabled {
            consecutiveWatcherExits += 1
            let reason = (errorMessage ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            let level: LogLevel = consecutiveWatcherExits >= 2 ? .error : .warn
            appendLog(
                "实时监听意外退出\(reason.isEmpty ? "" : "：\(reason)")，5 秒后自动重启",
                level: level,
                module: "watch"
            )
            watchRestartTask = Task { [weak self] in
                try? await Task.sleep(for: .seconds(5))
                guard let self, !Task.isCancelled else { return }
                self.startRealtimeWatcher()
            }
        }
    }

    func handleWatchStatus(_ st: WatchStatusLine) {
        if st.type == "flush" || st.type == "catchup" {
            if watcherBackfillProgress != nil {
                watcherBackfillProgress = nil
            }
        }
        if realtimeMessageShards != st.message_shards { realtimeMessageShards = st.message_shards }
        if realtimeMediaShards != st.media_shards { realtimeMediaShards = st.media_shards }
        if realtimePendingMedia != st.pending_media { realtimePendingMedia = st.pending_media }
        if realtimePendingVoices != st.pending_voices { realtimePendingVoices = st.pending_voices }

        let prevRecalls = realtimeSpool?.recalls_captured_total ?? 0
        if realtimeSpool != st.spool {
            realtimeSpool = st.spool
            if st.spool.recalls_captured_total > prevRecalls {
                let diff = st.spool.recalls_captured_total - prevRecalls
                appendLog("捕获撤回，已在撤回前留存 \(diff) 条消息", level: .info, module: "watch")
            }
        }
        if realtimeWatchMode != st.watch_mode { realtimeWatchMode = st.watch_mode }

        let nextCatchupCount = st.catchup_syncs ?? 0
        if realtimeCatchupSyncs != nextCatchupCount { realtimeCatchupSyncs = nextCatchupCount }

        let isManualCatchupEcho: Bool
        if st.type == "catchup" && pendingManualSyncEchoes > 0 {
            if Date() <= manualSyncEchoDeadline {
                pendingManualSyncEchoes -= 1
                isManualCatchupEcho = true
            } else {
                pendingManualSyncEchoes = 0
                isManualCatchupEcho = false
            }
        } else {
            isManualCatchupEcho = false
        }

        let prevCatchupError = realtimeCatchupError
        if realtimeCatchupError != st.catchup_error {
            realtimeCatchupError = st.catchup_error
            if let err = st.catchup_error, err != prevCatchupError, !isManualCatchupEcho {
                recordRemoteFailureTimestamp(err)
                appendLog("定期补同步异常：\(err)", level: .error, module: "sync")
            }
        }

        let combinedError = st.catchup_error ?? st.spool.last_error
        if realtimeError != combinedError {
            realtimeError = combinedError
            if let err = combinedError {
                let isSpoolErr = st.catchup_error == nil && st.spool.last_error != nil
                recordRemoteFailureTimestamp(err, assumeRemote: isSpoolErr)
            } else if detectedOfflineReason == nil {
                offlineSince = nil
            }
        }

        if let catchupMs = st.last_catchup_sync_ms, catchupMs > lastCatchupSyncMs {
            lastCatchupSyncMs = catchupMs
            let catchupDate = Date(timeIntervalSince1970: TimeInterval(catchupMs) / 1000.0)
            if realtimeLastCatchupDate != catchupDate { realtimeLastCatchupDate = catchupDate }
            if lastSyncDate == nil || catchupDate > (lastSyncDate ?? .distantPast) {
                lastSyncDate = catchupDate
            }
            if st.catchup_error == nil {
                if phase == .idle || phaseErrorText != nil { phase = .succeeded }
                lastSuccessfulPushDate = catchupDate
                offlineSince = nil
                if !isManualCatchupEcho {
                    appendLog("进程内定期补同步完成（累计第 \(nextCatchupCount) 次）", level: .info, module: "sync")
                    refreshQueue()
                    refreshRemoteStatusIfThrottled()
                }
            }
        }

        if st.type == "flush", let fl = st.flush {
            if let err = fl.error {
                recordRemoteFailureTimestamp(err, assumeRemote: true)
                if fl.spilled_to_disk {
                    lastSpillDate = Date()
                    appendLog("写入硬盘队列：\(err)", level: .warn, module: "spool")
                    refreshQueue()
                } else {
                    appendLog("推送失败：\(err)", level: .error, module: "push")
                }
            } else if fl.mem_records_delivered > 0 || fl.disk_batches_delivered > 0 {
                let now = Date()
                lastSyncDate = now
                lastSuccessfulPushDate = now
                lastSyncRecordCount = fl.mem_records_delivered
                if remoteError == nil { offlineSince = nil }
                flashDirectPushPulse()
                let summary = "直推 \(fl.mem_records_delivered) 条记录，媒体 \(fl.mem_blobs_delivered)"
                    + (fl.disk_batches_delivered > 0 ? "，补传硬盘 \(fl.disk_batches_delivered) 批" : "")
                appendLog(summary, level: .info, module: "push")
                if fl.disk_batches_delivered > 0 || fl.spilled_to_disk { refreshQueue() }
                refreshRemoteStatusIfThrottled()
            }
        } else if st.type == "ready" {
            appendLog("开始监听 \(st.message_shards) 个消息分片、\(st.media_shards) 个语音分片", level: .info, module: "watch")
        }
    }

    private func recordRemoteFailureTimestamp(_ err: String, assumeRemote: Bool = false) {
        guard assumeRemote || Self.isRemoteConnectivityOrAuthError(err) else { return }
        lastRemoteErrorDate = Date()
        if Self.detectAuthErrorCode(in: err) == nil && offlineSince == nil {
            offlineSince = Date()
        }
    }

    private func refreshRemoteStatusIfThrottled() {
        if Date().timeIntervalSince(lastStatusRefreshDate) >= 15 {
            lastStatusRefreshDate = Date()
            Task { await refreshRemoteStatus() }
        }
    }
}
