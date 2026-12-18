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
        mem_bytes: 3_355_443,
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

// MARK: - 1. AppHealth State Machine & Derived Counters

@Suite("AppHealth & SyncManager State")
@MainActor
struct AppHealthStateTests {
    @Test("Healthy state when permissions, config, and server are all OK")
    func healthyBaseline() {
        let m = makeConfiguredManager()
        #expect(m.appHealth == .healthy)
        #expect(!m.needsInitialSetup)
        #expect(!m.hasBacklog)
        #expect(m.queueBadgeCount == 0)
        #expect(m.diagnosticsBadgeCount == 0)
    }

    @Test("Syncing state takes highest priority over healthy or error states")
    func syncingOverrides() {
        let m = makeConfiguredManager()
        m.isSyncing = true
        m.activeSyncTrigger = .manual
        m.activeSyncStartedAt = Date()
        m.remoteHTTPStatus = 401

        if case .syncing(let progress) = m.appHealth {
            #expect(progress.trigger == .manual)
        } else {
            Issue.record("Expected .syncing, got \(m.appHealth)")
        }
    }

    @Test("Setup required reasons resolve in deterministic order")
    func setupRequiredReasons() {
        let m = makeConfiguredManager()
        m.hasFullDiskAccess = false
        #expect(m.appHealth == .setupRequired(reason: .missingFullDiskAccess))

        m.hasFullDiskAccess = true
        m.config.apiBaseURL = "   "
        #expect(m.appHealth == .setupRequired(reason: .missingServer))

        m.config.apiBaseURL = "https://archive.example.com"
        m.config.wxid = ""
        #expect(m.appHealth == .setupRequired(reason: .missingWeChatAccount))
    }

    @Test("Auth errors (401 / 503) surface as authError and increment diagnostics badge")
    func authErrorDetection() {
        let m = makeConfiguredManager()
        m.remoteHTTPStatus = 401
        m.remoteError = "401 · Token 无效或已吊销"

        if case .authError(let code, _, _) = m.appHealth {
            #expect(code == 401)
        } else {
            Issue.record("Expected .authError(401), got \(m.appHealth)")
        }
        #expect(m.diagnosticsBadgeCount == 1)

        // Doctor error stacks on top of authError badge count.
        m.doctorReport = DoctorReport(
            wechat_dir: m.config.wechatDir,
            shards_found: 12,
            shards_decrypted: 11,
            v2_key_detected: true,
            xor_tail_key: 0x2A,
            errors: ["message_3.db：file is not a database"]
        )
        #expect(m.doctorFailureCount == 1)
        #expect(m.diagnosticsBadgeCount == 2)

        // 503 via realtime watcher error string also maps to authError(503).
        m.remoteHTTPStatus = nil
        m.remoteError = nil
        m.realtimeError = "HTTP 503 Service Unavailable"
        if case .authError(let code, _, _) = m.appHealth {
            #expect(code == 503)
        } else {
            Issue.record("Expected .authError(503), got \(m.appHealth)")
        }

        // Arbitrary numbers containing 401/503 in paths, rowids, or sizes must NOT trigger authError.
        m.realtimeError = nil
        m.phase = .failed("failed reading page 401 in wxid_5032/message_0.db (5032 bytes)")
        #expect(!m.appHealth.isAuthError)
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
            subtitle: "ok",
            testedAt: Date(),
            remoteStatus: status
        )

        // Local SQLCipher/keychain failure must survive a healthy /api/sync/status ping.
        m.phase = .failed("WeChat key not found in macOS Keychain")
        m.offlineSince = Date()
        m.applyRemoteStatusResult(okPing)
        #expect(m.phase == .failed("WeChat key not found in macOS Keychain"))
        #expect(m.offlineSince != nil)

