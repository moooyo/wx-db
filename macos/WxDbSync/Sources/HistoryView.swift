import SwiftUI

/// Sync History page implementing HANDOFF §4.5:
/// - Conditional live-sync progress group at top (4 steps when step progress exists; title + elapsed only when indeterminate)
/// - Sticky filter bar + 8-column header pinned seamlessly below StatusHeader via `LazyVStack(pinnedViews: .sectionHeaders)`
/// - Quiet gray success rows (no checkmarks), red icon + "查看日志" + indented consequence line for failures
struct HistoryPage: View {
    enum Filter: Hashable {
        case all
        case succeeded
        case failed
    }

    @Bindable var manager: SyncManager
    @State private var filter: Filter = .all
    @State private var stackTopY: CGFloat = 0
    @State private var headerTopY: CGFloat = 0
    @State private var liveGroupHeight: CGFloat = 0

    static func emptyStateMessage(totalHistoryCount: Int) -> String {
        totalHistoryCount == 0
            ? "首次同步完成后，记录会显示在这里"
            : "当前筛选条件下暂无同步记录"
    }

    static func formattedCountCells(for item: SyncHistoryEntry) -> (records: String, media: String, batches: String) {
        let hideCounts = !item.success || item.isNoChange
        let recText = (hideCounts || item.recordsExtracted == 0) ? "" : Format.int(item.recordsExtracted)
        let medText = (hideCounts || item.blobsStaged == 0) ? "" : Format.int(item.blobsStaged)
        let batText = (hideCounts || item.batchesDelivered == 0) ? "" : Format.int(item.batchesDelivered)
        return (recText, medText, batText)
    }

    private var hasLiveSyncGroup: Bool {
        if case .syncing = manager.appStatus { return true }
        return false
    }

    private var headerTopShieldHeight: CGFloat {
        guard hasLiveSyncGroup else { return DS.headerHeight }
        let pinnedOverflow = headerTopY - (stackTopY + liveGroupHeight)
        guard pinnedOverflow > 0.5 else { return 0 }
        return min(DS.headerHeight, ceil(pinnedOverflow) + 2)
    }

    private var succeededCount: Int {
        manager.history.filter(\.success).count
    }

    private var failedCount: Int {
        manager.history.filter { !$0.success }.count
    }

    private var filteredEntries: [SyncHistoryEntry] {
        switch filter {
        case .all:
            manager.history
        case .succeeded:
            manager.history.filter(\.success)
        case .failed:
            manager.history.filter { !$0.success }
        }
    }

    private let leadWeights: [CGFloat] = [7, 11, 9, 9, 9, 8, 9]

