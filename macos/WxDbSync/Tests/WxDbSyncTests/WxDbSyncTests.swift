import AppKit
import Foundation
import SwiftUI
import Testing
@testable import WxDbSyncCore

// MARK: - Helpers

@MainActor
private func makeConfiguredManager() -> SyncManager {
    let m = SyncManager(skipAutoStart: true)
    m.config = AppConfig(
        apiBaseURL: "https://archive.example.com",
        wechatDir: "/Users/demo/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/wxid_test1234_abcd",
        wxid: "wxid_test1234",
        account: "personal",
        spoolDir: "/tmp/wx-db-test-spool",
        syncIntervalSeconds: 600,
        autoSyncEnabled: true,
        realtimeEnabled: true,
        pureMemoryMode: true,
        maxMemorySpoolMiB: 64,
        spillAfterSeconds: 60,
        flushIntervalSeconds: 5
    )
    m.hasSavedConfigFile = true
    m.apiToken = "wxs_1234567890abcdef"
    m.hasFullDiskAccess = true
    m.loginItemEnabled = true
    m.wechatVersion = "4.2.1"
    m.realtimeRunning = true
    m.realtimeMessageShards = 12
    m.realtimeMediaShards = 2
    m.remoteLatencyMs = 42
    m.lastSyncDate = Date().addingTimeInterval(-120)
    m.lastSuccessfulPushDate = Date().addingTimeInterval(-120)
    m.lastRemoteRefreshDate = Date().addingTimeInterval(-10)
    m.lastConnectionCheckDate = Date().addingTimeInterval(-10)
    m.remoteStatus = RemoteStatus(
        archive_uid: "uid-test",
        account: "personal",
        messages: 1_284_532,
        contacts: 1_906,
        blobs_present: 214_380,
        blobs_missing: 0,
        blobs_purged: 0,
        articles_total: 3_402,
        articles_pending: 12,
        moments: 8_921,
        statements: 0,
        index_dirty: 0,
        last_message_ts: nil,
        last_verify_ms: nil,
        last_backup_ms: nil,
        corrupt_blobs: 0
    )
    m.realtimeSpool = MemorySpoolStatus(
        mem_bytes: 0,
        max_mem_bytes: 67_108_864,
        pending_records: 0,
        pending_blobs: 0,
        has_disk_spillover: false,
        delivered_records_total: 12_846,
        delivered_blobs_total: 184,
        spills_total: 0,
        recalls_captured_total: 7,
        last_error: nil
    )
    m.queue = SpoolQueueSnapshot(
        outboxBatches: [],
        stagedFileCount: 0,
        stagedTotalBytes: 0,
        shardStampCount: 14,
        cursorCount: 46,
        pendingUpgrades: [
            PendingUpgradeItem(
                msg_key: "m1",
                room_id: "123456@chatroom",
                role: "image",
                media_md5: "9f3a1c7e44aa8811",
                current_quality: "thumb",
                expires_ms: 0
            ),
            PendingUpgradeItem(
                msg_key: "m2",
                room_id: "wxid_peer001",
                role: "video",
                media_md5: "2b81d0a499bb2233",
                current_quality: "cover",
                expires_ms: 0
            ),
        ]
    )
    return m
}

/// Renders a SwiftUI view completely offscreen in background (no window shown, no foreground focus steal).
@MainActor
private func renderHeadless<V: View>(
    _ view: V,
    size: NSSize,
    dark: Bool = false
) -> NSBitmapImageRep? {
    let app = NSApplication.shared
    if app.activationPolicy() != .prohibited {
        app.setActivationPolicy(.prohibited)
    }
    let appearance = NSAppearance(named: dark ? .darkAqua : .aqua)!
    let hosting = NSHostingView(
        rootView: view
            .frame(width: size.width, height: size.height)
            .environment(\.colorScheme, dark ? .dark : .light)
    )
    hosting.appearance = appearance
    hosting.frame = NSRect(origin: .zero, size: size)
    hosting.layoutSubtreeIfNeeded()
    RunLoop.main.run(until: Date().addingTimeInterval(0.02))
    hosting.layoutSubtreeIfNeeded()

    guard let rep = hosting.bitmapImageRepForCachingDisplay(in: hosting.bounds) else {
        return nil
    }
    appearance.performAsCurrentDrawingAppearance {
        hosting.cacheDisplay(in: hosting.bounds, to: rep)
    }
    return rep
}

// MARK: - 1. AppStatus State Machine & Priority Rules (HANDOFF §3 & §9)

@Suite("AppStatus & SyncManager State")
@MainActor
struct AppStatusStateTests {
    @Test("Healthy state when permissions, config, realtime, and server are all OK")
    func healthyBaseline() {
        let m = makeConfiguredManager()
        #expect(m.appStatus == .healthy)
        #expect(!m.needsInitialSetup)
        #expect(!m.hasBacklog)
        #expect(m.queueBadgeCount == 0)
        #expect(m.diagnosticsBadgeCount == 0)
        #expect(m.totalWatchedShards == 14)
    }

    @Test("Priority order follows HANDOFF §3: setup > syncing > offline > authError > paused > healthy")
    func statusPriorityOrder() {
        let m = makeConfiguredManager()
        m.config.realtimeEnabled = false
        #expect(m.appStatus == .paused)

        m.remoteHTTPStatus = 401
        m.remoteError = "401 · Token 无效"
        #expect(m.appStatus == .authError)

        // Network connectivity error takes precedence over 401 per §3.
        m.realtimeError = "The request timed out."
        #expect(m.appStatus.isOffline)

        // Syncing takes precedence over offline & authError.
        m.isSyncing = true
        m.activeSyncTrigger = .manual
        m.activeSyncStartedAt = Date()
        #expect(m.appStatus.isSyncing)

        // Missing setup (e.g. FDA revoked) takes highest priority over syncing.
        m.hasFullDiskAccess = false
        #expect(m.appStatus == .setup(.diskAccess))
    }

    @Test("Setup need resolves deterministically: diskAccess -> server -> wechatAccount")
    func setupNeedOrder() {
        let m = makeConfiguredManager()
        m.hasFullDiskAccess = false
        #expect(m.appStatus == .setup(.diskAccess))

        m.hasFullDiskAccess = true
        m.config.apiBaseURL = "   "
        #expect(m.appStatus == .setup(.server))

        m.config.apiBaseURL = "https://archive.example.com"
        m.config.wxid = ""
        #expect(m.appStatus == .setup(.wechatAccount))
    }

    @Test("Auth 401 and 503 map cleanly and stack with doctor failures on diagnostics badge")
    func authAnd503Detection() {
        let m = makeConfiguredManager()
        m.remoteHTTPStatus = 401
        m.remoteError = "401 · Token 无效或已吊销"
        #expect(m.appStatus == .authError)
        #expect(m.diagnosticsBadgeCount == 1)

        // Doctor failure stacks with 401 on diagnostics badge.
        m.doctorReport = DoctorReport(
            wechat_dir: m.config.wechatDir,
            shards_found: 19,
            shards_decrypted: 18,
            v2_key_detected: true,
            xor_tail_key: 0x2A,
            errors: ["message_3.db：file is not a database"]
        )
        #expect(m.doctorFailureCount == 1)
        #expect(m.diagnosticsBadgeCount == 2)

        // 503 via watcher error string maps to .serviceUnavailable (§9).
        m.remoteHTTPStatus = nil
        m.remoteError = nil
        m.realtimeError = "HTTP 503 Service Unavailable"
        #expect(m.appStatus == .serviceUnavailable)
        #expect(m.appStatus.title == "同步接口未开启")

        // Arbitrary numbers containing 401/503 in paths, rowids, or sizes must NOT trigger authError.
        m.realtimeError = nil
        m.phase = .failed("failed reading page 401 in wxid_5032/message_0.db (5032 bytes)")
        #expect(!m.appStatus.isServerRejected)
        #expect(SyncManager.detectAuthErrorCode(in: "HTTP 401") == 401)
        #expect(SyncManager.detectAuthErrorCode(in: "status 503") == 503)
        #expect(SyncManager.detectAuthErrorCode(in: "page 401 in wxid_5032") == nil)
    }

