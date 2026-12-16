import SwiftUI

struct MainWindowView: View {
    @Bindable var manager: SyncManager
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void

    var body: some View {
        NavigationSplitView {
            sidebarContent
                .toolbar(removing: .sidebarToggle)
                .navigationSplitViewColumnWidth(min: 224, ideal: 232, max: 280)
        } detail: {
            ScrollView {
                VStack(alignment: .leading, spacing: DS.headerToCards) {
                    StatusHeaderView(
                        manager: manager,
                        openSettingsServer: openSettingsServer,
                        openOnboarding: openOnboarding
                    )

                    switch manager.selectedSection {
                    case .overview:
                        OverviewPage(manager: manager)
                    case .history:
                        HistoryPage(manager: manager)
                    case .queue:
                        QueuePage(manager: manager)
                    case .diagnostics:
                        DiagnosticsPage(manager: manager)
                    }
                }
                .padding(.horizontal, DS.contentInsetH)
                .padding(.top, DS.contentTop)
                .padding(.bottom, 28)
            }
            .ignoresSafeArea(.container, edges: .top)
            .scrollEdgeEffectStyle(.soft, for: .top)
            .background(DS.windowBackground.ignoresSafeArea())
            .toolbar(removing: .title)
            .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        }
        .toolbar(removing: .title)
        .toolbar(removing: .sidebarToggle)
        .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
    }

    private var sidebarContent: some View {
        List(SidebarSection.allCases, selection: $manager.selectedSection) { section in
            HStack(spacing: 8) {
                Label {
                    Text(section.rawValue)
                        .lineLimit(1)
                        .fixedSize(horizontal: true, vertical: false)
                } icon: {
                    Image(systemName: section.icon)
                        .foregroundStyle(Color.accentColor)
                }

                Spacer(minLength: 4)

                if section == .queue && manager.queueBadgeCount > 0 {
                    SidebarBadgePill(count: manager.queueBadgeCount, fill: DS.orangeFill)
                        .accessibilityLabel("\(manager.queueBadgeCount) 批待补传")
                } else if section == .diagnostics && manager.diagnosticsBadgeCount > 0 {
                    SidebarBadgePill(count: manager.diagnosticsBadgeCount, fill: DS.redFill)
                        .accessibilityLabel("\(manager.diagnosticsBadgeCount) 个问题")
                }
            }
            .tag(section)
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                Divider()
                    .padding(.bottom, 8)
                Text(manager.config.wxid.isEmpty ? "未识别微信账号" : manager.config.wxid)
                    .font(.callout.weight(.semibold).monospaced())
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(manager.config.serverHostDisplay)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .padding(.horizontal, 10)
            .padding(.bottom, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(minWidth: 224)
    }
}

private struct SidebarBadgePill: View {
    let count: Int
    let fill: Color

    var body: some View {
        Text("\(count)")
            .font(.subheadline.weight(.bold))
            .monospacedDigit()
            .foregroundStyle(.white)
            .padding(.horizontal, 6)
            .frame(minWidth: 20, minHeight: 18)
            .background(fill, in: Capsule())
    }
}

// MARK: - 1. Overview Page

private struct OverviewPage: View {
    @Bindable var manager: SyncManager

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            HStack(alignment: .top, spacing: DS.cardGap) {
                runtimeControlCard
                localPipelineCard
            }
            .fixedSize(horizontal: false, vertical: true)

            remoteArchiveCard

            recentSyncCard
        }
    }

    private var runtimeControlCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                Text("运行控制")
                    .font(.headline)
                    .foregroundStyle(.primary)
                    .padding(.bottom, 6)

                ControlToggleRow(
                    icon: "bolt",
                    title: "实时监听",
                    subtitle: "中断后自动重启",
                    isOn: Binding(
                        get: { manager.config.realtimeEnabled },
                        set: { manager.toggleRealtime($0) }
                    )
                )

                Divider()

                TimelineView(.periodic(from: .now, by: 1)) { context in
                    let intervalText = "每 \(Format.intervalLabel(manager.config.syncIntervalSeconds))"
                    let subtitle: String = {
                        if !manager.config.autoSyncEnabled {
                            return "\(intervalText) · 已暂停"
                        }
                        if let next = manager.nextCatchupDate {
                            return "\(intervalText) · \(Format.countdownMMSS(until: next, now: context.date)) 后执行"
                        }
                        return intervalText
                    }()

                    ControlToggleRow(
                        icon: "timer",
                        title: "定期兜底同步",
                        subtitle: subtitle,
                        isOn: Binding(
                            get: { manager.config.autoSyncEnabled },
                            set: { manager.toggleAutoSync($0) }
                        )
                    )
                }

