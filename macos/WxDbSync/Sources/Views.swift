import SwiftUI

@main
struct WxDbSyncApp: App {
    @State private var manager = SyncManager()

    var body: some Scene {
        WindowGroup("wx-db 同步中心") {
            MainContentView(manager: manager)
                .frame(minWidth: 920, minHeight: 620)
        }
        .windowStyle(.titleBar)
        .windowToolbarStyle(.unified(showsTitle: true))
        .defaultSize(width: 1020, height: 680)
    }
}

struct MainContentView: View {
    @Bindable var manager: SyncManager
    @State private var selection: SidebarSection = .overview

    var body: some View {
        NavigationSplitView {
            List(SidebarSection.allCases, selection: $selection) { section in
                Label {
                    HStack {
                        Text(section.rawValue)
                        Spacer()
                        if section == .queue && manager.queue.totalPendingWork > 0 {
                            Text("\(manager.queue.totalPendingWork)")
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(.orange.opacity(0.2), in: Capsule())
                                .foregroundStyle(.orange)
                        }
                    }
                } icon: {
                    Image(systemName: section.icon)
                }
                .tag(section)
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 190, ideal: 210, max: 240)
            .safeAreaInset(edge: .bottom) {
                sidebarStatusFooter
                    .padding(12)
            }
        } detail: {
            ZStack {
                ambientBackdrop
                    .ignoresSafeArea()

                ScrollView {
                    Group {
                        switch selection {
                        case .overview:
                            OverviewScreen(manager: manager)
                        case .queue:
                            QueueScreen(manager: manager)
                        case .logs:
                            LogsScreen(manager: manager)
                        case .settings:
                            SettingsScreen(manager: manager)
                        }
                    }
                    .padding(24)
                }
            }
            .toolbar {
                ToolbarItemGroup(placement: .primaryAction) {
                    Button {
                        manager.openWebArchive()
                    } label: {
                        Label("打开 Web 归档", systemImage: "safari")
                    }
                    .buttonStyle(.glass)

                    Button {
                        manager.triggerSyncNow()
                    } label: {
                        if manager.isSyncing {
                            ProgressView()
                                .controlSize(.small)
                        } else {
                            Label("立即同步", systemImage: "arrow.triangle.2.circlepath")
                        }
                    }
                    .buttonStyle(.glassProminent)
                    .tint(.green)
                    .disabled(manager.isSyncing)
                }
            }
        }
    }