    @Test("Healthy remote status ping does not overwrite local sync failures")
    func remoteStatusDoesNotClearLocalFailure() {
        let m = makeConfiguredManager()
        let status = m.remoteStatus!
        let okPing = ConnectionTestResult(
            succeeded: true,
            httpStatus: 200,
            latencyMs: 12,
            title: "连接成功",
            testedAt: Date(),
            remoteStatus: status
        )

        m.phase = .failed("WeChat key not found in macOS Keychain")
        m.applyRemoteStatusResult(okPing)
        #expect(m.phase == .failed("WeChat key not found in macOS Keychain"))
        #expect(m.offlineSince == nil)
        #expect(!m.appStatus.isOffline)

        m.phase = .failed("The request timed out.")
        m.offlineSince = Date()
        m.applyRemoteStatusResult(okPing)
        #expect(m.phase == .succeeded)
        #expect(m.offlineSince == nil)
    }

    @Test("Offline and backfill reduce remaining batch count and queue badge accurately")
    func offlineAndBackfillQueueBadge() {
        let m = makeConfiguredManager()
        let since = Date().addingTimeInterval(-372)
        m.offlineSince = since
        m.remoteError = "The request timed out."
        m.queue.outboxBatches = [
            OutboxBatchFile(id: "b1", name: "batch-1.ndjson.zst", bytes: 600_000, modified: Date()),
            OutboxBatchFile(id: "b2", name: "batch-2.ndjson.zst", bytes: 1_400_000, modified: Date()),
            OutboxBatchFile(id: "b3", name: "batch-3.ndjson.zst", bytes: 1_500_000, modified: Date()),
        ]

        if case .offline(let detectedSince, let batches) = m.appStatus {
            #expect(detectedSince == since)
            #expect(batches == 3)
        } else {
            Issue.record("Expected .offline, got \(m.appStatus)")
        }
        #expect(m.queueBadgeCount == 3)

        // During backfill after 1 batch completes, remaining badge drops to 2.
        m.remoteError = nil
        m.isSyncing = true
        m.activeSyncProgress = SyncProgress(
            kind: .backfill,
            startedAt: Date(),
            step: .batches,
            fraction: 0.4,
            completedBatches: 1,
            totalBatches: 3
        )
        #expect(m.remainingBatchCount == 2)
        #expect(m.queueBadgeCount == 2)
    }

    @Test("Subtitles and paused copy match HANDOFF §3 verbatim")
    func exactSubtitleCopy() {
        let now = Date(timeIntervalSince1970: 1_765_936_800)
        let m = makeConfiguredManager()

        // Within 1 minute with records
        m.lastSyncDate = now.addingTimeInterval(-20)
        m.lastSyncRecordCount = 30
        #expect(m.mainHeaderSubtitle(now: now) == "上次同步：刚刚，30 条记录")

        // 2 minutes ago
        m.lastSyncDate = now.addingTimeInterval(-125)
        #expect(m.mainHeaderSubtitle(now: now) == "上次同步 2 分钟前")

        // Paused with scheduled sync on vs off
        m.config.realtimeEnabled = false
        m.config.autoSyncEnabled = true
        #expect(m.mainHeaderSubtitle(now: now) == "每 10 分钟同步一次，撤回的消息无法留存")
        #expect(m.panelShortSubtitle(now: now) == "每 10 分钟同步一次")

        m.config.autoSyncEnabled = false
        #expect(m.mainHeaderSubtitle(now: now) == "自动同步已全部关闭，只能手动同步")
        #expect(m.panelShortSubtitle(now: now) == "只能手动同步")

        // Offline retry failed banner
        m.config.realtimeEnabled = true
        m.remoteError = "连接超时"
        m.offlineSince = now.addingTimeInterval(-372)
        m.retryFailedBanner = true
        #expect(m.mainHeaderSubtitle(now: now) == "刚刚重试仍无法连接，联网后会自动补传")
    }
}

// MARK: - 2. Models, URL Validation & Formatting Utilities

@Suite("Models & Formatting Utilities")
struct ModelsAndFormatTests {
    @Test("AppConfig validates server URLs, infers wxid, and formats host cleanly")
    func configInferenceAndValidation() {
        #expect(AppConfig.inferWxid(from: "/path/to/wxid_8k2m4q9r7t_a1b2") == "wxid_8k2m4q9r7t")
        #expect(AppConfig.inferWxid(from: "/path/to/other_dir") == nil)

        #expect(AppConfig.isValidServerURL("https://archive.example.com"))
        #expect(AppConfig.isValidServerURL("http://127.0.0.1:8787"))
        #expect(AppConfig.isValidServerURL("http://localhost:8787"))
        #expect(!AppConfig.isValidServerURL("http://archive.example.com"))
        #expect(!AppConfig.isValidServerURL("archive.example.com"))
        #expect(!AppConfig.isValidServerURL(""))

        var cfg = AppConfig.defaultConfig()
        cfg.apiBaseURL = "https://archive.example.com"
        #expect(cfg.serverHostDisplay == "archive.example.com")

        cfg.apiBaseURL = "http://127.0.0.1:8787"
        #expect(cfg.serverHostDisplay == "127.0.0.1:8787")

        cfg.apiBaseURL = "   "
        #expect(cfg.serverHostDisplay == "未配置服务器")
    }

    @Test("AppConfig partial JSON decodes with pureMemoryMode and defaults")
    func partialConfigDecode() throws {
        let json = #"{"apiBaseURL":"https://sync.example.com","syncIntervalSeconds":600}"#
        let decoded = try JSONDecoder().decode(AppConfig.self, from: Data(json.utf8))
        #expect(decoded.apiBaseURL == "https://sync.example.com")
        #expect(decoded.syncIntervalSeconds == 600)
        #expect(decoded.maxMemorySpoolMiB == 64)
        #expect(decoded.spillAfterSeconds == 60)
        #expect(decoded.flushIntervalSeconds == 5)
        #expect(decoded.realtimeEnabled)
        #expect(decoded.pureMemoryMode)
    }

    @Test("PendingUpgradeItem maps roles and quality labels")
    func pendingUpgradeLabels() {
        let img = PendingUpgradeItem(msg_key: "1", room_id: "r", role: "image", media_md5: "abc", current_quality: "thumb", expires_ms: 0)
        #expect(img.isImage)
        #expect(!img.isVideo)
        #expect(img.roleDisplay == "图片")
        #expect(img.qualityDisplay == "缩略图")

        let vid = PendingUpgradeItem(msg_key: "2", room_id: "r", role: "video", media_md5: "def", current_quality: "cover", expires_ms: 0)
        #expect(vid.isVideo)
        #expect(vid.roleDisplay == "视频")
        #expect(vid.qualityDisplay == "封面帧")

        let voice = PendingUpgradeItem(msg_key: "3", room_id: "r", slot: "main", role: "voice", media_md5: "", current_quality: "none", expires_ms: 0)
        let file = PendingUpgradeItem(msg_key: "3", room_id: "r", slot: "main", role: "file", media_md5: "", current_quality: "none", expires_ms: 0, filename: "report.pdf")
        #expect(voice.roleDisplay == "语音")
        #expect(file.roleDisplay == "文件")
        #expect(voice.id != file.id)
    }

    @Test("Format helpers produce exact HANDOFF Chinese copy and tabular values")
    func formatHelpers() {
        let base = Date(timeIntervalSince1970: 1_765_936_800)
        #expect(Format.mibCompact(0) == "0")
        #expect(Format.mibPair(usedBytes: 3_355_443, maxBytes: 67_108_864) == "3.2 / 64 MiB")
        #expect(Format.mbDecimal(62_200_000) == "62.2")
        #expect(Format.intervalLabel(180) == "3 分钟")
        #expect(Format.intervalLabel(600) == "10 分钟")
        #expect(Format.spillIntervalLabel(30) == "30 秒")
        #expect(Format.spillIntervalLabel(60) == "60 秒")
        #expect(Format.spillIntervalLabel(300) == "5 分钟")
        #expect(Format.span(seconds: 48) == "48 秒")
        #expect(Format.span(seconds: 372) == "6 分 12 秒")
        #expect(Format.span(seconds: 425) == "7 分 05 秒")
        #expect(Format.relativeAgo(base.addingTimeInterval(-10), now: base) == "刚刚")
        #expect(Format.relativeAgo(base.addingTimeInterval(-125), now: base) == "2 分钟前")
    }