                Divider()

                ControlToggleRow(
                    icon: "power",
                    title: "开机自启",
                    subtitle: "登录时在菜单栏启动",
                    isOn: Binding(
                        get: { manager.loginItemEnabled },
                        set: { manager.toggleLoginItem($0) }
                    )
                )
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var localPipelineCard: some View {
        let fraction = manager.memoryUsageFraction
        let barColor = fraction >= 0.8 ? DS.orange : DS.accent
        let pendingRecords = manager.realtimeSpool?.pending_records ?? 0
        let pendingBlobs = manager.realtimeSpool?.pending_blobs ?? 0
        let spills = manager.realtimeSpool?.spills_total ?? 0
        let diskBatches = manager.queue.outboxBatches.count

        return ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    Text("本地管道")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    if manager.hasBacklog {
                        StatusPill(text: "有积压", dotColor: DS.orange, textColor: DS.orangeText, background: DS.orangeTint)
                    } else {
                        StatusPill(text: "无积压", dotColor: DS.green, textColor: DS.greenText, background: DS.greenTint)
                    }
                }

                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        Text("内存缓冲")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Text(Format.mibPair(usedBytes: manager.memoryUsedBytes, maxBytes: manager.memoryMaxBytes))
                            .font(.callout.weight(.medium))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                    }
                    ProgressTrackBar(fraction: fraction, tint: barColor, height: 6, accessibilityLabelText: "内存缓冲")
                }

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(pendingRecords), label: "待发送记录")
                    PipelineMiniStat(value: Format.int(pendingBlobs), label: "待发送媒体")
                    PipelineMiniStat(value: "\(spills) 次", label: "硬盘溢写")
                    PipelineMiniStat(value: diskBatches == 0 ? "空" : "\(diskBatches) 批", label: "硬盘兜底队列")
                }

                Divider()

                Text("已追踪 \(manager.queue.cursorCount) 张表游标 · 30 天内待升阶媒体 \(manager.queue.pendingUpgrades.count) 项")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var remoteArchiveCard: some View {
        ContentCard(paddingV: 16, paddingH: 18) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("远端归档")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    TimelineView(.periodic(from: .now, by: 30)) { context in
                        Text(Format.refreshAgo(manager.lastRemoteRefreshDate, now: context.date))
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }

                HStack(spacing: 0) {
                    ArchiveStatColumn(
                        icon: "bubble.left",
                        title: "消息",
                        value: manager.remoteStatus.map { Format.int($0.messages) } ?? "—",
                        detail: manager.remoteStatus.map { "联系人 \(Format.int($0.contacts))" } ?? "—",
                        showLeadingDivider: false
                    )
                    ArchiveStatColumn(
                        icon: "camera.aperture",
                        title: "朋友圈",
                        value: manager.remoteStatus.map { Format.int($0.moments) } ?? "—",
                        detail: "动态总数",
                        showLeadingDivider: true
                    )
                    ArchiveStatColumn(
                        icon: "photo",
                        title: "媒体原件",
                        value: manager.remoteStatus.map { Format.int($0.blobs_present) } ?? "—",
                        detail: manager.remoteStatus.map { "坏块 \(Format.int($0.corrupt_blobs))" } ?? "—",
                        showLeadingDivider: true
                    )
                    ArchiveStatColumn(
                        icon: "doc.text",
                        title: "公众号文章",
                        value: manager.remoteStatus.map { Format.int($0.articles_total) } ?? "—",
                        detail: manager.remoteStatus.map { "待抓取 \(Format.int($0.articles_pending))" } ?? "—",
                        showLeadingDivider: true
                    )
                }
            }
        }
    }

    private var recentSyncCard: some View {
        ContentCard(paddingV: 14, paddingH: 18) {
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Text("最近同步")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    Button {
                        manager.selectedSection = .history
                    } label: {
                        HStack(spacing: 2) {
                            Text("查看全部 \(manager.history.count) 条")
                            Image(systemName: "chevron.right")
                                .font(.caption2.weight(.semibold))
                        }
                        .font(.callout.weight(.medium))
                        .foregroundStyle(DS.accentText)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.bottom, 2)

                SyncHistoryTable(
                    entries: Array(manager.history.prefix(4)),
                    includeDayPrefix: false
                )
            }
        }
    }
}