    private var sidebarStatusFooter: some View {
        HStack(spacing: 10) {
            Circle()
                .fill(statusColor)
                .frame(width: 9, height: 9)
                .shadow(color: statusColor.opacity(0.6), radius: 4)
            VStack(alignment: .leading, spacing: 2) {
                Text(manager.realtimeRunning ? "实时 WAL 监听中" : manager.phase.label)
                    .font(.caption.weight(.semibold))
                if manager.realtimeRunning, let sp = manager.realtimeSpool {
                    Text("内存 \(formatBytes(sp.mem_bytes)) · 已推 \(sp.delivered_records_total)")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                } else if manager.config.autoSyncEnabled && !manager.isSyncing {
                    Text("\(manager.secondsUntilNextSync)s 后兜底同步")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                } else if !manager.config.autoSyncEnabled {
                    Text("自动同步已暂停")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer()
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }

    private var statusColor: Color {
        if !manager.hasFullDiskAccess { return .orange }
        switch manager.phase {
        case .idle, .succeeded: return .green
        case .syncing: return .blue
        case .failed: return .red
        }
    }

    private var ambientBackdrop: some View {
        LinearGradient(
            colors: [
                Color(nsColor: .windowBackgroundColor),
                Color.green.opacity(0.06),
                Color.teal.opacity(0.05),
                Color(nsColor: .windowBackgroundColor),
            ],
            startPoint: .topLeading,
            endPoint: .bottomTrailing
        )
    }
}

// MARK: - Overview Screen

struct OverviewScreen: View {
    @Bindable var manager: SyncManager

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            if !manager.hasFullDiskAccess {
                permissionBanner
            }

            heroSyncCard

            GlassEffectContainer(spacing: 14) {
                LazyVGrid(
                    columns: [
                        GridItem(.flexible(), spacing: 14),
                        GridItem(.flexible(), spacing: 14),
                        GridItem(.flexible(), spacing: 14),
                    ],
                    spacing: 14
                ) {
                    MetricGlassCard(
                        title: "已归档消息",
                        value: manager.remoteStatus.map { formatInt($0.messages) } ?? "—",
                        subtitle: "服务端总量",
                        icon: "bubble.left.and.bubble.right.fill",
                        tint: .green
                    )
                    MetricGlassCard(
                        title: "朋友圈",
                        value: manager.remoteStatus.map { formatInt($0.moments) } ?? "—",
                        subtitle: "含点赞与评论",
                        icon: "camera.aperture",
                        tint: .teal
                    )
                    MetricGlassCard(
                        title: "媒体原件",
                        value: manager.remoteStatus.map { formatInt($0.blobs_present) } ?? "—",
                        subtitle: manager.remoteStatus.map { "坏块 \($0.corrupt_blobs)" } ?? "内容寻址",
                        icon: "photo.stack.fill",
                        tint: .blue
                    )
                    MetricGlassCard(
                        title: "公众号文章",
                        value: manager.remoteStatus.map {
                            "\(formatInt($0.articles_total - $0.articles_pending)) / \(formatInt($0.articles_total))"
                        } ?? "—",
                        subtitle: manager.remoteStatus.map { "待抓 \($0.articles_pending)" } ?? "离线固化",
                        icon: "doc.richtext.fill",
                        tint: .indigo
                    )
                    MetricGlassCard(
                        title: "内存 Spool / 硬盘兜底",
                        value: manager.realtimeSpool.map { formatBytes($0.mem_bytes) } ?? "0 B",
                        subtitle: manager.realtimeSpool.map {
                            "上限 \(manager.config.maxMemorySpoolMiB) MiB · 溢写 \($0.spills_total) 次 · 硬盘 \(manager.queue.outboxBatches.count) 批"
                        } ?? "\(manager.queue.outboxBatches.count) 批硬盘待传",
                        icon: "memorychip.fill",
                        tint: (manager.queue.totalPendingWork > 0 || (manager.realtimeSpool?.has_disk_spillover ?? false)) ? .orange : .green
                    )
                    MetricGlassCard(
                        title: "实时直推 / 防撤回",
                        value: manager.realtimeSpool.map { formatInt($0.delivered_records_total) } ?? "0",
                        subtitle: manager.realtimeSpool.map {
                            "防撤回 \($0.recalls_captured_total) · 待升阶 \(manager.queue.pendingUpgrades.count)"
                        } ?? "实时监听未启动",
                        icon: "bolt.shield.fill",
                        tint: manager.realtimeRunning ? .purple : .secondary
                    )
                }
            }

            recentHistoryCard
        }
    }

    private var permissionBanner: some View {
        HStack(spacing: 14) {
            Image(systemName: "lock.shield.fill")
                .font(.title2)
                .foregroundStyle(.orange)
            VStack(alignment: .leading, spacing: 3) {
                Text("需要授予「完全磁盘访问权限」")
                    .font(.headline)
                Text("macOS 沙盒默认阻止读取微信数据目录，请在系统设置中勾选 WxDbSync 后点右侧刷新。")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Button("打开系统设置") {
                manager.openFullDiskAccessSettings()
            }
            .buttonStyle(.glassProminent)
            .tint(.orange)
            Button("重新检测") {
                manager.refreshPermissions()
            }
            .buttonStyle(.glass)
        }
        .padding(16)
        .glassEffect(.regular.tint(.orange.opacity(0.14)), in: RoundedRectangle(cornerRadius: 18, style: .continuous))
    }

    private var heroSyncCard: some View {
        HStack(spacing: 18) {
            ZStack {
                Circle()
                    .fill(.green.opacity(0.16))
                    .frame(width: 56, height: 56)
                if manager.isSyncing {
                    ProgressView()
                        .controlSize(.regular)
                } else {
                    Image(systemName: heroIcon)
                        .font(.system(size: 24, weight: .semibold))
                        .foregroundStyle(heroTint)
                }
            }

            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 8) {
                    Text(manager.phase.label)
                        .font(.title3.weight(.semibold))
                    if let ms = manager.remoteLatencyMs, manager.remoteError == nil {
                        Text("API \(ms)ms")
                            .font(.caption.weight(.medium))
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3)
                            .background(.green.opacity(0.16), in: Capsule())
                            .foregroundStyle(.green)
                    } else if let err = manager.remoteError {
                        Text(err)
                            .font(.caption)
                            .foregroundStyle(.red)
                            .lineLimit(1)
                    }
                }
                HStack(spacing: 14) {
                    Text("目标：\(manager.config.sshHost) (\(manager.config.apiBaseURL))")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                    if let dt = manager.lastSyncDate {
                        Text("上次同步：\(dt.formatted(date: .omitted, time: .standard))")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    }
                }
                if case .failed(let msg) = manager.phase {
                    Text(msg)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .lineLimit(2)
                }
            }

            Spacer()

            Toggle("自动同步", isOn: Binding(
                get: { manager.config.autoSyncEnabled },
                set: { val in
                    manager.config.autoSyncEnabled = val
                    manager.config.save()
                }
            ))
            .toggleStyle(.switch)
            .labelsHidden()
            .help("开启或暂停定时自动同步")

            Button {
                Task { await manager.refreshRemoteStatus() }
                manager.refreshQueue()
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.glass)
            .help("刷新服务端状态与本地队列")
        }
        .padding(20)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 22, style: .continuous))
    }

    private var recentHistoryCard: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("最近同步记录")
                    .font(.headline)
                Spacer()
                Text("共 \(manager.history.count) 次")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if manager.history.isEmpty {
                Text("尚未执行同步，点击右上角「立即同步」或等待定时唤醒。")
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 8)
            } else {
                ForEach(manager.history.prefix(8)) { item in
                    HStack(spacing: 10) {
                        Image(systemName: item.success ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                            .foregroundStyle(item.success ? .green : .red)
                        Text(item.timestamp.formatted(date: .omitted, time: .standard))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                        Text(item.summary)
                            .font(.subheadline)
                            .lineLimit(1)
                        Spacer()
                        Text(String(format: "%.1fs", item.durationSeconds))
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 4)
                }
            }
        }
        .padding(18)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 20, style: .continuous))
    }

    private var heroIcon: String {
        switch manager.phase {
        case .idle, .succeeded: "checkmark.seal.fill"
        case .syncing: "arrow.triangle.2.circlepath"
        case .failed: "exclamationmark.octagon.fill"
        }
    }

    private var heroTint: Color {
        switch manager.phase {
        case .idle, .succeeded: .green
        case .syncing: .blue
        case .failed: .red
        }
    }
}