    @Test("ServerVerificationOutcome titles and error highlights match HANDOFF §6")
    func serverVerificationMapping() {
        let ok = ServerVerificationOutcome.testOK(latencyMs: 42)
        #expect(ok.title == "连接成功，42 ms")
        #expect(ok.subtitle == "同步接口已开启")
        #expect(!ok.highlightsURL && !ok.highlightsToken)

        let err401 = ServerVerificationOutcome.unauthorized401
        #expect(err401.title == "401，Token 无效")
        #expect(err401.highlightsToken && !err401.highlightsURL)
        #expect(err401.canForceSave)

        let badURL = ServerVerificationOutcome.badURL
        #expect(badURL.title == "地址格式不对")
        #expect(badURL.highlightsURL && !badURL.canForceSave)
    }

    @Test("MenuBarIconRenderer sets template vs non-template correctly per state")
    @MainActor
    func menuBarIconTemplates() {
        #expect(MenuBarIconRenderer.image(for: .healthy).isTemplate)
        #expect(MenuBarIconRenderer.image(for: .paused).isTemplate)
        #expect(MenuBarIconRenderer.image(for: .setup(.diskAccess)).isTemplate)
        #expect(MenuBarIconRenderer.image(for: .syncing(SyncProgress(kind: .manual, startedAt: Date()))).isTemplate)
        #expect(!MenuBarIconRenderer.image(for: .offline(since: Date(), batches: 3)).isTemplate)
        #expect(!MenuBarIconRenderer.image(for: .authError).isTemplate)
        #expect(!MenuBarIconRenderer.image(for: .serviceUnavailable).isTemplate)
    }
}

// MARK: - 3. Headless Background SwiftUI View Smoke Tests (Zero Focus Steal)

@Suite("Headless SwiftUI View Rendering")
@MainActor
struct HeadlessViewRenderingTests {
    @Test("MainWindowView renders offscreen across all 4 sections in Light and Dark")
    func mainWindowAllSections() {
        for section in SidebarSection.allCases {
            let m = makeConfiguredManager()
            m.selectedSection = section
            if section == .history {
                m.isSyncing = true
                m.activeSyncProgress = SyncProgress(
                    kind: .manual,
                    startedAt: Date().addingTimeInterval(-6),
                    step: .extract,
                    fraction: 0.48,
                    completedRecords: 1_204,
                    totalRecords: 1_426,
                    completedMedia: 0,
                    totalMedia: 31
                )
                m.history = [
                    SyncHistoryEntry(timestamp: Date(), trigger: .scheduled, durationSeconds: 1.2, recordsExtracted: 38, blobsStaged: 4, batchesDelivered: 2, success: true, summary: "38 条记录，4 个媒体", isNoChange: false),
                    SyncHistoryEntry(timestamp: Date().addingTimeInterval(-1200), trigger: .scheduled, durationSeconds: 30.0, recordsExtracted: 0, blobsStaged: 0, batchesDelivered: 0, success: false, summary: "网络超时", isNoChange: false, failureDetail: "30 秒内没有收到响应。1 批数据已写入硬盘。"),
                ]
            } else if section == .queue {
                m.remoteError = "连接超时"
                m.offlineSince = Date().addingTimeInterval(-372)
                m.queue.outboxBatches = [
                    OutboxBatchFile(id: "b1", name: "spool-0001.ndjson.zst", bytes: 4_200_000, modified: Date()),
                ]
            } else if section == .diagnostics {
                m.remoteHTTPStatus = 401
                m.remoteError = "401 · Token 无效或已吊销"
                m.logEntries = [
                    LogEntry(timestamp: Date(), level: .error, module: "push", message: "401 Unauthorized"),
                    LogEntry(timestamp: Date(), level: .warn, module: "push", message: "推送已暂停"),
                    LogEntry(timestamp: Date(), level: .info, module: "sync", message: "同步开始"),
                ]
            }

            for dark in [false, true] {
                let rep = renderHeadless(
                    MainWindowView(manager: m, openSettingsServer: {}, openOnboarding: {}),
                    size: NSSize(width: 1280, height: 760),
                    dark: dark
                )
                #expect(rep != nil)
                #expect((rep?.pixelsWide ?? 0) >= 1280)
                #expect((rep?.pixelsHigh ?? 0) >= 760)
            }
        }
    }

    @Test("MenuBarPanelView renders offscreen across all states in Light and Dark")
    func menuBarPanelAllStates() {
        let states: [(String, (SyncManager) -> Void)] = [
            ("healthy", { _ in }),
            ("syncing", { m in
                m.isSyncing = true
                m.activeSyncProgress = SyncProgress(kind: .manual, startedAt: Date().addingTimeInterval(-6), step: .extract, fraction: 0.48, completedRecords: 1204, totalRecords: 1426, completedMedia: 12, totalMedia: 31)
            }),
            ("offline", { m in
                m.remoteError = "连接超时"
                m.offlineSince = Date().addingTimeInterval(-372)
                m.queue.outboxBatches = [OutboxBatchFile(id: "b1", name: "b1.zst", bytes: 600_000, modified: Date())]
            }),
            ("auth", { m in
                m.remoteHTTPStatus = 401
                m.remoteError = "401 Unauthorized"
            }),
            ("paused", { m in
                m.config.realtimeEnabled = false
            }),
            ("setup", { m in
                m.hasFullDiskAccess = false
            }),
        ]

        for (_, mutate) in states {
            let m = makeConfiguredManager()
            mutate(m)
            for dark in [false, true] {
                let rep = renderHeadless(
                    MenuBarPanelView(
                        manager: m,
                        openMainWindow: {},
                        openSettings: {},
                        openSettingsServer: {},
                        openOnboarding: {},
                        quitApp: {}
                    ),
                    size: NSSize(width: 340, height: 340),
                    dark: dark
                )
                #expect(rep != nil)
                #expect((rep?.pixelsWide ?? 0) >= 340)
            }
        }
    }

    @Test("SettingsWindowView renders offscreen across all 3 tabs")
    func settingsAllTabs() {
        for tab in SettingsTab.allCases {
            let m = makeConfiguredManager()
            m.selectedSettingsTab = tab
            let rep = renderHeadless(
                SettingsWindowView(manager: m),
                size: NSSize(width: 720, height: 560),
                dark: tab == .server
            )
            #expect(rep != nil)
            #expect((rep?.pixelsWide ?? 0) >= 720)
        }
    }

    @Test("OnboardingWindowView renders offscreen cleanly")
    func onboardingView() {
        let m = makeConfiguredManager()
        m.hasFullDiskAccess = false
        let rep = renderHeadless(
            OnboardingWindowView(manager: m, onDismiss: {}, onFinishAndShowPanel: {}),
            size: NSSize(width: 640, height: 430),
            dark: false
        )
        #expect(rep != nil)
        #expect((rep?.pixelsWide ?? 0) >= 640)
    }
}

// MARK: - 4. In-Process CollectorBackend & QueueStateReader Tests

private final class MockWatcherHandle: CollectorWatcherHandle, @unchecked Sendable {
    private let lock = NSLock()
    let id: Int
    var syncNowCount = 0
    var doctorCount = 0
    var stopCalls: [Bool] = []
    var stopExecutedOnMainThread: [Bool] = []
    let callbacks: CollectorWatchCallbacks
    private let stopGate: DispatchSemaphore?
    private let onEvent: (@Sendable (String) -> Void)?

    init(
        id: Int = 0,
        callbacks: CollectorWatchCallbacks,
        stopGate: DispatchSemaphore? = nil,
        onEvent: (@Sendable (String) -> Void)? = nil
    ) {
        self.id = id
        self.callbacks = callbacks
        self.stopGate = stopGate
        self.onEvent = onEvent
    }

    func syncNow() async throws -> SyncReport {
        lock.withLock { syncNowCount += 1 }
        return SyncReport(
            collected: CollectReport(
                records_extracted: 12,
                blobs_staged: 3,
                shards_scanned: 2,
                shards_skipped: 1,
                batch_file: nil
            ),
            batches_delivered: 1
        )
    }

    func doctor() async throws -> DoctorReport {
        lock.withLock { doctorCount += 1 }
        return DoctorReport(
            wechat_dir: "/tmp/mock-wx",
            shards_found: 4,
            shards_decrypted: 4,
            v2_key_detected: true,
            xor_tail_key: 0x5A,
            errors: []
        )
    }

    func stop(waitForExit: Bool) {
        let onMain = Thread.isMainThread
        lock.withLock {
            stopCalls.append(waitForExit)
            stopExecutedOnMainThread.append(onMain)
        }
        onEvent?("stop-begin:\(id):wait=\(waitForExit)")
        if waitForExit, let gate = stopGate {
            gate.wait()
        }
        onEvent?("stop-end:\(id)")
    }
}