private struct ControlToggleRow: View {
    let icon: String
    let title: String
    let subtitle: String
    @Binding var isOn: Bool

    var body: some View {
        HStack(spacing: 12) {
            ZStack {
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(DS.accentTint)
                    .frame(width: 28, height: 28)
                Image(systemName: icon)
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(DS.accent)
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.body.weight(.medium))
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            Toggle(title, isOn: $isOn)
                .toggleStyle(.switch)
                .labelsHidden()
        }
        .frame(height: 48)
    }
}

private struct PipelineMiniStat: View {
    let value: String
    let label: String
    var valueColor: Color = .primary
    var valueFont: Font = .system(size: 20, weight: .semibold)

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(value)
                .font(valueFont)
                .foregroundStyle(valueColor)
                .monospacedDigit()
                .lineLimit(1)
            Text(label)
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct ArchiveStatColumn: View {
    let icon: String
    let title: String
    let value: String
    let detail: String
    let showLeadingDivider: Bool

    var body: some View {
        HStack(spacing: 0) {
            if showLeadingDivider {
                Rectangle()
                    .fill(DS.separator)
                    .frame(width: 1)
                    .padding(.vertical, 2)
                    .padding(.trailing, 16)
            }
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Image(systemName: icon)
                        .font(.callout.weight(.medium))
                    Text(title)
                        .font(.callout)
                }
                .foregroundStyle(.secondary)

                Text(value)
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.75)

                Text(detail)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - 2. History Page

private struct HistoryPage: View {
    enum Filter: Hashable {
        case all, succeeded, failed
    }

    let manager: SyncManager
    @State private var filter: Filter = .all

    private var succeededCount: Int {
        manager.history.filter(\.success).count
    }

    private var failedCount: Int {
        manager.history.filter { !$0.success }.count
    }

    private var filteredEntries: [SyncHistoryEntry] {
        switch filter {
        case .all: manager.history
        case .succeeded: manager.history.filter(\.success)
        case .failed: manager.history.filter { !$0.success }
        }
    }

    private var averageDurationText: String {
        guard !manager.history.isEmpty else { return "平均耗时 —" }
        let avg = manager.history.reduce(0.0) { $0 + $1.durationSeconds } / Double(manager.history.count)
        return "平均耗时 \(Format.durationSeconds(avg))"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            if case .syncing(let progress) = manager.appHealth {
                currentSyncCard(progress: progress)
            }

            ContentCard(paddingV: 14, paddingH: 18) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 16) {
                        Text("同步历史")
                            .font(.headline)
                            .foregroundStyle(.primary)

                        Picker("筛选同步记录", selection: $filter) {
                            Text("全部 \(manager.history.count)").tag(Filter.all)
                            Text("成功 \(succeededCount)").tag(Filter.succeeded)
                            Text("失败 \(failedCount)").tag(Filter.failed)
                        }
                        .pickerStyle(.segmented)
                        .labelsHidden()
                        .controlSize(.small)
                        .fixedSize()

                        Spacer()

                        Text(averageDurationText)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }

                    SyncHistoryTable(
                        entries: Array(filteredEntries.prefix(30)),
                        includeDayPrefix: true
                    )
                }
            }
        }
    }

    private func currentSyncCard(progress: SyncProgress) -> some View {
        ContentCard(paddingV: 16, paddingH: 18) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    if let stepIdx = progress.currentStepIndex, let steps = progress.steps {
                        Text("当前同步 · 第 \(stepIdx) 步，共 \(steps.count) 步")
                            .font(.headline)
                            .foregroundStyle(.primary)
                    } else {
                        Text("当前同步")
                            .font(.headline)
                            .foregroundStyle(.primary)
                    }

                    Spacer()

                    if let fraction = progress.fraction {
                        Text("\(Int((fraction * 100).rounded()))%")
                            .font(.headline)
                            .foregroundStyle(DS.accentText)
                            .monospacedDigit()
                    }
                }

                ProgressTrackBar(fraction: progress.fraction, tint: DS.accent, height: 6, accessibilityLabelText: "当前同步进度")

                if let steps = progress.steps, !steps.isEmpty {
                    HStack(alignment: .top, spacing: 16) {
                        ForEach(steps) { step in
                            HStack(alignment: .top, spacing: 10) {
                                stepCircle(for: step.status)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(step.title)
                                        .font(.headline)
                                        .foregroundStyle(step.status == .pending ? .secondary : .primary)
                                    Text(step.detail)
                                        .font(.callout)
                                        .foregroundStyle(.secondary)
                                        .monospacedDigit()
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(.top, 4)
                }
            }
        }
    }

    @ViewBuilder
    private func stepCircle(for status: SyncStep.Status) -> some View {
        switch status {
        case .completed:
            ResultCircleBadge(success: true, size: 22)
        case .active:
            ZStack {
                Circle()
                    .fill(DS.accentTint)
                    .frame(width: 22, height: 22)
                ProgressView()
                    .controlSize(.mini)
                    .tint(DS.accent)
            }
        case .pending:
            Circle()
                .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                .frame(width: 22, height: 22)
        }
    }
}

