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
        }
        .toolbar(removing: .title)
        .toolbar(removing: .sidebarToggle)
        .background(DS.windowBackground)
    }

    private var sidebarContent: some View {
        List(SidebarSection.allCases, selection: $manager.selectedSection) { section in
            HStack(spacing: 10) {
                Image(systemName: section.icon)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(DS.accent)
                    .frame(width: 18, alignment: .center)

                Text(section.rawValue)
                    .font(.system(size: 13, weight: manager.selectedSection == section ? .semibold : .regular))
                    .foregroundStyle(DS.label)
                    .lineLimit(1)
                    .fixedSize(horizontal: true, vertical: false)

                Spacer(minLength: 4)

                if section == .queue && manager.queueBadgeCount > 0 {
                    SidebarBadgePill(count: manager.queueBadgeCount, fill: DS.orangeFill)
                        .accessibilityLabel("\(manager.queueBadgeCount) 批待补传")
                } else if section == .diagnostics && manager.diagnosticsBadgeCount > 0 {
                    SidebarBadgePill(count: manager.diagnosticsBadgeCount, fill: DS.redFill)
                        .accessibilityLabel("\(manager.diagnosticsBadgeCount) 个问题")
                }
            }
            .frame(height: 28)
            .tag(section)
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                Divider()
                    .padding(.bottom, 8)
                Text(manager.config.wxid.isEmpty ? "未识别微信账号" : manager.config.wxid)
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(DS.label)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(manager.config.serverHostDisplay)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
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
            .font(.system(size: 11, weight: .bold))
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
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(DS.label)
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

                Divider().overlay(DS.separator)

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

                Divider().overlay(DS.separator)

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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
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
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                        Spacer()
                        Text(Format.mibPair(usedBytes: manager.memoryUsedBytes, maxBytes: manager.memoryMaxBytes))
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(DS.label)
                            .monospacedDigit()
                    }
                    ProgressTrackBar(fraction: fraction, tint: barColor, height: 6)
                }

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(pendingRecords), label: "待发送记录")
                    PipelineMiniStat(value: Format.int(pendingBlobs), label: "待发送媒体")
                    PipelineMiniStat(value: "\(spills) 次", label: "硬盘溢写")
                    PipelineMiniStat(value: diskBatches == 0 ? "空" : "\(diskBatches) 批", label: "硬盘兜底队列")
                }

                Divider().overlay(DS.separator)

                Text("已追踪 \(manager.queue.cursorCount) 张表游标 · 30 天内待升阶媒体 \(manager.queue.pendingUpgrades.count) 项")
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
                    Spacer()
                    TimelineView(.periodic(from: .now, by: 30)) { context in
                        Text(Format.refreshAgo(manager.lastRemoteRefreshDate, now: context.date))
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
                    Spacer()
                    Button {
                        manager.selectedSection = .history
                    } label: {
                        HStack(spacing: 2) {
                            Text("查看全部 \(manager.history.count) 条")
                            Image(systemName: "chevron.right")
                                .font(.system(size: 10, weight: .semibold))
                        }
                        .font(.system(size: 12, weight: .medium))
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
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(DS.label)
                Text(subtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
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
    var valueColor: Color = DS.label
    var valueSize: CGFloat = 20

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(value)
                .font(.system(size: valueSize, weight: .semibold))
                .foregroundStyle(valueColor)
                .monospacedDigit()
                .lineLimit(1)
            Text(label)
                .font(.system(size: 12))
                .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 12, weight: .medium))
                    Text(title)
                        .font(.system(size: 12))
                }
                .foregroundStyle(DS.secondaryLabel)

                Text(value)
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(DS.label)
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.75)

                Text(detail)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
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
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(DS.label)

                        PillSegmentedControl(
                            selection: $filter,
                            options: [
                                .init(value: .all, label: "全部 \(manager.history.count)"),
                                .init(value: .succeeded, label: "成功 \(succeededCount)"),
                                .init(value: .failed, label: "失败 \(failedCount)"),
                            ],
                            height: 24
                        )

                        Spacer()

                        Text(averageDurationText)
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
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
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(DS.label)
                    } else {
                        Text("当前同步")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(DS.label)
                    }

                    Spacer()

                    if let fraction = progress.fraction {
                        Text("\(Int((fraction * 100).rounded()))%")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(DS.accentText)
                            .monospacedDigit()
                    }
                }

                ProgressTrackBar(fraction: progress.fraction, tint: DS.accent, height: 6)

                if let steps = progress.steps, !steps.isEmpty {
                    HStack(alignment: .top, spacing: 16) {
                        ForEach(steps) { step in
                            HStack(alignment: .top, spacing: 10) {
                                stepCircle(for: step.status)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(step.title)
                                        .font(.system(size: 13, weight: .semibold))
                                        .foregroundStyle(step.status == .pending ? DS.secondaryLabel : DS.label)
                                    Text(step.detail)
                                        .font(.system(size: 12))
                                        .foregroundStyle(DS.secondaryLabel)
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
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(DS.secondaryLabel)
            .padding(.vertical, 6)

            if entries.isEmpty {
                Divider().overlay(DS.separator)
                Text("暂无同步记录")
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.vertical, 14)
            } else {
                ForEach(entries) { item in
                    Divider().overlay(DS.separator)
                    HStack(spacing: 12) {
                        ResultCircleBadge(success: item.success, size: 18)
                            .frame(width: 22, alignment: .leading)

                        Text(includeDayPrefix ? Format.relativeDayTime(item.timestamp) : Format.hms(item.timestamp))
                            .font(.system(size: 13))
                            .foregroundStyle(DS.label)
                            .monospacedDigit()
                            .frame(width: includeDayPrefix ? 124 : 84, alignment: .leading)

                        TriggerTag(trigger: item.trigger)
                            .frame(width: 68, alignment: .leading)

                        Text(item.summary)
                            .font(.system(size: 13))
                            .foregroundStyle(
                                !item.success
                                    ? DS.redText
                                    : (item.isNoChange ? DS.secondaryLabel : DS.label)
                            )
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text(Format.durationSeconds(item.durationSeconds))
                            .font(.system(size: 13))
                            .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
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
                            .foregroundStyle(DS.label)
                            .monospacedDigit()
                        Text(" / \(maxMiB) MiB")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                    }
                    Spacer()
                    if manager.realtimeSpool?.has_disk_spillover == true {
                        Text("断网超过 \(Format.intervalLabel(manager.config.spillAfterSeconds))，已开始溢写硬盘")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                            .lineLimit(1)
                    }
                }

                ProgressTrackBar(fraction: fraction, tint: barColor, height: 8)

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(pendingRecords), label: "待发送记录", valueSize: 18)
                    PipelineMiniStat(value: Format.int(pendingBlobs), label: "待发送媒体", valueSize: 18)
                    PipelineMiniStat(
                        value: "\(spills) 次",
                        label: "硬盘溢写",
                        valueColor: spills > 0 ? DS.orangeText : DS.label,
                        valueSize: 18
                    )
                    PipelineMiniStat(value: Format.int(recalls), label: "防撤回捕获", valueSize: 18)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
                    Spacer()
                    if manager.realtimeRunning {
                        StatusPill(text: "实时监听在线", dotColor: DS.green, textColor: DS.greenText, background: DS.greenTint)
                    } else {
                        StatusPill(text: "实时监听未运行", dotColor: DS.tertiaryLabel, textColor: DS.secondaryLabel, background: DS.sunken)
                    }
                }

                Spacer(minLength: 24)

                HStack(spacing: 12) {
                    PipelineMiniStat(value: Format.int(manager.queue.cursorCount), label: "数据库表游标", valueSize: 24)
                    PipelineMiniStat(value: Format.int(manager.realtimeMessageShards), label: "监听中消息分片", valueSize: 24)
                    PipelineMiniStat(value: Format.int(manager.realtimeMediaShards), label: "监听中语音分片", valueSize: 24)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)
                    Spacer()
                    Button {
                        manager.revealOutboxInFinder()
                    } label: {
                        HStack(spacing: 2) {
                            Text("在访达中显示")
                            Image(systemName: "chevron.right")
                                .font(.system(size: 10, weight: .semibold))
                        }
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(DS.accentText)
                    }
                    .buttonStyle(.plain)
                }

                if manager.queue.outboxBatches.isEmpty {
                    Text("队列为空")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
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
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.vertical, 6)

                    ForEach(manager.queue.outboxBatches) { batch in
                        Divider().overlay(DS.separator)
                        HStack(spacing: 12) {
                            HStack(spacing: 8) {
                                Image(systemName: "doc")
                                    .font(.system(size: 13))
                                    .foregroundStyle(DS.secondaryLabel)
                                Text(batch.name)
                                    .font(.system(size: 12, design: .monospaced))
                                    .foregroundStyle(DS.label)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            Text(Format.bytes(batch.bytes))
                                .font(.system(size: 13))
                                .foregroundStyle(DS.label)
                                .monospacedDigit()
                                .frame(width: 96, alignment: .trailing)

                            Text(Format.relativeDayTime(batch.modified))
                                .font(.system(size: 13))
                                .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)

                    Text("\(manager.queue.pendingUpgrades.count) 项")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(DS.label)
                        .monospacedDigit()
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(DS.sunken, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                    Text("原图或原视频下载后自动替换")
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)

                    Spacer()

                    if !manager.queue.pendingUpgrades.isEmpty {
                        Button {
                            showAllUpgrades = true
                        } label: {
                            HStack(spacing: 2) {
                                Text("查看全部")
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 10, weight: .semibold))
                            }
                            .font(.system(size: 12, weight: .medium))
                            .foregroundStyle(DS.accentText)
                        }
                        .buttonStyle(.plain)
                    }
                }

                if manager.queue.pendingUpgrades.isEmpty {
                    Text("暂无待升阶媒体")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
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
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(DS.secondaryLabel)
            .padding(.vertical, 6)

            ForEach(items) { item in
                Divider().overlay(DS.separator)
                HStack(spacing: 12) {
                    HStack(spacing: 8) {
                        Image(systemName: item.isVideo ? "video" : "photo")
                            .font(.system(size: 13))
                            .foregroundStyle(DS.accent)
                        Text(item.roleDisplay)
                            .font(.system(size: 13))
                            .foregroundStyle(DS.label)
                    }
                    .frame(width: 96, alignment: .leading)

                    Text(item.qualityDisplay)
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 2)
                        .background(DS.sunken, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .frame(width: 112, alignment: .leading)

                    Text("\(item.media_md5.prefix(8))…")
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(DS.label)
                        .frame(width: 140, alignment: .leading)

                    Text(item.room_id)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(DS.secondaryLabel)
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
                    .font(.system(size: 15, weight: .semibold))
                Spacer()
                Button("完成") {
                    dismiss()
                }
                .buttonStyle(.borderedProminent)
                .tint(DS.action)
                .controlSize(.small)
            }

            ScrollView {
                PendingUpgradesTable(items: items)
            }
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)

                    if let dt = manager.lastDoctorDate {
                        let dur = manager.lastDoctorDuration.map { " · \(Format.durationSeconds($0))" } ?? ""
                        Text("上次运行 \(Format.hms(dt))\(dur)")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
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
                                    .font(.system(size: 10))
                                    .foregroundStyle(DS.accent)
                            }
                            Text(manager.isRunningDoctor ? "自检中…" : "运行自检")
                                .font(.system(size: 12, weight: .medium))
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
                Divider().overlay(DS.separator)
                doctorRowV2Key
                Divider().overlay(DS.separator)
                doctorRowXorTail
                Divider().overlay(DS.separator)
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
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(DS.label)
                    Spacer()
                    Text(statusText)
                        .font(.system(size: 13, weight: hasFailure ? .semibold : .regular))
                        .foregroundStyle(hasFailure ? DS.redText : DS.secondaryLabel)
                        .monospacedDigit()
                }
                if let err = manager.doctorError, !err.isEmpty {
                    Text(err)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(DS.secondaryLabel)
                        .textSelection(.enabled)
                } else if let errors = doc?.errors, !errors.isEmpty {
                    ForEach(errors.prefix(3), id: \.self) { err in
                        Text(err)
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(DS.secondaryLabel)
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
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(DS.label)
            Spacer()
            Text(text)
                .font(.system(size: 13, weight: (!ok && doc != nil) ? .semibold : .regular))
                .foregroundStyle((!ok && doc != nil) ? DS.redText : DS.secondaryLabel)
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
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(DS.label)
            Spacer()
            Text(text)
                .font(.system(size: 13))
                .foregroundStyle(DS.secondaryLabel)
                .monospacedDigit()
        }
        .frame(height: 40)
    }

    private var doctorRowDiskAccess: some View {
        let title = manager.wechatVersion.map { "完全磁盘访问权限 · 微信 \($0)" } ?? "完全磁盘访问权限"
        return HStack(spacing: 12) {
            ResultCircleBadge(success: manager.hasFullDiskAccess, size: 18)
            Text(title)
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(DS.label)
            Spacer()
            Text(manager.hasFullDiskAccess ? "已授权" : "未授权")
                .font(.system(size: 13, weight: manager.hasFullDiskAccess ? .regular : .semibold))
                .foregroundStyle(manager.hasFullDiskAccess ? DS.secondaryLabel : DS.redText)
        }
        .frame(height: 40)
    }

    private var serverConnectionCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                Text("服务端连接")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(DS.label)
                    .padding(.bottom, 6)

                kvRow(key: "服务器") {
                    Text(manager.config.serverHostDisplay)
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }

                Divider().overlay(DS.separator)

                kvRow(key: "上次成功推送") {
                    Text(manager.lastSuccessfulPushDate.map { Format.relativeDayTime($0) } ?? "尚未推送")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .monospacedDigit()
                }

                Divider().overlay(DS.separator)

                kvRow(key: "Sync Token") {
                    HStack(spacing: 8) {
                        Text(manager.maskedTokenDisplay)
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(DS.label)
                        if !manager.apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            Text("存于钥匙串")
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                    }
                }

                if let guidance = serverErrorGuidance {
                    Spacer(minLength: 14)
                    Text(guidance)
                        .font(.system(size: 12))
                        .lineSpacing(3)
                        .foregroundStyle(DS.label)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(DS.redTint, in: RoundedRectangle(cornerRadius: DS.innerBlockRadius, style: .continuous))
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
                .font(.system(size: 13))
                .foregroundStyle(DS.secondaryLabel)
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
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(DS.label)

                    PillSegmentedControl(
                        selection: $logFilter,
                        options: [
                            .init(value: .all, label: "全部"),
                            .init(value: .errorsOnly, label: "仅错误 \(errorLogCount)"),
                        ],
                        height: 24
                    )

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
                            HStack(spacing: 4) {
                                Image(systemName: copiedFeedback ? "checkmark" : "doc.on.doc")
                                    .font(.system(size: 12))
                                Text(copiedFeedback ? "已拷贝" : "拷贝")
                                    .font(.system(size: 12, weight: .medium))
                            }
                            .foregroundStyle(copiedFeedback ? DS.greenText : DS.label)
                        }
                        .buttonStyle(.plain)

                        Button {
                            manager.clearLogs()
                        } label: {
                            HStack(spacing: 4) {
                                Image(systemName: "trash")
                                    .font(.system(size: 12))
                                Text("清空")
                                    .font(.system(size: 12, weight: .medium))
                            }
                            .foregroundStyle(DS.label)
                        }
                        .buttonStyle(.plain)
                    }
                }

                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        if displayedLogs.isEmpty {
                            Text("暂无日志")
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(DS.secondaryLabel)
                                .padding(.vertical, 12)
                                .padding(.horizontal, 12)
                        } else {
                            ForEach(displayedLogs) { entry in
                                HStack(alignment: .top, spacing: 14) {
                                    Text(Format.hmsMillis(entry.timestamp))
                                        .foregroundStyle(DS.secondaryLabel)
                                        .frame(width: 92, alignment: .leading)

                                    Text(entry.level.rawValue)
                                        .fontWeight(entry.level == .info ? .regular : .bold)
                                        .foregroundStyle(levelColor(entry.level))
                                        .frame(width: 44, alignment: .leading)

                                    Text(entry.module)
                                        .foregroundStyle(DS.secondaryLabel)
                                        .frame(width: 52, alignment: .leading)

                                    Text(entry.message)
                                        .foregroundStyle(DS.label)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                }
                                .font(.system(size: 12, design: .monospaced))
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
                .background(DS.sunken, in: RoundedRectangle(cornerRadius: DS.innerBlockRadius, style: .continuous))
            }
        }
    }

    private func levelColor(_ level: LogLevel) -> Color {
        switch level {
        case .info: DS.secondaryLabel
        case .warn: DS.orangeText
        case .error: DS.redText
        }
    }
}