    var body: some View {
        LazyVStack(alignment: .leading, spacing: 0, pinnedViews: [.sectionHeaders]) {
            if case .syncing(let progress) = manager.appStatus {
                liveSyncGroup(progress: progress)
                    .padding(.bottom, 14)
                    .onGeometryChange(for: CGFloat.self) { proxy in
                        proxy.size.height
                    } action: { newHeight in
                        if newHeight > 0 && abs(newHeight - liveGroupHeight) >= 0.5 {
                            liveGroupHeight = newHeight
                        }
                    }
            }

            Section {
                if filteredEntries.isEmpty {
                    Text(Self.emptyStateMessage(totalHistoryCount: manager.history.count))
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .padding(.vertical, 14)
                } else {
                    let displayRows = Array(filteredEntries.prefix(30))
                    ForEach(Array(displayRows.enumerated()), id: \.element.id) { index, item in
                        let dayLabel = Format.historyDayLabel(item.timestamp)
                        let prevDayLabel = index > 0 ? Format.historyDayLabel(displayRows[index - 1].timestamp) : nil
                        let showDay = dayLabel != prevDayLabel

                        if index > 0 {
                            WxDivider()
                        }
                        historyRow(item: item, dayLabel: dayLabel, showDay: showDay)
                    }
                }
            } header: {
                pinnedHeader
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

    // MARK: - Live Sync Progress Group

    private func liveSyncGroup(progress: SyncProgress) -> some View {
        TimelineView(.periodic(from: .now, by: 1.0)) { context in
            let elapsed = max(0, Int(context.date.timeIntervalSince(progress.startedAt)))
            WxGroupBox(cornerRadius: DS.groupRadius, paddingHorizontal: 20, paddingTop: 16, paddingBottom: 18) {
                VStack(alignment: .leading, spacing: 14) {
                    HStack(spacing: 8) {
                        Text(progress.liveTitle)
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Spacer()
                        Text("\(Format.hms(progress.startedAt)) 开始，已用 \(elapsed) 秒")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                    }

                    // HANDOFF §9: Omit the 4-step breakdown when the engine cannot report step progress.
                    if let activeStep = progress.step {
                        let orderedSteps = SyncStepStage.orderedSteps(isBackfill: progress.isBackfill)
                        let activeIndex = activeStep.stepIndex(isBackfill: progress.isBackfill)
                        HStack(alignment: .top, spacing: 16) {
                            ForEach(Array(orderedSteps.enumerated()), id: \.element) { idx, stage in
                                let isDone = idx < activeIndex
                                let isCurrent = idx == activeIndex
                                let dotState: CheckIconState = isDone ? .ok : (isCurrent ? .running : .pendingOutline)
                                let note = progress.stepNote(for: stage, trackedTables: manager.trackedTableCount)

                                HStack(alignment: .top, spacing: 10) {
                                    WxCheckDot(
                                        state: dotState,
                                        size: 22,
                                        accessibilityLabelText: isDone ? "已完成" : (isCurrent ? "进行中" : "未开始")
                                    )
                                    VStack(alignment: .leading, spacing: 0) {
                                        Text(stage.title(isBackfill: progress.isBackfill))
                                            .font(.system(size: 13, weight: .semibold))
                                            .foregroundStyle(idx > activeIndex ? DS.secondaryLabel : Color.primary)
                                            .frame(height: 22, alignment: .leading)
                                        if !note.isEmpty {
                                            Text(note)
                                                .font(.system(size: 12))
                                                .foregroundStyle(DS.secondaryLabel)
                                                .monospacedDigit()
                                                .lineLimit(1)
                                        }
                                    }
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                }
                                .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Pinned Filter Bar + Column Header

    private var pinnedHeader: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 14) {
                Text("最近 30 次")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                WxSegmentedPicker(
                    options: [
                        WxSegmentOption(value: Filter.all, label: "全部"),
                        WxSegmentOption(value: Filter.succeeded, label: "成功 \(succeededCount)"),
                        WxSegmentOption(value: Filter.failed, label: "失败 \(failedCount)"),
                    ],
                    selection: $filter,
                    accessibilityLabelText: "筛选同步记录"
                )

                Spacer(minLength: 0)
            }
            .frame(height: 44)

            MainGrid(alignment: .center) {
                ProportionalRowLayout(weights: leadWeights, alignment: .center) {
                    tableHeaderText("日期", alignment: .leading)
                    tableHeaderText("时间", alignment: .leading)
                    tableHeaderText("触发", alignment: .leading)
                    tableHeaderText("记录", alignment: .trailing)
                    tableHeaderText("媒体", alignment: .trailing)
                    tableHeaderText("批次", alignment: .trailing)
                    tableHeaderText("耗时", alignment: .trailing)
                }
            } side: {
                tableHeaderText("结果", alignment: .leading)
            }
            .padding(.top, 4)
            .padding(.bottom, 8)

            WxDivider()
        }
        .background(alignment: .bottom) {
            DS.window
                .padding(.horizontal, -DS.pagePaddingX)
                .padding(.top, -headerTopShieldHeight)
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

    private func tableHeaderText(_ title: String, alignment: Alignment) -> some View {
        Text(title)
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(DS.secondaryLabel)
            .lineLimit(1)
            .frame(maxWidth: .infinity, alignment: alignment)
    }

    // MARK: - Table Row

    private func historyRow(item: SyncHistoryEntry, dayLabel: String, showDay: Bool) -> some View {
        let counts = Self.formattedCountCells(for: item)
        let recText = counts.records
        let medText = counts.media
        let batText = counts.batches

        return MainGrid(alignment: .top) {
            ProportionalRowLayout(weights: leadWeights, alignment: .top) {
                Text(dayLabel)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)
                    .opacity(showDay ? 1 : 0)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(dayLabel)

                Text(Format.hms(item.timestamp))
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)

                Text(item.trigger.rawValue)
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)

                Text(recText)
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .trailing)

                Text(medText)
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .trailing)

                Text(batText)
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .trailing)

                Text(Format.durationSeconds(item.durationSeconds))
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .monospacedDigit()
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .trailing)
            }
        } side: {
            if item.success {
                Text(item.isNoChange ? "无变更" : "成功")
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                HStack(alignment: .top, spacing: 7) {
                    WxCheckDot(state: .bad, size: 16)
                        .padding(.top, 1)

                    VStack(alignment: .leading, spacing: 2) {
                        HStack(alignment: .center, spacing: 12) {
                            Text(item.summary)
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(DS.redText)
                                .lineLimit(1)
                            WxActionLink(title: "查看日志") {
                                manager.diagnosticsLogFilter = .errorsOnly
                                manager.selectedSection = .diagnostics
                            }
                        }
                        if let detail = item.failureDetail, !detail.isEmpty {
                            Text(detail)
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
        }
        .padding(.vertical, 10)
    }
}