private final class MockCollectorBackend: CollectorBackend, @unchecked Sendable {
    private let lock = NSLock()
    var oneShotDoctorCount = 0
    var oneShotSyncCount = 0
    var startWatcherCount = 0
    var lastDoctorKeyHex: String?
    var lastSyncKeyHex: String?
    var lastWatchConfig: CollectorRunConfig?
    var lastHandle: MockWatcherHandle?
    var events: [String] = []
    var nextStopGate: DispatchSemaphore?
    var syncProgressScript: [CollectorProgressUpdate] = []
    var onEachSyncProgressDispatched: (@MainActor @Sendable () -> Void)?
    var nextSyncReport: SyncReport?
    var nextSyncError: Error?
    var nextDoctorReport: DoctorReport?

    func recordEvent(_ event: String) {
        lock.withLock { events.append(event) }
    }

    func snapshotEvents() -> [String] {
        lock.withLock { events }
    }

    func runDoctor(
        wechatDir: String,
        wxid: String,
        account: String,
        keyHex: String?
    ) async throws -> DoctorReport {
        let custom: DoctorReport? = lock.withLock {
            oneShotDoctorCount += 1
            lastDoctorKeyHex = keyHex
            let rep = nextDoctorReport
            nextDoctorReport = nil
            return rep
        }
        if let custom {
            return custom
        }
        return DoctorReport(
            wechat_dir: wechatDir,
            shards_found: 2,
            shards_decrypted: 2,
            v2_key_detected: true,
            xor_tail_key: 0x2A,
            errors: []
        )
    }

    func runSyncOnce(
        config: CollectorRunConfig,
        onLog: (@Sendable (LogLevel, String, String) -> Void)?,
        onProgress: (@Sendable (CollectorProgressUpdate) -> Void)?
    ) async throws -> SyncReport {
        let (script, observer, customReport, customError): ([CollectorProgressUpdate], (@MainActor @Sendable () -> Void)?, SyncReport?, Error?) = lock.withLock {
            oneShotSyncCount += 1
            lastSyncKeyHex = config.keyHex
            let rep = nextSyncReport
            nextSyncReport = nil
            let err = nextSyncError
            nextSyncError = nil
            return (syncProgressScript, onEachSyncProgressDispatched, rep, err)
        }
        for update in script {
            onProgress?(update)
            // Let the enqueued `@MainActor` progress handler execute deterministically.
            await Task.yield()
            await MainActor.run {
                observer?()
            }
        }
        if let customError {
            throw customError
        }
        if let customReport {
            return customReport
        }
        return SyncReport(
            collected: CollectReport(
                records_extracted: 5,
                blobs_staged: 1,
                shards_scanned: 1,
                shards_skipped: 0,
                batch_file: nil
            ),
            batches_delivered: 1
        )
    }

    func startWatcher(
        config: CollectorRunConfig,
        callbacks: CollectorWatchCallbacks
    ) async throws -> any CollectorWatcherHandle {
        let (id, gate): (Int, DispatchSemaphore?) = lock.withLock {
            startWatcherCount += 1
            lastWatchConfig = config
            let g = nextStopGate
            nextStopGate = nil
            events.append("start:\(startWatcherCount)")
            return (startWatcherCount, g)
        }
        let handle = MockWatcherHandle(
            id: id,
            callbacks: callbacks,
            stopGate: gate,
            onEvent: { [weak self] ev in self?.recordEvent(ev) }
        )
        lock.withLock {
            lastHandle = handle
        }
        callbacks.onStatus(
            WatchStatusLine(
                type: "ready",
                ts_ms: 1_765_936_800_000,
                message_shards: 4,
                media_shards: 1,
                pending_media: 0,
                pending_voices: 0,
                spool: MemorySpoolStatus(
                    mem_bytes: 1_048_576,
                    max_mem_bytes: 67_108_864,
                    pending_records: 0,
                    pending_blobs: 0,
                    has_disk_spillover: false,
                    delivered_records_total: 0,
                    delivered_blobs_total: 0,
                    spills_total: 0,
                    recalls_captured_total: 0,
                    last_error: nil
                ),
                flush: nil,
                last_catchup_sync_ms: nil,
                catchup_syncs: 0,
                catchup_error: nil,
                watch_mode: "fsevents"
            )
        )
        return handle
    }
}

@Suite("In-Process CollectorBridge & QueueStateReader")
@MainActor
struct CollectorBridgeAndQueueTests {
    @Test("SyncManager routes doctor & sync through active watcher and falls back to one-shot when stopped")
    func inProcessWatcherAndFallback() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-swift-test-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        let mock = MockCollectorBackend()
        let m = SyncManager(skipAutoStart: true, backend: mock)
        m.config = AppConfig(
            apiBaseURL: "http://127.0.0.1:9",
            wechatDir: wxDir.path,
            wxid: "wxid_mock",
            account: "demo",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: true
        )
        m.hasSavedConfigFile = true

        // 1. Start watcher and wait for ready callback.
        m.startRealtimeWatcher()
        for _ in 0 ..< 40 where !m.realtimeRunning {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(m.realtimeRunning)
        #expect(mock.startWatcherCount == 1)
        #expect(m.realtimeMessageShards == 4)
        #expect(m.realtimeWatchMode == "fsevents")

        // 2. Doctor and sync delegate to the live watcher (warm key cache).
        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(m.doctorReport?.shards_decrypted == 4)
        #expect(mock.lastHandle?.doctorCount == 1)
        #expect(mock.oneShotDoctorCount == 0)

        await m.performSync(trigger: .manual)
        #expect(mock.lastHandle?.syncNowCount == 1)
        #expect(mock.oneShotSyncCount == 0)
        #expect(m.history.first?.recordsExtracted == 12)
        #expect(m.history.first?.batchesDelivered == 1)
        #expect(m.syncDoneFlash)

        // Watcher's immediate "catchup" status echo for that manual syncNow() must not add a duplicate log.
        let emptySpool = MemorySpoolStatus(
            mem_bytes: 0,
            max_mem_bytes: 67_108_864,
            pending_records: 0,
            pending_blobs: 0,
            has_disk_spillover: false,
            delivered_records_total: 0,
            delivered_blobs_total: 0,
            spills_total: 0,
            recalls_captured_total: 0,
            last_error: nil
        )
        m.handleWatchStatus(
            WatchStatusLine(
                type: "catchup",
                ts_ms: 1_765_936_900_000,
                message_shards: 4,
                media_shards: 1,
                pending_media: 0,
                pending_voices: 0,
                spool: emptySpool,
                flush: nil,
                last_catchup_sync_ms: 1_765_936_900_000,
                catchup_syncs: 1,
                catchup_error: nil,
                watch_mode: "fsevents"
            )
        )
        #expect(!m.logEntries.contains(where: { $0.message.contains("进程内定期补同步完成") }))
        #expect(m.realtimeCatchupSyncs == 1)

        m.handleWatchStatus(
            WatchStatusLine(
                type: "catchup",
                ts_ms: 1_765_937_500_000,
                message_shards: 4,
                media_shards: 1,
                pending_media: 0,
                pending_voices: 0,
                spool: emptySpool,
                flush: nil,
                last_catchup_sync_ms: 1_765_937_500_000,
                catchup_syncs: 2,
                catchup_error: nil,
                watch_mode: "fsevents"
            )
        )
        #expect(m.logEntries.contains(where: { $0.message.contains("进程内定期补同步完成") }))
        #expect(m.realtimeCatchupSyncs == 2)

        // 3. Stop watcher gracefully and verify fallback to one-shot backend calls.
        m.stopRealtimeWatcher(waitForExit: true)
        #expect(!m.realtimeRunning)
        #expect(mock.lastHandle?.stopCalls == [true])

        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.oneShotDoctorCount == 1)
        #expect(m.doctorReport?.shards_decrypted == 2)

