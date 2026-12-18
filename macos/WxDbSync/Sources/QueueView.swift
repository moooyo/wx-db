import SwiftUI

struct QueuePage: View {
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
                        Image(systemName: item.roleIcon)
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

                    Text(item.media_md5.isEmpty ? (item.filename ?? "—") : "\(item.media_md5.prefix(8))…")
                        .font(.callout.monospaced())
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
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