private struct SyncHistoryTable: View {
    let entries: [SyncHistoryEntry]
    let includeDayPrefix: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Color.clear.frame(width: 22, height: 1)
                Text("时间")
                    .frame(width: includeDayPrefix ? 124 : 84, alignment: .leading)
                Text("触发")
                    .frame(width: 68, alignment: .leading)
                Text("摘要")
                    .frame(maxWidth: .infinity, alignment: .leading)
                Text("耗时")
                    .frame(width: 68, alignment: .trailing)
            }
            .font(.callout.weight(.medium))
            .foregroundStyle(.secondary)
            .padding(.vertical, 6)

            if entries.isEmpty {
                Divider()
                Text("暂无同步记录")
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 14)
            } else {
                ForEach(entries) { item in
                    Divider()
                    HStack(spacing: 12) {
                        ResultCircleBadge(success: item.success, size: 18)
                            .frame(width: 22, alignment: .leading)

                        Text(includeDayPrefix ? Format.relativeDayTime(item.timestamp) : Format.hms(item.timestamp))
                            .font(.body)
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                            .frame(width: includeDayPrefix ? 124 : 84, alignment: .leading)

                        TriggerTag(trigger: item.trigger)
                            .frame(width: 68, alignment: .leading)

                        Text(item.summary)
                            .font(.body)
                            .foregroundStyle(
                                !item.success
                                    ? DS.redText
                                    : (item.isNoChange ? Color.secondary : Color.primary)
                            )
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text(Format.durationSeconds(item.durationSeconds))
                            .font(.body)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                            .frame(width: 68, alignment: .trailing)
                    }
                    .padding(.vertical, 9)
                }
            }
        }
    }
}

// MARK: - 3. Queue Page

private struct QueuePage: View {
    let manager: SyncManager
    @State private var showAllUpgrades = false

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            HStack(alignment: .top, spacing: DS.cardGap) {
                memoryBufferCard
                captureTrackingCard
            }
            .fixedSize(horizontal: false, vertical: true)

            diskFallbackQueueCard