        await m.performSync(trigger: .manual)
        #expect(mock.oneShotSyncCount == 1)
        #expect(m.history.first?.recordsExtracted == 5)
    }

    @Test("QueueStateReader parses outbox, staged blobs, state.json, and split pending_upgrades.json")
    func queueStateReaderParsesSpool() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-queue-test-\(UUID().uuidString)")
        let outbox = tmp.appendingPathComponent("outbox")
        let staged = tmp.appendingPathComponent("staged/ab")
        try fm.createDirectory(at: outbox, withIntermediateDirectories: true)
        try fm.createDirectory(at: staged, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: tmp) }

        try Data("{\"a\":1}\n".utf8).write(to: outbox.appendingPathComponent("batch-001.jsonl"))
        try Data(repeating: 0xAB, count: 128).write(to: staged.appendingPathComponent("abcdef"))
        let stateJSON = """
        {"source_batch":"b1","shard_stamps":{"m0":{},"m1":{}},"cursors":{"c0":{}}}
        """
        try Data(stateJSON.utf8).write(to: tmp.appendingPathComponent("state.json"))
        let upgradesJSON = """
        [{"msg_key":"k1","room_id":"r1","role":"image","media_md5":"0123456789abcdef","current_quality":"thumb","expires_ms":1000}]
        """
        try Data(upgradesJSON.utf8).write(to: tmp.appendingPathComponent("pending_upgrades.json"))

        let reader = QueueStateReader()
        let snap = await reader.readSnapshot(spoolPath: tmp.path)
        #expect(snap.outboxBatches.count == 1)
        #expect(snap.outboxBatches.first?.name == "batch-001.jsonl")
        #expect(snap.stagedFileCount == 1)
        #expect(snap.stagedTotalBytes == 128)
        #expect(snap.shardStampCount == 2)
        #expect(snap.cursorCount == 1)
        #expect(snap.pendingUpgrades.count == 1)
        #expect(snap.pendingUpgrades.first?.media_md5 == "0123456789abcdef")

        let cachedSnap = await reader.readSnapshot(spoolPath: tmp.path)
        #expect(cachedSnap == snap)
    }

    @Test("restartRealtimeWatcher waits off-main for old watcher exit and honors superseded generation")
    func restartWaitsForOldWatcherExitAndHonorsGeneration() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-restart-test-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        let mock = MockCollectorBackend()
        let firstGate = DispatchSemaphore(value: 0)
        mock.nextStopGate = firstGate

        let m = SyncManager(skipAutoStart: true, backend: mock)
        m.config = AppConfig(
            apiBaseURL: "http://127.0.0.1:9",
            wechatDir: wxDir.path,
            wxid: "wxid_mock",
            account: "demo",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: true
        )
        m.hasSavedConfigFile = true

        m.startRealtimeWatcher()
        for _ in 0 ..< 40 where !m.realtimeRunning {
            try await Task.sleep(for: .milliseconds(15))
        }
        let handle1 = try #require(mock.lastHandle)
        #expect(handle1.id == 1)

        m.restartRealtimeWatcher()
        m.restartRealtimeWatcher()
        for _ in 0 ..< 40 where !mock.snapshotEvents().contains("stop-begin:1:wait=true") {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(handle1.stopCalls == [true])
        #expect(handle1.stopExecutedOnMainThread == [false])
        #expect(mock.startWatcherCount == 1)

        let secondGate = DispatchSemaphore(value: 0)
        mock.nextStopGate = secondGate
        firstGate.signal()

        for _ in 0 ..< 60 where !m.realtimeRunning || mock.startWatcherCount < 2 {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.startWatcherCount == 2)
        #expect(mock.snapshotEvents() == [
            "start:1",
            "stop-begin:1:wait=true",
            "stop-end:1",
            "start:2",
        ])

        m.restartRealtimeWatcher()
        for _ in 0 ..< 40 where !mock.snapshotEvents().contains("stop-begin:2:wait=true") {
            try await Task.sleep(for: .milliseconds(15))
        }
        m.stopRealtimeWatcher(waitForExit: false)
        secondGate.signal()
        try await Task.sleep(for: .milliseconds(80))

        #expect(!m.realtimeRunning)
        #expect(mock.startWatcherCount == 2)
        #expect(mock.snapshotEvents() == [
            "start:1",
            "stop-begin:1:wait=true",
            "stop-end:1",
            "start:2",
            "stop-begin:2:wait=true",
            "stop-end:2",
        ])
    }

    @Test("SyncManager forwards native Keychain WeChat keyHex and 30s idlePollMs default into collector calls")
    func nativeWeChatKeyForwardingAndIdlePollDefault() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-key-test-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        #expect(KeychainStore.loadWeChatKey(account: "   ") == nil)

        let expectedHex = String(repeating: "a", count: 64)
        let mock = MockCollectorBackend()
        let m = SyncManager(
            skipAutoStart: true,
            backend: mock,
            wechatKeyLoader: { acct in acct == "demo" ? "  \(expectedHex)\n" : nil }
        )
        m.config = AppConfig(
            apiBaseURL: "http://127.0.0.1:9",
            wechatDir: wxDir.path,
            wxid: "wxid_mock",
            account: "demo",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 1800,
            autoSyncEnabled: true,
            realtimeEnabled: true
        )
        m.hasSavedConfigFile = true

        m.startRealtimeWatcher()
        for _ in 0 ..< 40 where !m.realtimeRunning {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastWatchConfig?.keyHex == expectedHex)
        #expect(mock.lastWatchConfig?.idlePollMs == 30_000)

        m.stopRealtimeWatcher(waitForExit: true)
        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastDoctorKeyHex == expectedHex)

        await m.performSync(trigger: .manual)
        #expect(mock.lastSyncKeyHex == expectedHex)

        m.config.account = "missing-acct"
        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastDoctorKeyHex == nil)
    }

    @Test("Watcher unexpected exit keeps global status healthy and escalates consecutive exits to ERROR")
    func watcherUnexpectedExitPolicy() {
        let m = makeConfiguredManager()
        m.watchGeneration = 7
        m.handleWatcherExited(generation: 7, errorMessage: "broken pipe")
        #expect(m.appStatus == .healthy)
        #expect(m.logEntries.first?.level == .warn)

        m.handleWatcherExited(generation: 7, errorMessage: "broken pipe again")
        #expect(m.appStatus == .healthy)
        #expect(m.logEntries.first?.level == .error)
    }

    @Test("SyncStepStage ordering and step notes match real Rust incremental and backfill pipelines")
    func syncStepOrderAndNotesMatchRealPipeline() {
        #expect(SyncStepStage.orderedSteps(isBackfill: false) == [.cursor, .extract, .media, .ack])
        #expect(SyncStepStage.orderedSteps(isBackfill: true) == [.cursor, .media, .batches, .ack])

        let base = SyncProgress(kind: .manual, startedAt: Date())

        // Incremental extract uses real shard counts + extracted record total (no fake denominator).
        let extracting = base.applying(
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .extract,
                fraction: 0.29,
                trackedTables: 46,
                completedShards: 4,
                totalShards: 12,
                extractedRecords: 1240,
                completedMedia: 0,
                totalMedia: 8,
                uploadedMediaBytes: 0,
                totalMediaBytes: 0,
                completedBatches: 0,
                totalBatches: 0
            )
        )
        #expect(extracting.percent == 29)
        #expect(extracting.stepNote(for: .cursor, trackedTables: 0) == "46 张表")
        #expect(extracting.stepNote(for: .extract, trackedTables: 0) == "1,240 条 · 4/12 分片")
        #expect(extracting.stepNote(for: .media, trackedTables: 0) == "8 个")

        // Single large video chunked upload shows MB progress.
        let bigVideo = base.applying(
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .media,
                fraction: 0.65,
                trackedTables: 46,
                completedShards: 12,
                totalShards: 12,
                extractedRecords: 1240,
                completedMedia: 0,
                totalMedia: 1,
                uploadedMediaBytes: 24_000_000,
                totalMediaBytes: 64_000_000,
                completedBatches: 0,
                totalBatches: 0
            )
        )
        #expect(bigVideo.stepNote(for: .extract, trackedTables: 0) == "1,240 条")
        #expect(bigVideo.stepNote(for: .media, trackedTables: 0) == "24.0 / 64.0 MB")

        // Zero-media Ack marks media cleanly as "无需上传".
        let zeroMediaAck = base.applying(
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .ack,
                fraction: 0.92,
                trackedTables: 46,
                completedShards: 12,
                totalShards: 12,
                extractedRecords: 12,
                completedMedia: 0,
                totalMedia: 0,
                uploadedMediaBytes: 0,
                totalMediaBytes: 0,
                completedBatches: 0,
                totalBatches: 0
            )
        )
        #expect(zeroMediaAck.stepNote(for: .media, trackedTables: 0) == "无需上传")
        #expect(zeroMediaAck.stepNote(for: .ack, trackedTables: 0) == "等待回执")

        // Backfill reports media before batches and renders cleanly offscreen in Light & Dark.
        let backfill = base.applying(
            CollectorProgressUpdate(
                isBackfill: true,
                stage: .batches,
                fraction: 0.72,
                trackedTables: 0,
                completedShards: 0,
                totalShards: 0,
                extractedRecords: 0,
                completedMedia: 3,
                totalMedia: 3,
                uploadedMediaBytes: 5_000_000,
                totalMediaBytes: 5_000_000,
                completedBatches: 2,
                totalBatches: 5
            )
        )
        #expect(backfill.isBackfill)
        #expect(backfill.liveTitle == "补传积压数据")
        #expect(backfill.stepNote(for: .cursor, trackedTables: 0) == "5 批待传")
        #expect(backfill.stepNote(for: .media, trackedTables: 0) == "3 / 3 个")
        #expect(backfill.stepNote(for: .batches, trackedTables: 0) == "2 / 5 批")

        let m = makeConfiguredManager()
        m.isSyncing = true
        m.activeSyncProgress = backfill
        for dark in [false, true] {
            let rep = renderHeadless(HistoryPage(manager: m), size: NSSize(width: 900, height: 640), dark: dark)
            #expect(rep != nil)
        }
    }

    @Test("Watcher background backfill drives live queue countdown while silent background catchup does not flicker")
    func watcherBackgroundBackfillProgressAndCompletion() async throws {
        let m = makeConfiguredManager()
        m.queue.outboxBatches = [
            OutboxBatchFile(id: "b1", name: "batch-1.jsonl", bytes: 1000, modified: Date()),
            OutboxBatchFile(id: "b2", name: "batch-2.jsonl", bytes: 1000, modified: Date()),
            OutboxBatchFile(id: "b3", name: "batch-3.jsonl", bytes: 1000, modified: Date()),
        ]
        #expect(!m.isSyncing)

        // Silent periodic incremental update when not user-syncing must NOT flip UI to .syncing.
        m.handleSyncProgress(
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .extract,
                fraction: 0.3,
                trackedTables: 10,
                completedShards: 1,
                totalShards: 2,
                extractedRecords: 3,
                completedMedia: 0,
                totalMedia: 0,
                uploadedMediaBytes: 0,
                totalMediaBytes: 0,
                completedBatches: 0,
                totalBatches: 0
            )
        )
        #expect(m.appStatus == .healthy)
        #expect(m.watcherBackfillProgress == nil)

        // Automatic background backfill drives .syncing and decrements remaining queue badge.
        m.handleSyncProgress(
            CollectorProgressUpdate(
                isBackfill: true,
                stage: .batches,
                fraction: 0.65,
                trackedTables: 0,
                completedShards: 0,
                totalShards: 0,
                extractedRecords: 0,
                completedMedia: 2,
                totalMedia: 2,
                uploadedMediaBytes: 2048,
                totalMediaBytes: 2048,
                completedBatches: 1,
                totalBatches: 3
            )
        )
        #expect(m.appStatus.isSyncing)
        #expect(m.remainingBatchCount == 2)
        #expect(m.queueBadgeCount == 2)

        // Flush completion clears background backfill cleanly.
        m.handleWatchStatus(
            WatchStatusLine(
                type: "flush",
                ts_ms: 1_765_936_805_000,
                message_shards: 12,
                media_shards: 2,
                pending_media: 0,
                pending_voices: 0,
                spool: m.realtimeSpool!,
                flush: WatchFlushOutcome(
                    disk_batches_delivered: 3,
                    mem_records_delivered: 0,
                    mem_blobs_delivered: 0,
                    spilled_to_disk: false,
                    error: nil
                ),
                last_catchup_sync_ms: nil,
                catchup_syncs: 0,
                catchup_error: nil,
                watch_mode: "fsevents"
            )
        )
        #expect(m.watcherBackfillProgress == nil)
        #expect(m.appStatus == .healthy)
    }

    @Test("One-shot performSync applies live progress callbacks into activeSyncProgress and resets on finish")
    func performSyncAppliesLiveOneShotProgressUpdates() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-progress-test-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        let mock = MockCollectorBackend()
        mock.syncProgressScript = [
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .cursor,
                fraction: 0.05,
                trackedTables: 22,
                completedShards: 0,
                totalShards: 2,
                extractedRecords: 0,
                completedMedia: 0,
                totalMedia: 0,
                uploadedMediaBytes: 0,
                totalMediaBytes: 0,
                completedBatches: 0,
                totalBatches: 0
            ),
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .extract,
                fraction: 0.50,
                trackedTables: 22,
                completedShards: 2,
                totalShards: 2,
                extractedRecords: 5,
                completedMedia: 0,
                totalMedia: 1,
                uploadedMediaBytes: 0,
                totalMediaBytes: 0,
                completedBatches: 0,
                totalBatches: 0
            ),
            CollectorProgressUpdate(
                isBackfill: false,
                stage: .ack,
                fraction: 0.92,
                trackedTables: 22,
                completedShards: 2,
                totalShards: 2,
                extractedRecords: 5,
                completedMedia: 1,
                totalMedia: 1,
                uploadedMediaBytes: 512,
                totalMediaBytes: 512,
                completedBatches: 0,
                totalBatches: 0
            ),
        ]

        let m = SyncManager(skipAutoStart: true, backend: mock, permissionProbe: { _ in true })
        m.config = AppConfig(
            apiBaseURL: "http://127.0.0.1:9",
            wechatDir: wxDir.path,
            wxid: "wxid_mock",
            account: "demo",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: false
        )
        m.hasSavedConfigFile = true

        var observedStages: [SyncStepStage] = []
        mock.onEachSyncProgressDispatched = {
            if let step = m.activeSyncProgress?.step {
                observedStages.append(step)
            }
        }

        await m.performSync(trigger: .manual)

        #expect(observedStages == [.cursor, .extract, .ack])
        #expect(m.activeSyncProgress == nil)
        #expect(!m.isSyncing)
    }

    @Test("Sync history includes backfilled records and media alongside incremental totals")
    func historyCountsIncludeBackfillRecordsAndMedia() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-backfill-hist-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        let mock = MockCollectorBackend()
        let m = SyncManager(skipAutoStart: true, backend: mock, permissionProbe: { _ in true })
        m.config = AppConfig(
            apiBaseURL: "http://127.0.0.1:9",
            wechatDir: wxDir.path,
            wxid: "wxid_mock",
            account: "demo",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: false
        )
        m.hasSavedConfigFile = true

        // 1. Pure offline backfill (0 new incremental records, 42 backfilled records & 6 blobs across 3 batches).
        mock.nextSyncReport = SyncReport(
            collected: CollectReport(
                records_extracted: 0,
                blobs_staged: 0,
                shards_scanned: 0,
                shards_skipped: 4,
                batch_file: nil
            ),
            batches_delivered: 3,
            backfill_records_delivered: 42,
            backfill_blobs_uploaded: 6
        )
        await m.performSync(trigger: .backfill)
        let backfillEntry = try #require(m.history.first)
        #expect(backfillEntry.recordsExtracted == 42)
        #expect(backfillEntry.blobsStaged == 6)
        #expect(backfillEntry.batchesDelivered == 3)
        #expect(!backfillEntry.isNoChange)
        #expect(backfillEntry.summary == "42 条记录，6 个媒体")

        // 2. Combined backfill + incremental sync sums both phases accurately.
        mock.nextSyncReport = SyncReport(
            collected: CollectReport(
                records_extracted: 5,
                blobs_staged: 1,
                shards_scanned: 1,
                shards_skipped: 3,
                batch_file: nil
            ),
            batches_delivered: 5,
            backfill_records_delivered: 10,
            backfill_blobs_uploaded: 2
        )
        await m.performSync(trigger: .manual)
        let combinedEntry = try #require(m.history.first)
        #expect(combinedEntry.recordsExtracted == 15)
        #expect(combinedEntry.blobsStaged == 3)
        #expect(combinedEntry.batchesDelivered == 5)
        #expect(combinedEntry.summary == "15 条记录，3 个媒体")
    }

    @Test("Local SQLite read failures do not mark server offline or turn next manual sync into recovery")
    func localDbFailureDoesNotTriggerOfflineOrRecovery() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("wx-db-local-err-\(UUID().uuidString)")
        let wxDir = tmp.appendingPathComponent("wx")
        let dbStorage = wxDir.appendingPathComponent("db_storage")
        let spoolDir = tmp.appendingPathComponent("spool")
        try fm.createDirectory(at: dbStorage, withIntermediateDirectories: true)
        try fm.createDirectory(at: spoolDir, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dbStorage.appendingPathComponent("marker"))
        defer { try? fm.removeItem(at: tmp) }

        let mock = MockCollectorBackend()
        let okStatus = RemoteStatus(
            archive_uid: "uid-test",
            account: "default",
            messages: 100,
            contacts: 10,
            blobs_present: 5,
            blobs_missing: 0,
            blobs_purged: 0,
            articles_total: 0,
            articles_pending: 0,
            moments: 0,
            statements: 0,
            index_dirty: 0,
            last_message_ts: nil,
            last_verify_ms: nil,
            last_backup_ms: nil,
            corrupt_blobs: 0
        )
        let cfg = AppConfig(
            apiBaseURL: "https://wx.example.com",
            wechatDir: wxDir.path,
            wxid: "wxid_test",
            account: "default",
            spoolDir: spoolDir.path,
            syncIntervalSeconds: 300,
            autoSyncEnabled: false,
            realtimeEnabled: false,
            pureMemoryMode: true,
            maxMemorySpoolMiB: 64,
            spillAfterSeconds: 60,
            flushIntervalSeconds: 5
        )
        let m = SyncManager(
            skipAutoStart: true,
            backend: mock,
            permissionProbe: { _ in true },
            connectionTester: { _, _ in
                ConnectionTestResult(
                    succeeded: true,
                    httpStatus: 200,
                    latencyMs: 8,
                    title: "连接成功",
                    testedAt: Date(),
                    remoteStatus: okStatus
                )
            }
        )
        m.config = cfg
        m.apiToken = "tok"
        m.hasFullDiskAccess = true
        m.hasSavedConfigFile = true
        m.remoteStatus = okStatus

        // 1. Local WeChat DB read failure must NOT mark appStatus as .offline or set offlineSince.
        mock.nextSyncError = CollectorBridgeError.collectorFailed(
            "failed to read message_0.db: database disk image is malformed"
        )
        await m.performSync(trigger: .manual)
        #expect(m.phase == .failed("failed to read message_0.db: database disk image is malformed"))
        #expect(m.offlineSince == nil)
        #expect(!m.appStatus.isOffline)
        #expect(m.history.first?.success == false)
        #expect(m.history.first?.trigger == .manual)
        #expect(m.logEntries.first(where: { $0.level == .error })?.module == "sync")

        // 2. Clicking sync again must stay .manual (NOT .recovery).
        m.triggerSyncOrRetry()
        for _ in 0 ..< 50 where m.history.count < 2 {
            try? await Task.sleep(for: .milliseconds(20))
        }
        let nextEntry = try #require(m.history.first)
        #expect(nextEntry.success == true)
        #expect(nextEntry.trigger == .manual)

        // 3. Remote HTTPS delivery failure MUST still mark appStatus as .offline and set offlineSince.
        mock.nextSyncError = CollectorBridgeError.collectorFailed(
            "HTTPS sync failed; persisted batch to local disk spool for retry: POST /api/sync/ingest-stream failed with HTTP 502 Bad Gateway"
        )
        let failPingManager = SyncManager(
            skipAutoStart: true,
            backend: mock,
            permissionProbe: { _ in true },
            connectionTester: { _, _ in
                ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 502,
                    latencyMs: 25,
                    title: "HTTP 502 · 服务异常",
                    testedAt: Date(),
                    remoteStatus: nil
                )
            }
        )
        failPingManager.config = cfg
        failPingManager.apiToken = "tok"
        failPingManager.hasFullDiskAccess = true
        failPingManager.hasSavedConfigFile = true
        await failPingManager.performSync(trigger: .manual)
        #expect(failPingManager.offlineSince != nil)
        #expect(failPingManager.appStatus.isOffline)
        #expect(failPingManager.logEntries.first(where: { $0.level == .error })?.module == "push")
    }

    @Test("runDoctor logs missing V2 AES key as ERROR instead of reporting pass")
    func doctorLogsMissingV2KeyAsError() async throws {
        let mock = MockCollectorBackend()
        mock.nextDoctorReport = DoctorReport(
            wechat_dir: "/tmp/wx",
            shards_found: 2,
            shards_decrypted: 2,
            v2_key_detected: false,
            xor_tail_key: 0x2A,
            errors: []
        )
        let m = SyncManager(skipAutoStart: true, backend: mock, permissionProbe: { _ in true })
        m.config.wechatDir = "/tmp/wx"
        m.config.wxid = "wxid_demo"

        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(m.doctorFailureCount == 1)
        #expect(m.logEntries.contains(where: { $0.level == .error && $0.message.contains("V2 AES") }))
        #expect(!m.logEntries.contains(where: { $0.message.contains("自检通过") }))
    }
}

