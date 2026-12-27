import SwiftUI

/// Transfer Queue page implementing HANDOFF §4.6:
/// - Top MainGrid: Memory Buffer (lead) + Disk Queue (side, equal height)
/// - Single-line tracking summary caption
/// - Conditional Pending Backfill Batches flat table (aligned to MainGrid)
/// - Sticky Pending Media Upgrades section ("等待原图或原视频") with filter segmented control
struct QueuePage: View {
    enum UpgradeFilter: Hashable {
        case all
        case image
        case video
    }

    let manager: SyncManager
    @State private var upgradeFilter: UpgradeFilter = .all
    @State private var revealedFeedback: Bool = false
    @State private var stackTopY: CGFloat = 0
    @State private var headerTopY: CGFloat = 0
    @State private var preHeaderHeight: CGFloat = 0

    private var imageCount: Int {
        manager.queue.pendingUpgrades.filter(\.isImage).count
    }

    private var videoCount: Int {
        manager.queue.pendingUpgrades.filter(\.isVideo).count
    }

    private var filteredUpgrades: [PendingUpgradeItem] {
        switch upgradeFilter {
        case .all:
            manager.queue.pendingUpgrades
        case .image:
            manager.queue.pendingUpgrades.filter(\.isImage)
        case .video:
            manager.queue.pendingUpgrades.filter(\.isVideo)
        }
    }

    private let upgradeLeadWeights: [CGFloat] = [18, 22, 26.7]

    private var upgradesHeaderTopShieldHeight: CGFloat {
        let pinnedOverflow = headerTopY - (stackTopY + preHeaderHeight)
        guard pinnedOverflow > 0.5 else { return 0 }
        return min(DS.headerHeight, ceil(pinnedOverflow) + 2)
    }

    var body: some View {
        LazyVStack(alignment: .leading, spacing: 0, pinnedViews: [.sectionHeaders]) {
            VStack(alignment: .leading, spacing: 0) {
                topBufferGrid

                Text(trackingSummaryText)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .monospacedDigit()
                    .padding(.top, 10)
                    .padding(.leading, 20)

                if !manager.remainingOutboxBatches.isEmpty {
                    pendingBatchesSection
                        .padding(.top, 26)
                }

                Color.clear.frame(height: 14)
            }
            .onGeometryChange(for: CGFloat.self) { proxy in
                proxy.size.height
            } action: { newHeight in
                if newHeight > 0 && abs(newHeight - preHeaderHeight) >= 0.5 {
                    preHeaderHeight = newHeight
                }
            }

            Section {
                if filteredUpgrades.isEmpty {
                    Text("没有等待原图或原视频的项目")
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .padding(.vertical, 14)
                } else {
                    ForEach(Array(filteredUpgrades.enumerated()), id: \.element.id) { index, item in
                        if index > 0 {
                            WxDivider()
                        }
                        upgradeRow(item)
                    }
                }
            } header: {
                pinnedUpgradesHeader
            }
        }
        .onGeometryChange(for: CGFloat.self) { proxy in
            proxy.frame(in: .scrollView).minY
        } action: { newY in
            if abs(newY - stackTopY) >= 0.5 {
                stackTopY = newY
            }
        }
    }

    // MARK: - Top Two Groups (MainGrid, Equal Height)

    @ViewBuilder
    private var topBufferGrid: some View {
        if manager.config.pureMemoryMode, case .offline(let since, let batches) = manager.appStatus, batches == 0 {
            TimelineView(.periodic(from: .now, by: 1.0)) { context in
                bufferGridContent(now: context.date, offlineSince: since)
            }
        } else {
            bufferGridContent(now: Date(), offlineSince: manager.offlineSince)
        }
    }