        // Remote connectivity failure CAN be cleared when the server comes back healthy.
        m.phase = .failed("The request timed out.")
        m.applyRemoteStatusResult(okPing)
        #expect(m.phase == .succeeded)
        #expect(m.offlineSince == nil)
    }

    @Test("Network failures map to offline with summarized reason and queue badge")
    func offlineDetection() {
        let m = makeConfiguredManager()
        let since = Date().addingTimeInterval(-300)
        m.offlineSince = since
        m.remoteError = "The request timed out."
        m.queue.outboxBatches = [
            OutboxBatchFile(id: "b1", name: "batch-1.jsonl", bytes: 4_096, modified: Date()),
            OutboxBatchFile(id: "b2", name: "batch-2.jsonl", bytes: 8_192, modified: Date()),
        ]

        if case .offline(let detectedSince, let reason) = m.appHealth {
            #expect(detectedSince == since)
            #expect(reason == "连接超时")
        } else {
            Issue.record("Expected .offline, got \(m.appHealth)")
        }
        #expect(m.queueBadgeCount == 2)
        #expect(m.hasBacklog)
    }

    @Test("Token masking and memory usage fraction calculations")
    func tokenMaskAndMemoryFraction() {
        let m = makeConfiguredManager()
        m.apiToken = "wxs_12345678903f9a"
        #expect(m.maskedTokenDisplay == "wxs_••••••••3f9a")

        m.apiToken = "short"
        #expect(m.maskedTokenDisplay == "•••••")

        m.apiToken = "   "
        #expect(m.maskedTokenDisplay == "未设置")

        m.realtimeSpool = MemorySpoolStatus(
            mem_bytes: 33_554_432,
            max_mem_bytes: 67_108_864,
            pending_records: 5,
            pending_blobs: 1,
            has_disk_spillover: false,
            delivered_records_total: 0,
            delivered_blobs_total: 0,
            spills_total: 0,
            recalls_captured_total: 0,
            last_error: nil
        )
        #expect(abs(m.memoryUsageFraction - 0.5) < 0.001)
    }
}

// MARK: - 2. Models & Formatters

@Suite("Models & Formatting Utilities")
struct ModelsAndFormatTests {
    @Test("AppConfig infers wxid and formats server host cleanly")
    func configInferenceAndHost() {
        #expect(AppConfig.inferWxid(from: "/path/to/wxid_8k2m4q9r7t_a1b2") == "wxid_8k2m4q9r7t")
        #expect(AppConfig.inferWxid(from: "/path/to/other_dir") == nil)

        var cfg = AppConfig.defaultConfig()
        cfg.apiBaseURL = "https://archive.example.com"
        #expect(cfg.serverHostDisplay == "archive.example.com")

        cfg.apiBaseURL = "http://127.0.0.1:8787"
        #expect(cfg.serverHostDisplay == "127.0.0.1:8787")

        cfg.apiBaseURL = "   "
        #expect(cfg.serverHostDisplay == "未配置服务器")
    }

    @Test("AppConfig partial JSON decodes with sensible defaults")
    func partialConfigDecode() throws {
        let json = #"{"apiBaseURL":"https://sync.example.com","syncIntervalSeconds":600}"#
        let decoded = try JSONDecoder().decode(AppConfig.self, from: Data(json.utf8))
        #expect(decoded.apiBaseURL == "https://sync.example.com")
        #expect(decoded.syncIntervalSeconds == 600)
        #expect(decoded.maxMemorySpoolMiB == 64)
        #expect(decoded.spillAfterSeconds == 60)
        #expect(decoded.flushIntervalSeconds == 5)
        #expect(decoded.realtimeEnabled)
    }

    @Test("PendingUpgradeItem maps roles and quality labels")
    func pendingUpgradeLabels() {
        let img = PendingUpgradeItem(msg_key: "1", room_id: "r", role: "image", media_md5: "abc", current_quality: "thumb", expires_ms: 0)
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

    @Test("Format helpers produce stable Chinese copy and monospaced values")
    func formatHelpers() {
        let base = Date(timeIntervalSince1970: 1_765_936_800)
        #expect(Format.mibPair(usedBytes: 3_355_443, maxBytes: 67_108_864) == "3.2 / 64 MiB")
        #expect(Format.intervalLabel(180) == "3 分钟")
        #expect(Format.intervalLabel(45) == "45 秒")
        #expect(Format.countdownMMSS(until: base.addingTimeInterval(472), now: base) == "07:52")
        #expect(Format.countdownCoarse(until: base, now: base) == "即将执行")
        #expect(Format.countdownCoarse(until: base.addingTimeInterval(35), now: base) == "不足 1 分钟后执行")
        #expect(Format.countdownCoarse(until: base.addingTimeInterval(472), now: base) == "8 分钟后执行")
        #expect(Format.countdownCoarse(until: base.addingTimeInterval(3600), now: base) == "1 小时后执行")
        #expect(Format.offlineDuration(since: base.addingTimeInterval(-372), now: base) == "6 分 12 秒")
        #expect(Format.offlineDurationCoarse(since: base.addingTimeInterval(-30), now: base) == "不足 1 分钟")
        #expect(Format.offlineDurationCoarse(since: base.addingTimeInterval(-372), now: base) == "6 分钟")
        #expect(Format.offlineDurationCoarse(since: base.addingTimeInterval(-3900), now: base) == "1 小时 5 分")
        #expect(Format.relativeAgo(base.addingTimeInterval(-10), now: base) == "刚刚")
        #expect(Format.relativeAgo(base.addingTimeInterval(-125), now: base) == "2 分钟前")
        #expect(Format.refreshAgo(nil, now: base) == "尚未刷新")
        #expect(Format.refreshAgo(base.addingTimeInterval(-15), now: base) == "刚刚刷新")
        #expect(Format.refreshAgo(base.addingTimeInterval(-185), now: base) == "3 分钟前刷新")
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
                m.activeSyncStartedAt = Date().addingTimeInterval(-5)
            } else if section == .queue {
                m.remoteError = "连接超时"
                m.offlineSince = Date().addingTimeInterval(-120)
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
            OnboardingWindowView(manager: m, onDismiss: {}),
            size: NSSize(width: 760, height: 566),
            dark: false
        )
        #expect(rep != nil)
        #expect((rep?.pixelsWide ?? 0) >= 760)
    }
}

