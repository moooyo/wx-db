import SwiftUI

struct OverviewPage: View {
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

                autoSyncToggleRow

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

    @ViewBuilder
    private var autoSyncToggleRow: some View {
        let intervalText = "每 \(Format.intervalLabel(manager.config.syncIntervalSeconds))"
        let binding = Binding(
            get: { manager.config.autoSyncEnabled },
            set: { manager.toggleAutoSync($0) }
        )

        if manager.config.autoSyncEnabled, let next = manager.nextCatchupDate {
            TimelineView(.periodic(from: .now, by: 30.0)) { context in
                ControlToggleRow(
                    icon: "timer",
                    title: "定期兜底同步",
                    subtitle: "\(intervalText) · \(Format.countdownCoarse(until: next, now: context.date))",
                    isOn: binding
                )
            }
        } else {
            ControlToggleRow(
                icon: "timer",
                title: "定期兜底同步",
                subtitle: manager.config.autoSyncEnabled ? intervalText : "\(intervalText) · 已暂停",
                isOn: binding
            )
        }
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
                    if let lastRefresh = manager.lastRemoteRefreshDate {
                        TimelineView(.periodic(from: .now, by: 60.0)) { context in
                            Text(Format.refreshAgo(lastRefresh, now: context.date))
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        }
                    } else {
                        Text(Format.refreshAgo(nil))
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