    private func bufferGridContent(now: Date, offlineSince: Date?) -> some View {
        let status = manager.appStatus
        let pureMemory = manager.config.pureMemoryMode
        let remainingBatches = manager.remainingBatchCount
        let maxMiB = max(1, Int((Double(manager.memoryMaxBytes) / (1024.0 * 1024.0)).rounded()))
        let pendingRecords = manager.realtimeSpool?.pending_records ?? 0
        let pendingBlobs = manager.realtimeSpool?.pending_blobs ?? 0

        let barColor: Color = status.isOffline ? DS.orange : (status.isServerRejected ? DS.red : DS.accent)

        let memTopNote: String = {
            if !pureMemory {
                if status.isOffline, remainingBatches > 0, let lastSpill = manager.lastDiskSpillTime {
                    return "上次写入硬盘 \(Format.hms(lastSpill))"
                }
                if status.isServerRejected {
                    return "推送已暂停"
                }
                return "纯内存已关闭"
            }
            if status.isOffline {
                if remainingBatches > 0, let lastSpill = manager.lastDiskSpillTime {
                    return "上次写入硬盘 \(Format.hms(lastSpill))"
                }
                if let since = offlineSince {
                    let elapsed = max(0, Int(now.timeIntervalSince(since)))
                    let left = max(0, manager.config.spillAfterSeconds - elapsed)
                    return "\(Format.span(seconds: left))后写入硬盘"
                }
                return "\(Format.span(seconds: manager.config.spillAfterSeconds))后写入硬盘"
            }
            if status.isServerRejected {
                return "推送已暂停"
            }
            return "每 \(manager.config.flushIntervalSeconds) 秒推送"
        }()

        let memWaitNote: String = {
            if pendingRecords < 1 && pendingBlobs < 1 {
                return pureMemory ? "没有待发送的数据" : "纯内存缓冲已关闭，新消息直接写入硬盘队列"
            }
            if pendingBlobs > 0 {
                return "待发送 \(Format.int(pendingRecords)) 条记录、\(Format.int(pendingBlobs)) 个媒体"
            }
            return "待发送 \(Format.int(pendingRecords)) 条记录"
        }()

        let diskSubtitle: String = {
            if remainingBatches == 0 {
                return pureMemory
                    ? "断网超过 \(Format.spillIntervalLabel(manager.config.spillAfterSeconds))时启用"
                    : "纯内存已关闭，新消息直接写入硬盘队列"
            }
            let mb = Format.mbDecimal(manager.remainingDiskBytes)
            if manager.queue.stagedFileCount > 0 {
                return "\(Format.int(manager.queue.stagedFileCount)) 个媒体，共 \(mb) MB"
            }
            return "共 \(mb) MB"
        }()

        return MainGrid(alignment: .top) {
            WxGroupBox(cornerRadius: DS.groupRadius, paddingHorizontal: 20, paddingTop: 14, paddingBottom: 16) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack {
                        Text("内存缓冲")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Spacer()
                        Text(memTopNote)
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                    }

                    HStack(alignment: .firstTextBaseline, spacing: 0) {
                        Text(Format.mibCompact(manager.memoryUsedBytes))
                            .font(.system(size: 26, weight: .semibold))
                            .tracking(-0.2)
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                        Text(" / \(maxMiB) MiB")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                    }
                    .frame(height: 32, alignment: .leading)
                    .padding(.top, 4)

                    WxProgressTrack(
                        fraction: manager.memoryUsageFraction,
                        tint: barColor,
                        height: 6,
                        accessibilityLabelText: "内存缓冲占用"
                    )
                    .padding(.top, 6)
                    .padding(.bottom, 9)

                    Text(memWaitNote)
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                }
            }
            .frame(maxHeight: .infinity, alignment: .topLeading)
        } side: {
            WxGroupBox(cornerRadius: DS.groupRadius, paddingHorizontal: 20, paddingTop: 14, paddingBottom: 16) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack {
                        Text("硬盘队列")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Spacer()
                        if remainingBatches > 0 {
                            WxActionLink(
                                title: revealedFeedback ? "已在访达中打开" : "在访达中显示",
                                showChevron: true
                            ) {
                                manager.revealOutboxInFinder()
                                revealedFeedback = true
                                Task {
                                    try? await Task.sleep(for: .seconds(1.5))
                                    revealedFeedback = false
                                }
                            }
                        }
                    }

                    HStack(alignment: .firstTextBaseline, spacing: 0) {
                        Text(remainingBatches > 0 ? "\(remainingBatches)" : "空")
                            .font(.system(size: 26, weight: .semibold))
                            .tracking(-0.2)
                            .foregroundStyle(status.isOffline && remainingBatches > 0 ? DS.orangeText : Color.primary)
                            .monospacedDigit()
                        if remainingBatches > 0 {
                            Text(" 批")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                    }
                    .frame(height: 32, alignment: .leading)
                    .padding(.top, 4)

                    Spacer(minLength: 8)

                    Text(diskSubtitle)
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                }
                .frame(maxHeight: .infinity, alignment: .topLeading)
            }
            .frame(maxHeight: .infinity, alignment: .topLeading)
        }
        .fixedSize(horizontal: false, vertical: true)
    }

    private var trackingSummaryText: String {
        let base = "正在追踪 \(Format.int(manager.trackedTableCount)) 张数据库表"
        if manager.config.realtimeEnabled {
            return "\(base)、\(Format.int(manager.realtimeMessageShards)) 个消息分片、\(Format.int(manager.realtimeMediaShards)) 个语音分片"
        }
        return "\(base)，未监听分片"
    }

    // MARK: - Pending Backfill Batches

    private var pendingBatchesSection: some View {
        let isBackfill: Bool = {
            if case .syncing(let p) = manager.appStatus { return p.isBackfill }
            return false
        }()
        let batches = manager.remainingOutboxBatches

        return VStack(alignment: .leading, spacing: 0) {
            Text("待补传批次")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)
                .frame(minHeight: 26, alignment: .leading)
                .padding(.bottom, 8)

            ForEach(Array(batches.enumerated()), id: \.element.id) { index, batch in
                WxDivider()
                MainGrid(alignment: .center) {
                    HStack(spacing: 8) {
                        Image(systemName: "doc")
                            .font(.system(size: 15))
                            .foregroundStyle(.primary)
                        Text(batch.name)
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        if isBackfill && index == 0 {
                            Text("上传中")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(DS.accentText)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 1)
                                .background(DS.accentTint, in: Capsule())
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                } side: {
                    HStack(spacing: 0) {
                        Text("\(Format.mbDecimal(batch.bytes)) MB")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text("\(Format.hms(batch.modified)) 写入")
                            .font(.system(size: 13))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                            .frame(maxWidth: .infinity, alignment: .trailing)
                    }
                }
                .padding(.vertical, 9)
                .accessibilityElement(children: .combine)
            }
        }
    }

    // MARK: - Pending Media Upgrades (Pinned Header)

    private var pinnedUpgradesHeader: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 14) {
                Text("等待原图或原视频")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                WxSegmentedPicker(
                    options: [
                        WxSegmentOption(value: UpgradeFilter.all, label: "全部 \(manager.queue.pendingUpgrades.count)"),
                        WxSegmentOption(value: UpgradeFilter.image, label: "图片 \(imageCount)"),
                        WxSegmentOption(value: UpgradeFilter.video, label: "视频 \(videoCount)"),
                    ],
                    selection: $upgradeFilter,
                    accessibilityLabelText: "筛选媒体类型"
                )

                Spacer(minLength: 8)

                Text("在微信里打开后自动替换")
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .lineLimit(1)
            }
            .frame(height: 44)

            MainGrid(alignment: .center) {
                ProportionalRowLayout(weights: upgradeLeadWeights, alignment: .center) {
                    headerCell("类型")
                    headerCell("当前画质")
                    headerCell("媒体哈希")
                }
            } side: {
                headerCell("所属会话")
            }
            .padding(.top, 4)
            .padding(.bottom, 8)

            WxDivider()
        }
        .background(alignment: .bottom) {
            DS.window
                .padding(.horizontal, -DS.pagePaddingX)
                .padding(.top, -upgradesHeaderTopShieldHeight)
        }
        .onGeometryChange(for: CGFloat.self) { proxy in
            proxy.frame(in: .scrollView).minY
        } action: { newY in
            if abs(newY - headerTopY) >= 0.5 {
                headerTopY = newY
            }
        }
        .zIndex(10)
    }

    private func headerCell(_ title: String) -> some View {
        Text(title)
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(DS.secondaryLabel)
            .lineLimit(1)
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func upgradeRow(_ item: PendingUpgradeItem) -> some View {
        let hashDisplay = item.media_md5.isEmpty
            ? (item.filename ?? "—")
            : "\(item.media_md5.prefix(8))…"

        return MainGrid(alignment: .center) {
            ProportionalRowLayout(weights: upgradeLeadWeights, alignment: .center) {
                HStack(spacing: 8) {
                    Image(systemName: item.roleIcon)
                        .font(.system(size: 15))
                        .foregroundStyle(.primary)
                    Text(item.roleDisplay)
                        .font(.system(size: 13))
                        .foregroundStyle(.primary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                Text(item.qualityDisplay)
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                    .frame(maxWidth: .infinity, alignment: .leading)

                Text(hashDisplay)
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(DS.secondaryLabel)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        } side: {
            Text(item.room_id)
                .font(.system(size: 12, design: .monospaced))
                .foregroundStyle(DS.secondaryLabel)
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.vertical, 10)
        .accessibilityElement(children: .combine)
    }
}