struct MetricGlassCard: View {
    let title: String
    let value: String
    let subtitle: String
    let icon: String
    let tint: Color

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Image(systemName: icon)
                    .font(.title3)
                    .foregroundStyle(tint)
                Spacer()
                Text(title)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
            }
            Text(value)
                .font(.system(size: 24, weight: .bold, design: .rounded))
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.7)
            Text(subtitle)
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .glassEffect(.regular.interactive(), in: RoundedRectangle(cornerRadius: 18, style: .continuous))
    }
}

// MARK: - Queue Screen

struct QueueScreen: View {
    @Bindable var manager: SyncManager

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("本地同步任务队列")
                        .font(.title2.weight(.bold))
                    Text("默认使用纯内存 Spool 直推远端（本机 0 写盘）；仅当断网超时、内存达上限、离线遇撤回或程序退出时自动溢写硬盘兜底。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button("刷新队列") {
                    manager.refreshQueue()
                }
                .buttonStyle(.glass)
            }

            GlassEffectContainer(spacing: 14) {
                HStack(spacing: 14) {
                    MetricGlassCard(
                        title: "内存队列（热层）",
                        value: manager.realtimeSpool.map { formatBytes($0.mem_bytes) } ?? "0 B",
                        subtitle: manager.realtimeSpool.map {
                            "待发 \($0.pending_records) 条 · \($0.pending_blobs) 媒体 / 上限 \(manager.config.maxMemorySpoolMiB) MiB"
                        } ?? "实时监听未运行",
                        icon: "memorychip.fill",
                        tint: .green
                    )
                    MetricGlassCard(
                        title: "硬盘溢写批次",
                        value: "\(manager.queue.outboxBatches.count)",
                        subtitle: "\(manager.queue.stagedFileCount) 媒体 · \(formatBytes(manager.queue.stagedTotalBytes))",
                        icon: "doc.text.fill",
                        tint: manager.queue.totalPendingWork > 0 ? .orange : .blue
                    )
                    MetricGlassCard(
                        title: "已追踪表游标",
                        value: "\(manager.queue.cursorCount)",
                        subtitle: "实时分片 \(manager.realtimeMessageShards) + 语音 \(manager.realtimeMediaShards)",
                        icon: "bookmark.fill",
                        tint: .teal
                    )
                }
            }

            VStack(alignment: .leading, spacing: 10) {
                Text("待上传批次（Outbox）")
                    .font(.headline)
                if manager.queue.outboxBatches.isEmpty {
                    Label("队列为空 — 所有本地批次均已送达服务端", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                        .font(.subheadline)
                        .padding(.vertical, 6)
                } else {
                    ForEach(manager.queue.outboxBatches) { b in
                        HStack {
                            Image(systemName: "doc.plaintext")
                                .foregroundStyle(.orange)
                            Text(b.name)
                                .font(.system(.subheadline, design: .monospaced))
                            Spacer()
                            Text(formatBytes(b.bytes))
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.secondary)
                            Text(b.modified.formatted(date: .abbreviated, time: .shortened))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        .padding(.vertical, 3)
                    }
                }
            }
            .padding(18)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))

            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text("30 天内待升阶原图 / 视频队列")
                        .font(.headline)
                    Spacer()
                    Text("\(manager.queue.pendingUpgrades.count) 项")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                if manager.queue.pendingUpgrades.isEmpty {
                    Text("当前没有待升阶的缩略图或未下载媒体。")
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 6)
                } else {
                    ForEach(manager.queue.pendingUpgrades.prefix(40)) { item in
                        HStack(spacing: 10) {
                            Text(item.role.uppercased())
                                .font(.caption2.weight(.semibold))
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(.blue.opacity(0.15), in: Capsule())
                                .foregroundStyle(.blue)
                            Text("当前: \(item.current_quality)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text(item.media_md5.prefix(12) + "…")
                                .font(.system(.caption, design: .monospaced))
                            Spacer()
                            Text(item.room_id)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        .padding(.vertical, 2)
                    }
                }
            }
            .padding(18)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        }
    }
}