// MARK: - 5. Design Audit Wave 1 & Wave 2 Regression Tests

@Suite("Design Audit Wave 1 & 2 Behavior")
@MainActor
struct DesignAuditWaveTests {
    @Test("makeCollectorRunConfig forwards pureMemoryMode accurately for true and false")
    func collectorRunConfigForwardsPureMemoryMode() {
        let m = makeConfiguredManager()
        m.config.pureMemoryMode = true
        #expect(m.makeCollectorRunConfig(catchupIntervalSeconds: 600).pureMemoryMode == true)

        m.config.pureMemoryMode = false
        #expect(m.makeCollectorRunConfig(catchupIntervalSeconds: 600).pureMemoryMode == false)

        // Headless smoke render of QueuePage in disk-first mode.
        let rep = renderHeadless(QueuePage(manager: m), size: NSSize(width: 900, height: 640), dark: false)
        #expect(rep != nil)
    }

    @Test("clearStaleRealtimeErrors clears watcher errors and paused state ignores stale spool error")
    func staleRealtimeErrorsClearedAndIgnoredWhenStopped() {
        let m = makeConfiguredManager()
        m.realtimeError = "401 · Token 无效"
        m.realtimeCatchupError = "The request timed out."
        m.realtimeSpool?.last_error = "HTTP 503 Service Unavailable"

        // When realtime is disabled and stopped, stale realtimeSpool.last_error must not pollute auth/offline detection.
        m.realtimeError = nil
        m.realtimeCatchupError = nil
        m.config.realtimeEnabled = false
        m.realtimeRunning = false
        #expect(m.detectedAuthErrorCode == nil)
        #expect(m.detectedOfflineReason == nil)

        // When realtime is active, spool error is visible until cleared explicitly.
        m.config.realtimeEnabled = true
        m.realtimeRunning = true
        m.realtimeError = "connection refused"
        m.realtimeCatchupError = "timeout"
        #expect(m.detectedAuthErrorCode == 503)

        m.clearStaleRealtimeErrors()
        #expect(m.realtimeError == nil)
        #expect(m.realtimeCatchupError == nil)
        #expect(m.realtimeSpool?.last_error == nil)
        #expect(m.detectedAuthErrorCode == nil)
        #expect(m.detectedOfflineReason == nil)
    }