// MARK: - 4. Settings Draft Dirty-State & Diff Summary Tests

@Suite("Settings Draft Dirty State")
struct SettingsDirtyStateTests {
    private func sampleConfig() -> AppConfig {
        AppConfig(
            apiBaseURL: "https://archive.example.com",
            wechatDir: "/Users/demo/wxid_test1234_abcd",
            wxid: "wxid_test1234",
            account: "personal",
            spoolDir: "/tmp/wx-db-spool",
            syncIntervalSeconds: 600,
            autoSyncEnabled: true,
            realtimeEnabled: true,
            maxMemorySpoolMiB: 64,
            spillAfterSeconds: 60,
            flushIntervalSeconds: 2
        )
    }

    @Test("Clean, uninitialized, and post-save states are never dirty")
    func cleanAndSavedStates() {
        let cfg = sampleConfig()

        let clean = SettingsDraftDiff(
            savedConfig: cfg,
            savedToken: "tok_1",
            savedLoginItem: true,
            draftConfig: cfg,
            draftToken: "tok_1",
            draftLoginItem: true,
            initialized: true,
            savedBanner: false
        )
        #expect(!clean.isDirty)
        #expect(clean.pendingChanges.isEmpty)
        #expect(clean.footerStatusText == "当前配置已生效")

        let justSaved = SettingsDraftDiff(
            savedConfig: cfg,
            savedToken: "tok_1",
            savedLoginItem: true,
            draftConfig: cfg,
            draftToken: "tok_1",
            draftLoginItem: true,
            initialized: true,
            savedBanner: true
        )
        #expect(!justSaved.isDirty)
        #expect(justSaved.footerStatusText == "已保存并应用 · 连接与监听状态已刷新")

        // Before onAppear initializes draft, mismatched values must not flash dirty.
        var different = cfg
        different.flushIntervalSeconds = 10
        let uninitialized = SettingsDraftDiff(
            savedConfig: cfg,
            savedToken: "tok_1",
            savedLoginItem: true,
            draftConfig: different,
            draftToken: "",
            draftLoginItem: false,
            initialized: false,
            savedBanner: false
        )
        #expect(!uninitialized.isDirty)
        #expect(uninitialized.footerStatusText == "当前配置已生效")
    }

    @Test("Single-field edits produce exact Chinese diff summaries across all 3 tabs")
    func singleFieldSummaries() {
        let base = sampleConfig()

        // Sync tab: flush interval 2s -> 5s (matches handoff screenshot 13)
        var d1 = base
        d1.flushIntervalSeconds = 5
        let diffFlush = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok", savedLoginItem: true,
            draftConfig: d1, draftToken: "tok", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(diffFlush.isDirty)
        #expect(diffFlush.footerStatusText == "1 项更改未保存：正常攒批推送间隔 2 秒 → 5 秒")

        // Server tab: Sync Token (matches handoff screenshot 14)
        let diffToken = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok_old", savedLoginItem: true,
            draftConfig: base, draftToken: "tok_new", draftLoginItem: true,
            initialized: true, savedBanner: true
        )
        #expect(diffToken.isDirty)
        #expect(diffToken.footerStatusText == "1 项更改未保存：Sync Token")