            pendingUpgradesCard
        }
        .sheet(isPresented: $showAllUpgrades) {
            PendingUpgradesSheet(items: manager.queue.pendingUpgrades)
        }
    }

    private var memoryBufferCard: some View {
        let fraction = manager.memoryUsageFraction
        let nearLimit = fraction >= 0.90
        let isSpilling = (manager.realtimeSpool?.has_disk_spillover ?? false) || (manager.realtimeSpool?.spills_total ?? 0) > 0
        let barColor = (nearLimit || isSpilling || fraction >= 0.80) ? DS.orange : DS.accent
        let maxMiB = max(1, Int((Double(manager.memoryMaxBytes) / (1024.0 * 1024.0)).rounded()))
        let pendingRecords = manager.realtimeSpool?.pending_records ?? 0
        let pendingBlobs = manager.realtimeSpool?.pending_blobs ?? 0
        let spills = manager.realtimeSpool?.spills_total ?? 0
        let recalls = manager.realtimeSpool?.recalls_captured_total ?? 0

        return ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text("内存缓冲")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    if nearLimit {
                        StatusPill(text: "接近上限", dotColor: DS.orange, textColor: DS.orangeText, background: DS.orangeTint)
                    } else {
                        StatusPill(text: "正常", dotColor: DS.green, textColor: DS.greenText, background: DS.greenTint)
                    }
                }

                HStack(alignment: .firstTextBaseline) {
                    HStack(alignment: .firstTextBaseline, spacing: 0) {
                        Text(Format.mibValue(manager.memoryUsedBytes))
                            .font(.system(size: 28, weight: .semibold))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                        Text(" / \(maxMiB) MiB")
                            .font(.body.weight(.medium))
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }
                    Spacer()
                    if manager.realtimeSpool?.has_disk_spillover == true {
                        Text("断网超过 \(Format.intervalLabel(manager.config.spillAfterSeconds))，已开始溢写硬盘")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }

                ProgressTrackBar(fraction: fraction, tint: barColor, height: 8, accessibilityLabelText: "内存缓冲占用")

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(pendingRecords), label: "待发送记录", valueFont: .system(size: 18, weight: .semibold))
                    PipelineMiniStat(value: Format.int(pendingBlobs), label: "待发送媒体", valueFont: .system(size: 18, weight: .semibold))
                    PipelineMiniStat(
                        value: "\(spills) 次",
                        label: "硬盘溢写",
                        valueColor: spills > 0 ? DS.orangeText : .primary,
                        valueFont: .system(size: 18, weight: .semibold)
                    )
                    PipelineMiniStat(value: Format.int(recalls), label: "防撤回捕获", valueFont: .system(size: 18, weight: .semibold))
                }
                .padding(.top, 4)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var captureTrackingCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("采集追踪")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    if manager.realtimeRunning {
                        StatusPill(text: "实时监听在线", dotColor: DS.green, textColor: DS.greenText, background: DS.greenTint)
                    } else {
                        StatusPill(text: "实时监听未运行", dotColor: DS.tertiaryLabel, textColor: .secondary, background: DS.sunken)
                    }
                }

                Spacer(minLength: 24)

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(manager.queue.cursorCount), label: "数据库表游标", valueFont: .system(size: 24, weight: .semibold))
                    PipelineMiniStat(value: Format.int(manager.realtimeMessageShards), label: "监听中消息分片", valueFont: .system(size: 24, weight: .semibold))
                    PipelineMiniStat(value: Format.int(manager.realtimeMediaShards), label: "监听中语音分片", valueFont: .system(size: 24, weight: .semibold))
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var diskFallbackQueueCard: some View {
        ContentCard(paddingV: 14, paddingH: 18) {
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Text("硬盘兜底队列")
                        .font(.headline)
                        .foregroundStyle(.primary)
                    Spacer()
                    Button {
                        manager.revealOutboxInFinder()
                    } label: {
                        HStack(spacing: 2) {
                            Text("在访达中显示")
                            Image(systemName: "chevron.right")
                                .font(.caption2.weight(.semibold))
                        }
                        .font(.callout.weight(.medium))
                        .foregroundStyle(DS.accentText)
                    }
                    .buttonStyle(.plain)
                }

                if manager.queue.outboxBatches.isEmpty {
                    Text("队列为空")
                        .font(.body)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 12)
                } else {
                    HStack(spacing: 12) {
                        Text("待上传批次")
                            .frame(maxWidth: .infinity, alignment: .leading)
                        Text("体积")
                            .frame(width: 96, alignment: .trailing)
                        Text("修改时间")
                            .frame(width: 150, alignment: .trailing)
                    }
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 6)

                    ForEach(manager.queue.outboxBatches) { batch in
                        Divider()
                        HStack(spacing: 12) {
                            HStack(spacing: 8) {
                                Image(systemName: "doc")
                                    .font(.callout)
                                    .foregroundStyle(.secondary)
                                Text(batch.name)
                                    .font(.callout.monospaced())
                                    .foregroundStyle(.primary)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            Text(Format.bytes(batch.bytes))
                                .font(.body)
                                .foregroundStyle(.primary)
                                .monospacedDigit()
                                .frame(width: 96, alignment: .trailing)

                            Text(Format.relativeDayTime(batch.modified))
                                .font(.body)
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                                .frame(width: 150, alignment: .trailing)
                        }
                        .padding(.vertical, 8)
                    }
                }
            }
        }
    }

    private var pendingUpgradesCard: some View {
        ContentCard(paddingV: 14, paddingH: 18) {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 10) {
                    Text("30 天内待升阶媒体")
                        .font(.headline)
                        .foregroundStyle(.primary)

                    Text("\(manager.queue.pendingUpgrades.count) 项")
                        .font(.callout.weight(.semibold))
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(DS.sunken, in: Capsule())

                    Text("原图或原视频下载后自动替换")
                        .font(.callout)
                        .foregroundStyle(.secondary)

                    Spacer()

                    if !manager.queue.pendingUpgrades.isEmpty {
                        Button {
                            showAllUpgrades = true
                        } label: {
                            HStack(spacing: 2) {
                                Text("查看全部")
                                Image(systemName: "chevron.right")
                                    .font(.caption2.weight(.semibold))
                            }
                            .font(.callout.weight(.medium))
                            .foregroundStyle(DS.accentText)
                        }
                        .buttonStyle(.plain)
                    }
                }

                if manager.queue.pendingUpgrades.isEmpty {
                    Text("暂无待升阶媒体")
                        .font(.body)
                        .foregroundStyle(.secondary)
                        .padding(.vertical, 12)
                } else {
                    PendingUpgradesTable(items: Array(manager.queue.pendingUpgrades.prefix(5)))
                }
            }
        }
    }
}