    @Test("ServerVerificationOutcome highlights Token only on 401 and never on 503")
    func serverOutcomeTokenHighlightRules() {
        #expect(ServerVerificationOutcome.unauthorized401.highlightsToken == true)
        #expect(ServerVerificationOutcome.unavailable503.highlightsToken == false)
        #expect(ServerVerificationOutcome.unavailable503.highlightsURL == false)
        #expect(ServerVerificationOutcome.timeout.highlightsToken == false)
        #expect(ServerVerificationOutcome.timeout.highlightsURL == true)
        #expect(ServerVerificationOutcome.badURL.highlightsURL == true)
    }

    @Test("detectAuthErrorCode matches relaxed 401/503 diagnostics and ignores unrelated numbers")
    func detectAuthErrorCodeRelaxedAndSafe() {
        #expect(SyncManager.detectAuthErrorCode(in: "HTTP 401 Unauthorized") == 401)
        #expect(SyncManager.detectAuthErrorCode(in: "status: 401") == 401)
        #expect(SyncManager.detectAuthErrorCode(in: "401 · Token 无效") == 401)
        #expect(SyncManager.detectAuthErrorCode(in: "401，鉴权失败") == 401)
        #expect(SyncManager.detectAuthErrorCode(in: "token rejected with 401") == 401)

        #expect(SyncManager.detectAuthErrorCode(in: "HTTP 503") == 503)
        #expect(SyncManager.detectAuthErrorCode(in: "status=503") == 503)
        #expect(SyncManager.detectAuthErrorCode(in: "503 · 同步接口未开启") == 503)
        #expect(SyncManager.detectAuthErrorCode(in: "503 sync disabled") == 503)

        #expect(SyncManager.detectAuthErrorCode(in: "synced 4010 records") == nil)
        #expect(SyncManager.detectAuthErrorCode(in: "delivered 503 records in batch") == nil)
        #expect(SyncManager.detectAuthErrorCode(in: "processed 401 messages") == nil)
    }