// MARK: - Logs & Doctor Screen

struct LogsScreen: View {
    @Bindable var manager: SyncManager

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack {
                Text("同步日志与只读诊断")
                    .font(.title2.weight(.bold))
                Spacer()
                Button {
                    manager.runDoctor()
                } label: {
                    if manager.isRunningDoctor {
                        ProgressView().controlSize(.small)
                    } else {
                        Label("运行微信诊断 (Doctor)", systemImage: "stethoscope")
                    }
                }
                .buttonStyle(.glassProminent)
                .tint(.teal)
                .disabled(manager.isRunningDoctor)

                Button("清空日志") {
                    manager.liveLog = ""
                }
                .buttonStyle(.glass)
            }

            if let doc = manager.doctorReport {
                HStack(spacing: 16) {
                    Image(systemName: doc.errors.isEmpty ? "checkmark.shield.fill" : "exclamationmark.shield.fill")
                        .font(.title2)
                        .foregroundStyle(doc.errors.isEmpty ? .green : .red)
                    VStack(alignment: .leading, spacing: 4) {
                        Text("SQLCipher 解密通过：\(doc.shards_decrypted) / \(doc.shards_found) 个数据库")
                            .font(.headline)
                        Text("图片 V2 AES 密钥：\(doc.v2_key_detected ? "已自动发现" : "未找到") · XOR 尾字节：\(doc.xor_tail_key.map(String.init) ?? "自动")")
                            .font(.subheadline)
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                }
                .padding(16)
                .glassEffect(.regular.tint(.green.opacity(0.12)), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            } else if let err = manager.doctorError {
                Text("诊断错误：\(err)")
                    .font(.subheadline)
                    .foregroundStyle(.red)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .glassEffect(.regular.tint(.red.opacity(0.12)), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            }

            ScrollView {
                Text(manager.liveLog.isEmpty ? "暂无日志输出…" : manager.liveLog)
                    .font(.system(size: 12, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(14)
            }
            .frame(minHeight: 380)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        }
    }
}

// MARK: - Settings Screen

struct SettingsScreen: View {
    @Bindable var manager: SyncManager
    @State private var revealToken = false
    @State private var savedToast = false

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack {
                Text("服务端与采集配置")
                    .font(.title2.weight(.bold))
                Spacer()
                if savedToast {
                    Label("已保存", systemImage: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                        .font(.subheadline.weight(.medium))
                }
                Button("保存配置") {
                    manager.saveConfiguration()
                    savedToast = true
                    Task {
                        await manager.refreshRemoteStatus()
                        try? await Task.sleep(for: .seconds(2))
                        savedToast = false
                    }
                }
                .buttonStyle(.glassProminent)
                .tint(.green)
            }

            // Card 1: HTTP API & Token
            VStack(alignment: .leading, spacing: 12) {
                Label("HTTP API 与 Token 鉴权", systemImage: "key.fill")
                    .font(.headline)

                LabeledField("API 地址") {
                    TextField("https://wx.example.com", text: $manager.config.apiBaseURL)
                        .textFieldStyle(.roundedBorder)
                }

                LabeledField("API Token") {
                    HStack(spacing: 8) {
                        if revealToken {
                            TextField("输入 WX_DB_API_TOKEN", text: $manager.apiToken)
                                .textFieldStyle(.roundedBorder)
                                .font(.system(.body, design: .monospaced))
                        } else {
                            SecureField("输入 WX_DB_API_TOKEN（存入 macOS 钥匙串）", text: $manager.apiToken)
                                .textFieldStyle(.roundedBorder)
                        }
                        Button {
                            revealToken.toggle()
                        } label: {
                            Image(systemName: revealToken ? "eye.slash" : "eye")
                        }
                        .buttonStyle(.glass)

                        Button {
                            manager.saveConfiguration()
                            Task { await manager.refreshRemoteStatus() }
                        } label: {
                            if manager.isTestingAPI {
                                ProgressView().controlSize(.small)
                            } else {
                                Text("测试连接")
                            }
                        }
                        .buttonStyle(.glass)
                    }
                }

                if let err = manager.remoteError {
                    Label(err, systemImage: "xmark.circle.fill")
                        .font(.caption)
                        .foregroundStyle(.red)
                } else if let st = manager.remoteStatus, let ms = manager.remoteLatencyMs {
                    Label("连接成功（\(ms)ms）· 账号 \(st.account) · 消息 \(formatInt(st.messages)) 条", systemImage: "checkmark.circle.fill")
                        .font(.caption)
                        .foregroundStyle(.green)
                }
            }
            .padding(18)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))

            // Card 2: SSH & Sync Interval
            VStack(alignment: .leading, spacing: 12) {
                Label("SSH 同步目标与计划", systemImage: "network")
                    .font(.headline)

                LabeledField("SSH 主机别名") {
                    TextField("linux-archive", text: $manager.config.sshHost)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("远端归档根目录") {
                    TextField("/data/wx-db", text: $manager.config.remoteRoot)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("远端命令路径") {
                    TextField("/usr/local/bin/wx-db", text: $manager.config.remoteBin)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("定期兜底同步间隔") {
                    Picker("", selection: $manager.config.syncIntervalSeconds) {
                        Text("3 分钟").tag(180)
                        Text("10 分钟").tag(600)
                        Text("30 分钟（推荐）").tag(1800)
                        Text("60 分钟").tag(3600)
                    }
                    .pickerStyle(.segmented)
                }
                Divider()
                Toggle("启用纯内存实时 WAL + 媒体采集（默认 0 写盘）", isOn: $manager.config.realtimeEnabled)
                if manager.config.realtimeEnabled {
                    LabeledField("内存 Spool 上限") {
                        Picker("", selection: $manager.config.maxMemorySpoolMiB) {
                            Text("32 MiB").tag(32)
                            Text("64 MiB（默认）").tag(64)
                            Text("128 MiB").tag(128)
                            Text("256 MiB").tag(256)
                        }
                        .pickerStyle(.segmented)
                    }
                    LabeledField("断网溢写落盘阈值") {
                        Picker("", selection: $manager.config.spillAfterSeconds) {
                            Text("30 秒").tag(30)
                            Text("60 秒（默认）").tag(60)
                            Text("5 分钟").tag(300)
                        }
                        .pickerStyle(.segmented)
                    }
                    LabeledField("正常攒批推送间隔") {
                        Picker("", selection: $manager.config.flushIntervalSeconds) {
                            Text("2 秒").tag(2)
                            Text("5 秒（默认）").tag(5)
                            Text("10 秒").tag(10)
                        }
                        .pickerStyle(.segmented)
                    }
                }
                Toggle("开机登录自动启动 WxDbSync", isOn: Binding(
                    get: { manager.loginItemEnabled },
                    set: { manager.toggleLoginItem($0) }
                ))
            }
            .padding(18)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))

            // Card 3: WeChat Local Source
            VStack(alignment: .leading, spacing: 12) {
                Label("本地微信 4.2.1 数据源", systemImage: "externaldrive.fill")
                    .font(.headline)

                LabeledField("微信账号目录") {
                    TextField("", text: $manager.config.wechatDir)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("WXID") {
                    TextField("wxid_...", text: $manager.config.wxid)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("钥匙串账户名") {
                    TextField("personal", text: $manager.config.account)
                        .textFieldStyle(.roundedBorder)
                }
                LabeledField("本机 Spool 目录") {
                    TextField("", text: $manager.config.spoolDir)
                        .textFieldStyle(.roundedBorder)
                }
                HStack {
                    Label(
                        manager.hasFullDiskAccess ? "完全磁盘访问权限：已授权" : "完全磁盘访问权限：未授权",
                        systemImage: manager.hasFullDiskAccess ? "checkmark.seal.fill" : "exclamationmark.triangle.fill"
                    )
                    .foregroundStyle(manager.hasFullDiskAccess ? .green : .orange)
                    .font(.subheadline)
                    Spacer()
                    Button("打开完全磁盘访问设置") {
                        manager.openFullDiskAccessSettings()
                    }
                    .buttonStyle(.glass)
                }
            }
            .padding(18)
            .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
        }
    }
}

struct LabeledField<Content: View>: View {
    let title: String
    @ViewBuilder let content: () -> Content

    init(_ title: String, @ViewBuilder content: @escaping () -> Content) {
        self.title = title
        self.content = content
    }

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            Text(title)
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .frame(width: 120, alignment: .trailing)
            content()
        }
    }
}

private func formatInt(_ n: Int) -> String {
    NumberFormatter.localizedString(from: NSNumber(value: n), number: .decimal)
}

private func formatBytes(_ bytes: Int64) -> String {
    ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
}