private struct PendingUpgradesTable: View {
    let items: [PendingUpgradeItem]

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Text("类型").frame(width: 96, alignment: .leading)
                Text("当前画质").frame(width: 112, alignment: .leading)
                Text("媒体哈希").frame(width: 140, alignment: .leading)
                Text("所属会话").frame(maxWidth: .infinity, alignment: .leading)
            }
            .font(.callout.weight(.medium))
            .foregroundStyle(.secondary)
            .padding(.vertical, 6)

            ForEach(items) { item in
                Divider()
                HStack(spacing: 12) {
                    HStack(spacing: 8) {
                        Image(systemName: item.isVideo ? "video" : "photo")
                            .font(.callout)
                            .foregroundStyle(DS.accent)
                        Text(item.roleDisplay)
                            .font(.body)
                            .foregroundStyle(.primary)
                    }
                    .frame(width: 96, alignment: .leading)

                    Text(item.qualityDisplay)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(DS.sunken, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .frame(width: 112, alignment: .leading)

                    Text("\(item.media_md5.prefix(8))…")
                        .font(.callout.monospaced())
                        .foregroundStyle(.primary)
                        .frame(width: 140, alignment: .leading)

                    Text(item.room_id)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(.vertical, 8)
            }
        }
    }
}

private struct PendingUpgradesSheet: View {
    let items: [PendingUpgradeItem]
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("30 天内待升阶媒体（\(items.count) 项）")
                    .font(.title3.weight(.semibold))
                Spacer()
                Button("完成") {
                    dismiss()
                }
                .buttonStyle(.glassProminent)
                .buttonBorderShape(.capsule)
                .tint(DS.action)
                .controlSize(.small)
            }

            ScrollView {
                PendingUpgradesTable(items: items)
            }
            .scrollEdgeEffectStyle(.soft, for: .top)
        }
        .padding(20)
        .frame(width: 660, height: 440)
    }
}

// MARK: - 4. Diagnostics Page

private struct DiagnosticsPage: View {
    enum LogFilter: Hashable {
        case all, errorsOnly
    }

    let manager: SyncManager
    @State private var logFilter: LogFilter = .all
    @State private var copiedFeedback = false

    private var errorLogCount: Int {
        manager.logEntries.filter { $0.level == .error }.count
    }

    private var displayedLogs: [LogEntry] {
        switch logFilter {
        case .all: manager.logEntries
        case .errorsOnly: manager.logEntries.filter { $0.level == .error }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            HStack(alignment: .top, spacing: DS.cardGap) {
                doctorCard
                serverConnectionCard
            }
            .fixedSize(horizontal: false, vertical: true)

            logsCard
        }
    }