    @Test("pendingFDARelaunchOnboarding mark and consume lifecycle persists and clears cleanly")
    func pendingFDARelaunchLifecycle() {
        let m = makeConfiguredManager()
        defer { m.consumePendingFDARelaunchOnboarding() }

        m.consumePendingFDARelaunchOnboarding()
        #expect(!m.hasPendingFDARelaunchOnboarding)

        m.markPendingFDARelaunchOnboarding()
        #expect(m.hasPendingFDARelaunchOnboarding)

        m.consumePendingFDARelaunchOnboarding()
        #expect(!m.hasPendingFDARelaunchOnboarding)
    }

    @Test("nextCatchupDate anchors to realtimeLastCatchupDate or realtimeStartedAt instead of lastSyncDate")
    func nextCatchupDateAnchorStability() {
        let m = makeConfiguredManager()
        m.config.autoSyncEnabled = true
        m.config.syncIntervalSeconds = 600
        m.realtimeRunning = true
        m.nextSyncDate = nil

        let startedAt = Date(timeIntervalSince1970: 1_765_936_000)
        let manualSyncAt = startedAt.addingTimeInterval(180)
        m.realtimeStartedAt = startedAt
        m.realtimeLastCatchupDate = nil
        m.lastSyncDate = manualSyncAt
        #expect(m.nextCatchupDate == startedAt.addingTimeInterval(600))

        let catchupAt = startedAt.addingTimeInterval(600)
        m.realtimeLastCatchupDate = catchupAt
        m.lastSyncDate = catchupAt.addingTimeInterval(120)
        #expect(m.nextCatchupDate == catchupAt.addingTimeInterval(600))
    }

    @Test("Diagnostics checks 503 skips Sync Token, unmasks syncing errors, avoids lastSyncDate fallback, and checks xor_tail_key")
    func diagnosticsChecklistAccuracy() async throws {
        let m = makeConfiguredManager()

        // 1. HTTP 503 marks Sync Token as .skipped ("未检查"), NOT .ok, even while syncing.
        m.remoteHTTPStatus = 503
        m.remoteError = "503 · 服务端未开启同步接口"
        m.remoteLatencyMs = 24
        m.isSyncing = true
        m.activeSyncStartedAt = Date()
        m.lastSuccessfulPushDate = nil
        m.lastSyncDate = Date()

        let rows503 = DiagnosticsPage.makeConnectionRows(for: m)
        let hostRow = try #require(rows503.first { $0.id == "host" })
        let tokenRow = try #require(rows503.first { $0.id == "token" })
        let apiRow = try #require(rows503.first { $0.id == "api" })
        let pushRow = try #require(rows503.first { $0.id == "last-push" })

        #expect(hostRow.state == .ok)
        #expect(tokenRow.state == .skipped)
        #expect(tokenRow.value == "未检查")
        #expect(apiRow.state == .bad)
        #expect(apiRow.value == "503 未开启")
        #expect(pushRow.state == .skipped)
        #expect(pushRow.value == "尚未推送")

        // 2. Progressive re-check never shows stale rows above "检查中" and stops at earlier failed step.
        m.connectionRunningStep = 0
        let runningStep0 = DiagnosticsPage.makeConnectionRows(for: m)
        #expect(runningStep0[0].state == .running)
        #expect(runningStep0[1].value == "等待")
        #expect(runningStep0[2].value == "等待")

        m.remoteHTTPStatus = nil
        m.remoteError = "连接超时"
        m.connectionRunningStep = 2
        let blockedAfterFail = DiagnosticsPage.makeConnectionRows(for: m)
        #expect(blockedAfterFail[0].state == .bad)
        #expect(blockedAfterFail[2].state != .running)
        m.connectionRunningStep = nil

        // 3. Missing xor_tail_key fails local check and increments doctorFailureCount; multiple errors & v2/fda notes surface.
        m.hasFullDiskAccess = false
        m.doctorReport = DoctorReport(
            wechat_dir: m.config.wechatDir,
            shards_found: 4,
            shards_decrypted: 2,
            v2_key_detected: false,
            xor_tail_key: nil,
            errors: ["message_0.db：hmac check failed", "message_1.db：file is not a database", "contact.db：bad key"]
        )
        #expect(m.doctorFailureCount == 5)
        let docRows = DiagnosticsPage.makeDoctorRows(for: m)
        let sqlRow = try #require(docRows.first { $0.id == "sql" })
        let v2Row = try #require(docRows.first { $0.id == "v2" })
        let xorRow = try #require(docRows.first { $0.id == "xor" })
        let fdaRow = try #require(docRows.first { $0.id == "fda" })

        #expect(sqlRow.state == .bad)
        #expect(sqlRow.note?.contains("message_0.db") == true)
        #expect(sqlRow.note?.contains("message_1.db") == true)
        #expect(sqlRow.note?.contains("另有 1 项错误") == true)
        #expect(v2Row.state == .bad)
        #expect(v2Row.note != nil)
        #expect(xorRow.state == .bad)
        #expect(xorRow.value == "未找到")
        #expect(xorRow.note != nil)
        #expect(fdaRow.state == .bad)
        #expect(fdaRow.note != nil)
    }

    @Test("Onboarding Step 1 blocks proceeding without wxid and distinguishes FDA-granted missing account")
    func onboardingStep1RequiresWeChatAccount() {
        let m = makeConfiguredManager()
        m.hasFullDiskAccess = true
        m.wechatVersion = "4.2.1"
        m.config.wxid = ""
        #expect(!OnboardingWindowView.canProceedStep1(for: m))
        #expect(
            OnboardingWindowView.step1PermissionStatusText(for: m, recheckTimestamp: nil)
                == "已授权，但尚未检测到微信账号目录"
        )

        m.config.wxid = "wxid_test1234"
        m.config.wechatDir = "   "
        #expect(!OnboardingWindowView.canProceedStep1(for: m))

        m.config.wechatDir = "/tmp/wxid_test1234"
        #expect(OnboardingWindowView.canProceedStep1(for: m))
        #expect(OnboardingWindowView.step1PermissionStatusText(for: m, recheckTimestamp: nil) == "已授权")

        m.hasFullDiskAccess = false
        #expect(!OnboardingWindowView.canProceedStep1(for: m))

        for step in 1 ... 3 {
            let rep = renderHeadless(
                OnboardingWindowView(manager: m, initialStep: step, onDismiss: {}, onFinishAndShowPanel: {}),
                size: NSSize(width: 640, height: 434),
                dark: step == 2
            )
            #expect(rep != nil)
        }
    }

    @Test("HistoryPage blanks zero count cells and separates empty history from empty filter")
    func historyZeroBlankingAndEmptyMessages() {
        let zeroRecords = SyncHistoryEntry(
            timestamp: Date(),
            trigger: .manual,
            durationSeconds: 0.4,
            recordsExtracted: 0,
            blobsStaged: 3,
            batchesDelivered: 0,
            success: true,
            summary: "3 个媒体",
            isNoChange: false
        )
        let cells = HistoryPage.formattedCountCells(for: zeroRecords)
        #expect(cells.records == "")
        #expect(cells.media == "3")
        #expect(cells.batches == "")

        let normal = SyncHistoryEntry(
            timestamp: Date(),
            trigger: .scheduled,
            durationSeconds: 1.5,
            recordsExtracted: 42,
            blobsStaged: 0,
            batchesDelivered: 2,
            success: true,
            summary: "42 条记录",
            isNoChange: false
        )
        let normalCells = HistoryPage.formattedCountCells(for: normal)
        #expect(normalCells.records == "42")
        #expect(normalCells.media == "")
        #expect(normalCells.batches == "2")

        #expect(HistoryPage.emptyStateMessage(totalHistoryCount: 0) == "首次同步完成后，记录会显示在这里")
        #expect(HistoryPage.emptyStateMessage(totalHistoryCount: 5) == "当前筛选条件下暂无同步记录")
    }
}