        // Sync tab: login item toggle
        let diffLogin = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok", savedLoginItem: true,
            draftConfig: base, draftToken: "tok", draftLoginItem: false,
            initialized: true, savedBanner: false
        )
        #expect(diffLogin.footerStatusText == "1 项更改未保存：开机自启 开 → 关")

        // Sync tab: memory cap & spill threshold
        var dMem = base
        dMem.maxMemorySpoolMiB = 128
        let diffMem = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok", savedLoginItem: true,
            draftConfig: dMem, draftToken: "tok", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(diffMem.footerStatusText == "1 项更改未保存：内存缓冲上限 64 MiB → 128 MiB")

        var dSpill = base
        dSpill.spillAfterSeconds = 300
        let diffSpill = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok", savedLoginItem: true,
            draftConfig: dSpill, draftToken: "tok", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(diffSpill.footerStatusText == "1 项更改未保存：断网溢写落盘阈值 1 分钟 → 5 分钟")

        // Data source tab: keychain account
        var dAcct = base
        dAcct.account = "work"
        let diffAcct = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok", savedLoginItem: true,
            draftConfig: dAcct, draftToken: "tok", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(diffAcct.footerStatusText == "1 项更改未保存：解密钥匙串账户名")
    }

    @Test("Multi-field edits report exact count and preview first two changes")
    func multiFieldSummaryAndRevert() {
        let base = sampleConfig()
        var edited = base
        edited.apiBaseURL = "https://new.example.com"
        edited.syncIntervalSeconds = 1800
        edited.wechatDir = "/Users/demo/wxid_other"

        let multi = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok_old", savedLoginItem: true,
            draftConfig: edited, draftToken: "tok_new", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(multi.isDirty)
        #expect(multi.pendingChanges.count == 4)
        #expect(multi.footerStatusText == "4 项更改未保存：服务器地址、Sync Token")

        // Reverting draft back to saved clears dirty state cleanly.
        let reverted = SettingsDraftDiff(
            savedConfig: base, savedToken: "tok_old", savedLoginItem: true,
            draftConfig: base, draftToken: "tok_old", draftLoginItem: true,
            initialized: true, savedBanner: false
        )
        #expect(!reverted.isDirty)
        #expect(reverted.pendingChanges.isEmpty)
        #expect(reverted.footerStatusText == "当前配置已生效")
    }
}

// MARK: - 5. In-Process CollectorBackend & QueueStateReader Tests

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
        lock.withLock {
            oneShotDoctorCount += 1
            lastDoctorKeyHex = keyHex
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
        onLog: (@Sendable (LogLevel, String, String) -> Void)?
    ) async throws -> SyncReport {
        lock.withLock {
            oneShotSyncCount += 1
            lastSyncKeyHex = config.keyHex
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

        // Watcher's immediate "catchup" status echo for that manual syncNow() must not add a
        // duplicate "进程内定期补同步完成" log, whereas a later background catchup must log normally.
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

        // Second read hits mtime/size cache cleanly with identical result.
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

        // 1. Start watcher #1.
        m.startRealtimeWatcher()
        for _ in 0 ..< 40 where !m.realtimeRunning {
            try await Task.sleep(for: .milliseconds(15))
        }
        let handle1 = try #require(mock.lastHandle)
        #expect(handle1.id == 1)

        // 2. Restart watcher twice rapidly while watcher #1 is still exiting on a background thread.
        m.restartRealtimeWatcher()
        m.restartRealtimeWatcher()
        for _ in 0 ..< 40 where !mock.snapshotEvents().contains("stop-begin:1:wait=true") {
            try await Task.sleep(for: .milliseconds(15))
        }
        // Main thread stayed unblocked and watcher #2 MUST NOT have started yet.
        #expect(handle1.stopCalls == [true])
        #expect(handle1.stopExecutedOnMainThread == [false])
        #expect(mock.startWatcherCount == 1)

        // 3. Release watcher #1 exit gate -> exactly ONE new watcher (#2) starts after stop-end:1.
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

        // 4. Trigger restart on watcher #2, then immediately stop before #2 exits -> superseded
        //    watchGeneration must prevent watcher #3 from starting once #2 finishes exiting.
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

        // Watcher receives trimmed keyHex and 30s default idlePollMs.
        m.startRealtimeWatcher()
        for _ in 0 ..< 40 where !m.realtimeRunning {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastWatchConfig?.keyHex == expectedHex)
        #expect(mock.lastWatchConfig?.idlePollMs == 30_000)

        // Stop watcher and verify one-shot doctor & sync also forward keyHex.
        m.stopRealtimeWatcher(waitForExit: true)
        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastDoctorKeyHex == expectedHex)

        await m.performSync(trigger: .manual)
        #expect(mock.lastSyncKeyHex == expectedHex)

        // Missing key falls back to nil so Rust CLI/env fallback still works.
        m.config.account = "missing-acct"
        m.runDoctor()
        for _ in 0 ..< 40 where m.isRunningDoctor {
            try await Task.sleep(for: .milliseconds(15))
        }
        #expect(mock.lastDoctorKeyHex == nil)
    }
}