    private var doctorCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 10) {
                    Text("微信只读自检")
                        .font(.headline)
                        .foregroundStyle(.primary)

                    if let dt = manager.lastDoctorDate {
                        let dur = manager.lastDoctorDuration.map { " · \(Format.durationSeconds($0))" } ?? ""
                        Text("上次运行 \(Format.hms(dt))\(dur)")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }

                    Spacer()

                    Button {
                        manager.runDoctor()
                    } label: {
                        HStack(spacing: 6) {
                            if manager.isRunningDoctor {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Image(systemName: "play.fill")
                                    .font(.caption2)
                                    .foregroundStyle(DS.accent)
                            }
                            Text(manager.isRunningDoctor ? "自检中…" : "运行自检")
                                .font(.callout.weight(.medium))
                        }
                        .padding(.horizontal, 4)
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                    .disabled(manager.isRunningDoctor)
                }
                .padding(.bottom, 8)

                doctorRowSQLCipher
                Divider()
                doctorRowV2Key
                Divider()
                doctorRowXorTail
                Divider()
                doctorRowDiskAccess
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var doctorRowSQLCipher: some View {
        let doc = manager.doctorReport
        let hasFailure = manager.doctorError != nil || (doc != nil && (doc!.shards_decrypted < doc!.shards_found || !doc!.errors.isEmpty))
        let statusText: String = {
            if let doc {
                return "\(doc.shards_decrypted) / \(doc.shards_found) 通过"
            }
            if manager.doctorError != nil {
                return "失败"
            }
            return "未运行"
        }()

        return HStack(alignment: .top, spacing: 12) {
            if doc != nil || manager.doctorError != nil {
                ResultCircleBadge(success: !hasFailure, size: 18)
                    .padding(.top, 1)
            } else {
                Circle()
                    .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                    .frame(width: 18, height: 18)
                    .padding(.top, 1)
            }

            VStack(alignment: .leading, spacing: 3) {
                HStack {
                    Text("SQLCipher 数据库解密")
                        .font(.body.weight(.medium))
                        .foregroundStyle(.primary)
                    Spacer()
                    Text(statusText)
                        .font(hasFailure ? .body.weight(.semibold) : .body)
                        .foregroundStyle(hasFailure ? DS.redText : .secondary)
                        .monospacedDigit()
                }
                if let err = manager.doctorError, !err.isEmpty {
                    Text(err)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                } else if let errors = doc?.errors, !errors.isEmpty {
                    ForEach(errors.prefix(3), id: \.self) { err in
                        Text(err)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    }
                }
            }
        }
        .padding(.vertical, 10)
    }

    private var doctorRowV2Key: some View {
        let doc = manager.doctorReport
        let ok = doc?.v2_key_detected == true
        let text = doc == nil ? "未运行" : (ok ? "已发现" : "未找到")

        return HStack(spacing: 12) {
            if doc != nil {
                ResultCircleBadge(success: ok, size: 18)
            } else {
                Circle().strokeBorder(DS.tertiaryLabel, lineWidth: 1.5).frame(width: 18, height: 18)
            }
            Text("图片 V2 AES 密钥")
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(text)
                .font((!ok && doc != nil) ? .body.weight(.semibold) : .body)
                .foregroundStyle((!ok && doc != nil) ? DS.redText : .secondary)
        }
        .frame(height: 40)
    }

    private var doctorRowXorTail: some View {
        let doc = manager.doctorReport
        let text: String = {
            guard let doc else { return "未运行" }
            if let key = doc.xor_tail_key {
                return String(format: "通过 (0x%02X)", key)
            }
            return "通过"
        }()

        return HStack(spacing: 12) {
            if doc != nil {
                ResultCircleBadge(success: true, size: 18)
            } else {
                Circle().strokeBorder(DS.tertiaryLabel, lineWidth: 1.5).frame(width: 18, height: 18)
            }
            Text("XOR 尾字节检测")
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(text)
                .font(.body)
                .foregroundStyle(.secondary)
                .monospacedDigit()
        }
        .frame(height: 40)
    }

    private var doctorRowDiskAccess: some View {
        let title = manager.wechatVersion.map { "完全磁盘访问权限 · 微信 \($0)" } ?? "完全磁盘访问权限"
        return HStack(spacing: 12) {
            ResultCircleBadge(success: manager.hasFullDiskAccess, size: 18)
            Text(title)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(manager.hasFullDiskAccess ? "已授权" : "未授权")
                .font(manager.hasFullDiskAccess ? .body : .body.weight(.semibold))
                .foregroundStyle(manager.hasFullDiskAccess ? Color.secondary : DS.redText)
        }
        .frame(height: 40)
    }

    private var serverConnectionCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                Text("服务端连接")
                    .font(.headline)
                    .foregroundStyle(.primary)
                    .padding(.bottom, 6)

                kvRow(key: "服务器") {
                    Text(manager.config.serverHostDisplay)
                        .font(.body)
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }

                Divider()

                kvRow(key: "上次成功推送") {
                    Text(manager.lastSuccessfulPushDate.map { Format.relativeDayTime($0) } ?? "尚未推送")
                        .font(.body)
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                }

                Divider()

                kvRow(key: "Sync Token") {
                    HStack(spacing: 8) {
                        Text(manager.maskedTokenDisplay)
                            .font(.callout.monospaced())
                            .foregroundStyle(.primary)
                        if !manager.apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            Text("存于钥匙串")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                if let guidance = serverErrorGuidance {
                    Spacer(minLength: 14)
                    Text(guidance)
                        .font(.callout)
                        .lineSpacing(3)
                        .foregroundStyle(.primary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(
                            DS.redTint,
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var serverErrorGuidance: String? {
        switch manager.appHealth {
        case .authError(let code, _, _):
            if code == 503 {
                return "请在服务端环境变量中设置 WX_DB_SYNC_TOKEN 并重启服务，再到「设置 › 服务器」测试连接。"
            }
            return "请在服务端重新生成仅含同步权限的 Token，再到「设置 › 服务器」更新。"
        case .offline(_, let reason):
            return "当前无法连接归档服务器（\(reason)）。请检查网络或服务端状态，恢复后会自动补传。"
        default:
            return nil
        }
    }

    private func kvRow<V: View>(key: String, @ViewBuilder value: () -> V) -> some View {
        HStack(spacing: 0) {
            Text(key)
                .font(.body)
                .foregroundStyle(.secondary)
                .frame(width: 104, alignment: .leading)
            value()
            Spacer(minLength: 0)
        }
        .frame(height: 34)
    }

    private var logsCard: some View {
        ContentCard(paddingV: 14, paddingH: 18) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 16) {
                    Text("运行日志")
                        .font(.headline)
                        .foregroundStyle(.primary)

                    Picker("日志筛选", selection: $logFilter) {
                        Text("全部").tag(LogFilter.all)
                        Text("仅错误 \(errorLogCount)").tag(LogFilter.errorsOnly)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .controlSize(.small)
                    .fixedSize()

                    Spacer()

                    HStack(spacing: 16) {
                        Button {
                            manager.copyLogsToPasteboard(onlyErrors: logFilter == .errorsOnly)
                            copiedFeedback = true
                            Task {
                                try? await Task.sleep(for: .seconds(1.5))
                                copiedFeedback = false
                            }
                        } label: {
                            Label(copiedFeedback ? "已拷贝" : "拷贝", systemImage: copiedFeedback ? "checkmark" : "doc.on.doc")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(copiedFeedback ? DS.greenText : .primary)
                        }
                        .buttonStyle(.plain)

                        Button {
                            manager.clearLogs()
                        } label: {
                            Label("清空", systemImage: "trash")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(.primary)
                        }
                        .buttonStyle(.plain)
                    }
                }

                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        if displayedLogs.isEmpty {
                            Text("暂无日志")
                                .font(.callout.monospaced())
                                .foregroundStyle(.secondary)
                                .padding(.vertical, 12)
                                .padding(.horizontal, 12)
                        } else {
                            ForEach(displayedLogs) { entry in
                                HStack(alignment: .top, spacing: 14) {
                                    Text(Format.hmsMillis(entry.timestamp))
                                        .foregroundStyle(.secondary)
                                        .frame(width: 92, alignment: .leading)

                                    Text(entry.level.rawValue)
                                        .fontWeight(entry.level == .info ? .regular : .bold)
                                        .foregroundStyle(levelColor(entry.level))
                                        .frame(width: 44, alignment: .leading)

                                    Text(entry.module)
                                        .foregroundStyle(.secondary)
                                        .frame(width: 52, alignment: .leading)

                                    Text(entry.message)
                                        .foregroundStyle(.primary)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                }
                                .font(.callout.monospaced())
                                .lineSpacing(4)
                                .padding(.horizontal, 12)
                                .padding(.vertical, 3)
                                .background(entry.level == .error ? DS.redTint : .clear)
                            }
                        }
                    }
                    .padding(.vertical, 6)
                    .textSelection(.enabled)
                }
                .frame(minHeight: 230, maxHeight: 340)
                .background(
                    DS.sunken,
                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                )
            }
        }
    }

    private func levelColor(_ level: LogLevel) -> Color {
        switch level {
        case .info: .secondary
        case .warn: DS.orangeText
        case .error: DS.redText
        }
    }
}
