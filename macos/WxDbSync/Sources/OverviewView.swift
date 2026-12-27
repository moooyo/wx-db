import SwiftUI

/// Overview page implementing HANDOFF §4.4:
/// 1. Data Flow Band (with conditional downward disk-queue branch when batches exist)
/// 2. Archive Totals (5 flat 26pt numbers aligned to the global MainGrid rail)
/// 3. Recent Syncs (lead) + Auto Sync & To-Do groups (side)
struct OverviewPage: View {
    @Bindable var manager: SyncManager
    var viewportHeight: CGFloat = 760
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            flowBandSection

            archiveTotalsSection
                .padding(.top, 30)

            MainGrid(alignment: .top) {
                recentSyncsSection
            } side: {
                VStack(alignment: .leading, spacing: 24) {
                    autoSyncSection
                    if !todoItems.isEmpty {
                        todoSection
                    }
                }
            }
            .padding(.top, 32)
        }
    }

    // MARK: - 1. Data Flow Band

    private var flowBandSection: some View {
        let status = manager.appStatus
        let remainingBatches = manager.remainingBatchCount
        let hasBranch = remainingBatches > 0
        let isOffline = status.isOffline
        let isRejected = status.isServerRejected
        let isBackfill: Bool = {
            if case .syncing(let p) = status { return p.isBackfill }
            return false
        }()
        let isFlowing = status.isSyncing || manager.directPushPulseActive
        let realtimeOn = manager.config.realtimeEnabled

        let lineA: FlowLineStyle = {
            if !realtimeOn && !status.isSyncing {
                return .dots(color: DS.flowIdle, animated: false)
            }
            if isOffline {
                return .dots(color: DS.orange, animated: false)
            }
            if isRejected {
                return .dots(color: DS.red, animated: false)
            }
            if isFlowing && !isBackfill {
                return .dots(color: DS.accent, animated: true)
            }
            return .solid(color: DS.flowIdle)
        }()

        let lineB: FlowLineStyle = {
            if isOffline {
                return .dots(color: hasBranch ? DS.orange : DS.flowIdle, animated: false)
            }
            if isRejected {
                return .dots(color: DS.flowIdle, animated: false)
            }
            if isFlowing && !isBackfill {
                return .dots(color: DS.accent, animated: true)
            }
            return .solid(color: DS.flowIdle)
        }()

        let lineE: FlowLineStyle = {
            if isOffline || isRejected {
                return .dots(color: DS.flowIdle, animated: false)
            }
            if isFlowing {
                return .dots(color: DS.accent, animated: true)
            }
            return .solid(color: DS.flowIdle)
        }()

        let branchLine: FlowLineStyle = {
            if isBackfill {
                return .dots(color: DS.accent, animated: true)
            }
            return .dots(color: isOffline ? DS.orange : DS.flowIdle, animated: false)
        }()

        let junctionColor: Color = {
            if isOffline && hasBranch { return DS.orange }
            if isRejected { return DS.red }
            if isFlowing { return DS.accent }
            return DS.flowIdle
        }()

        let wxSubtitle = realtimeOn ? "监听 \(manager.totalWatchedShards) 个分片" : "未监听"
        let wxIconColor = realtimeOn ? DS.accent : DS.tertiaryLabel

        let memBg: Color = isRejected ? DS.redTint : (isOffline && !hasBranch ? DS.orangeTint : DS.tile)
        let memFg: Color = isRejected ? DS.redText : (isOffline && !hasBranch ? DS.orangeText : DS.accent)
        let memSubtitle = Format.mibPair(usedBytes: manager.memoryUsedBytes, maxBytes: manager.memoryMaxBytes)

        let srvBg: Color = isOffline ? DS.orangeTint : (isRejected ? DS.redTint : DS.tile)
        let srvFg: Color = isOffline ? DS.orangeText : (isRejected ? DS.redText : DS.accent)
        let srvSubtitle = isOffline ? "连接超时" : (isRejected ? "拒绝接收" : "已连接")
        let srvSubtitleColor: Color = isOffline ? DS.orangeText : (isRejected ? DS.redText : DS.secondaryLabel)

        let pillBg: Color = (isOffline && hasBranch) ? DS.orangeTint : (isBackfill ? DS.accentTint : DS.sunken)
        let pillFg: Color = (isOffline && hasBranch) ? DS.orangeText : (isBackfill ? DS.accentText : DS.secondaryLabel)

        let shape = RoundedRectangle(cornerRadius: DS.flowBandRadius, style: .continuous)

        return MainGrid(alignment: .top) {
            HStack(alignment: .top, spacing: 16) {
                FlowNodeButton(
                    icon: "bubble.left",
                    title: "本机微信",
                    subtitle: wxSubtitle,
                    tileBackground: DS.tile,
                    iconColor: wxIconColor,
                    subtitleColor: DS.secondaryLabel
                ) {
                    manager.selectedSection = .diagnostics
                }

                FlowHorizontalLine(style: lineA)
                    .frame(maxWidth: .infinity)
                    .padding(.top, 20.5)

                FlowNodeButton(
                    icon: "memorychip",
                    title: "内存缓冲",
                    subtitle: memSubtitle,
                    tileBackground: memBg,
                    iconColor: memFg,
                    subtitleColor: DS.secondaryLabel
                ) {
                    manager.selectedSection = .queue
                }

                HStack(spacing: 0) {
                    FlowHorizontalLine(style: lineB)
                    FlowHorizontalLine(style: lineE)
                }
                .frame(maxWidth: .infinity)
                .padding(.top, 20.5)
                .padding(.trailing, -16)
                .overlay(alignment: .top) {
                    if hasBranch {
                        VStack(spacing: 0) {
                            Circle()
                                .fill(junctionColor)
                                .frame(width: 9, height: 9)
                                .padding(.top, 17.5)

                            FlowVerticalLine(style: branchLine, upward: isBackfill)
                                .frame(width: 3, height: 18)
                                .padding(.top, 6)

                            Button {
                                manager.selectedSection = .queue
                            } label: {
                                HStack(spacing: 5) {
                                    Image(systemName: "internaldrive")
                                        .font(.system(size: 12, weight: .semibold))
                                    Text("硬盘 \(remainingBatches) 批")
                                        .font(.system(size: 12, weight: .semibold))
                                        .monospacedDigit()
                                }
                                .foregroundStyle(pillFg)
                                .padding(.horizontal, 12)
                                .frame(height: 28)
                                .background(pillBg, in: Capsule())
                            }
                            .buttonStyle(WxPressOpacityButtonStyle())
                            .padding(.top, 5)
                            .fixedSize()
                        }
                        .padding(.trailing, -16)
                    }
                }
            }
        } side: {
            FlowNodeButton(
                icon: "server.rack",
                title: "归档服务器",
                subtitle: srvSubtitle,
                tileBackground: srvBg,
                iconColor: srvFg,
                subtitleColor: srvSubtitleColor
            ) {
                manager.selectedSection = .diagnostics
            }
        }
        .padding(.top, 20)
        .padding(.leading, 20)
        .padding(.trailing, 0)
        .padding(.bottom, hasBranch ? 62 : 20)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(DS.groupFill, in: shape)
        .overlay {
            if contrast == .increased {
                shape.strokeBorder(DS.highContrastBorder, lineWidth: 1)
            }
        }
        .animation(reduceMotion ? nil : .easeOut(duration: 0.28), value: hasBranch)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("数据流向")
    }

    // MARK: - 2. Archive Totals

    private var archiveTotalsSection: some View {
        let remote = manager.remoteStatus
        let status = manager.appStatus
        let initialProgress: SyncProgress? = {
            if case .syncing(let p) = status, p.isInitial { return p }
            return nil
        }()
        let isInitialSync = initialProgress != nil
        let staleNote: String = {
            if isInitialSync { return "正在写入" }
            if status.isOffline || status.isServerRejected {
                if let dt = manager.lastRemoteRefreshDate ?? manager.lastSyncDate {
                    return "截至 \(Format.hm(dt))"
                }
            }
            return ""
        }()

        let messagesDisplay: String = {
            if let prog = initialProgress {
                let live = max(remote?.messages ?? 0, prog.completedRecords)
                if live > 0 || remote != nil {
                    return Format.int(live)
                }
                return "—"
            }
            return remote.map { Format.int($0.messages) } ?? "—"
        }()

        let mediaDisplay: String = {
            if let prog = initialProgress {
                let live = max(remote?.blobs_present ?? 0, prog.completedMedia)
                if live > 0 || remote != nil {
                    return Format.int(live)
                }
                return "—"
            }
            return remote.map { Format.int($0.blobs_present) } ?? "—"
        }()

        let corrupt = remote?.corrupt_blobs ?? 0
        let mediaCaption = corrupt > 0 ? "媒体原件，\(Format.int(corrupt)) 个坏块" : "媒体原件，无坏块"
        let pendingArticles = remote?.articles_pending ?? 0
        let articleCaption = remote != nil ? "公众号文章，\(Format.int(pendingArticles)) 待抓取" : "公众号文章"

        return VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 10) {
                Text("归档总量")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)
                if !staleNote.isEmpty {
                    Text(staleNote)
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                }
            }
            .frame(minHeight: 26, alignment: .leading)

            MainGrid(alignment: .top) {
                HStack(spacing: 0) {
                    ArchiveFigureCell(
                        value: messagesDisplay,
                        caption: "消息"
                    )
                    ArchiveFigureCell(
                        value: remote.map { Format.int($0.contacts) } ?? "—",
                        caption: "联系人"
                    )
                    ArchiveFigureCell(
                        value: remote.map { Format.int($0.moments) } ?? "—",
                        caption: "朋友圈"
                    )
                }
            } side: {
                HStack(spacing: 0) {
                    ArchiveFigureCell(
                        value: mediaDisplay,
                        caption: mediaCaption
                    )
                    ArchiveFigureCell(
                        value: remote.map { Format.int($0.articles_total) } ?? "—",
                        caption: articleCaption
                    )
                }
            }
        }
    }

    // MARK: - 3. Recent Syncs (Lead Column)

    private var recentSyncsSection: some View {
        let baseRows = manager.remainingBatchCount > 0 ? 8 : 10
        let extraRows = max(0, Int((viewportHeight - 760) / 37))
        let maxRows = min(30, baseRows + extraRows)
        let entries = Array(manager.history.prefix(maxRows))

        return VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("最近同步")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)
                Spacer()
                WxActionLink(title: "查看全部", showChevron: true) {
                    manager.selectedSection = .history
                }
            }
            .frame(minHeight: 26)
            .padding(.bottom, 8)

            if entries.isEmpty {
                WxDivider()
                Text("首次同步完成后，记录会显示在这里")
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.vertical, 14)
            } else {
                ForEach(entries) { entry in
                    let timeStr = Format.shortRecentTime(entry.timestamp)
                    let summaryStr = recentSummaryText(entry)
                    let triggerStr = entry.trigger.rawValue
                    let durationStr = Format.durationSeconds(entry.durationSeconds)

                    WxDivider()
                    ProportionalRowLayout(weights: [18, 50, 16, 16], alignment: .center) {
                        Text(timeStr)
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                            .lineLimit(1)
                            .minimumScaleFactor(0.85)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .accessibilityLabel("时间 \(timeStr)")

                        HStack(spacing: 7) {
                            if !entry.success {
                                WxCheckDot(state: .bad, size: 16)
                            }
                            Text(summaryStr)
                                .font(.system(size: 13))
                                .foregroundStyle(
                                    !entry.success
                                        ? DS.redText
                                        : (entry.isNoChange ? DS.secondaryLabel : Color.primary)
                                )
                                .monospacedDigit()
                                .lineLimit(1)
                                .truncationMode(.tail)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityElement(children: .ignore)
                        .accessibilityLabel(entry.success ? "结果 \(summaryStr)" : "结果 失败 \(summaryStr)")

                        Text(triggerStr)
                            .font(.system(size: 13))
                            .foregroundStyle(DS.secondaryLabel)
                            .lineLimit(1)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .accessibilityLabel("触发 \(triggerStr)")

                        Text(durationStr)
                            .font(.system(size: 13))
                            .foregroundStyle(DS.secondaryLabel)
                            .monospacedDigit()
                            .lineLimit(1)
                            .frame(maxWidth: .infinity, alignment: .trailing)
                            .accessibilityLabel("耗时 \(durationStr)")
                    }
                    .padding(.vertical, 9)
                    .accessibilityElement(children: .combine)
                }
            }
        }
    }

    private func recentSummaryText(_ entry: SyncHistoryEntry) -> String {
        if !entry.success {
            return entry.summary
        }
        if entry.isNoChange {
            return "无变更"
        }
        if entry.blobsStaged > 0 {
            return "\(Format.int(entry.recordsExtracted)) 条记录，\(Format.int(entry.blobsStaged)) 个媒体"
        }
        return "\(Format.int(entry.recordsExtracted)) 条记录"
    }

    // MARK: - 4. Auto Sync (Side Column)

    private var autoSyncSection: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("自动同步")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)
                .frame(minHeight: 26, alignment: .leading)
                .padding(.bottom, 8)

            WxGroupBox {
                VStack(spacing: 0) {
                    HStack(spacing: 12) {
                        VStack(alignment: .leading, spacing: 1) {
                            Text("实时监听")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(.primary)
                            Text(manager.config.realtimeEnabled ? "新消息即时归档，撤回前先留存" : "已关闭")
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                                .lineLimit(1)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        Toggle("实时监听", isOn: Binding(
                            get: { manager.config.realtimeEnabled },
                            set: { manager.toggleRealtime($0) }
                        ))
                        .toggleStyle(.switch)
                        .labelsHidden()
                    }
                    .frame(minHeight: 56)

                    WxDivider()

                    scheduledSyncRow
                }
            }
        }
    }

    @ViewBuilder
    private var scheduledSyncRow: some View {
        let status = manager.appStatus
        let needsLiveCountdown = manager.config.autoSyncEnabled
            && !status.isOffline
            && !status.isServerRejected
            && !status.isSyncing
            && manager.nextCatchupDate != nil

        if needsLiveCountdown, let target = manager.nextCatchupDate {
            TimelineView(.periodic(from: .now, by: 1.0)) { context in
                scheduledRowBody(
                    subtitle: "每 \(Format.intervalLabel(manager.config.syncIntervalSeconds))，\(Format.span(until: target, now: context.date))后执行"
                )
            }
        } else {
            let intervalText = "每 \(Format.intervalLabel(manager.config.syncIntervalSeconds))"
            let subtitle: String = {
                if !manager.config.autoSyncEnabled {
                    return "已关闭"
                }
                if status.isOffline || status.isServerRejected {
                    return "\(intervalText)，恢复连接后继续"
                }
                return intervalText
            }()
            scheduledRowBody(subtitle: subtitle)
        }
    }

    private func scheduledRowBody(subtitle: String) -> some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 1) {
                Text("定期兜底同步")
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .monospacedDigit()
                    .lineLimit(1)
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            Toggle("定期兜底同步", isOn: Binding(
                get: { manager.config.autoSyncEnabled },
                set: { manager.toggleAutoSync($0) }
            ))
            .toggleStyle(.switch)
            .labelsHidden()
        }
        .frame(minHeight: 56)
    }

    // MARK: - 5. To-Do / Pending Items (Side Column, Hidden When Empty)

    private struct TodoRowItem: Identifiable {
        let id: String
        let label: String
        let value: String
        let valueColor: Color
        let destination: SidebarSection
    }

    private var todoItems: [TodoRowItem] {
        var items: [TodoRowItem] = []
        if manager.remainingBatchCount > 0 {
            items.append(
                TodoRowItem(
                    id: "backlog",
                    label: "断网积压",
                    value: "\(manager.remainingBatchCount) 批待补传",
                    valueColor: DS.orangeText,
                    destination: .queue
                )
            )
        }
        if manager.doctorFailureCount > 0 && !manager.isRunningDoctor {
            items.append(
                TodoRowItem(
                    id: "doctor",
                    label: "数据库自检",
                    value: "\(manager.doctorFailureCount) 个失败",
                    valueColor: DS.redText,
                    destination: .diagnostics
                )
            )
        }
        if !manager.queue.pendingUpgrades.isEmpty {
            items.append(
                TodoRowItem(
                    id: "upgrades",
                    label: "等待原图或原视频",
                    value: "\(Format.int(manager.queue.pendingUpgrades.count)) 项",
                    valueColor: DS.secondaryLabel,
                    destination: .queue
                )
            )
        }
        return items
    }

    private var todoSection: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("待处理")
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)
                .frame(minHeight: 26, alignment: .leading)
                .padding(.bottom, 8)

            WxGroupBox {
                VStack(spacing: 0) {
                    ForEach(Array(todoItems.enumerated()), id: \.element.id) { idx, item in
                        if idx > 0 {
                            WxDivider()
                        }
                        Button {
                            manager.selectedSection = item.destination
                        } label: {
                            HStack(spacing: 8) {
                                Text(item.label)
                                    .font(.system(size: 13, weight: .medium))
                                    .foregroundStyle(.primary)
                                Spacer(minLength: 8)
                                Text(item.value)
                                    .font(.system(size: 13))
                                    .foregroundStyle(item.valueColor)
                                    .monospacedDigit()
                                Image(systemName: "chevron.right")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(DS.tertiaryLabel)
                            }
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(WxPressOpacityButtonStyle())
                    }
                }
            }
        }
    }
}

// MARK: - Overview Subcomponents

private struct ArchiveFigureCell: View {
    let value: String
    let caption: String

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(value)
                .font(.system(size: 26, weight: .semibold))
                .tracking(-0.2)
                .foregroundStyle(.primary)
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.8)
                .frame(height: 32, alignment: .leading)
            Text(caption)
                .font(.system(size: 12))
                .foregroundStyle(DS.secondaryLabel)
                .monospacedDigit()
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct FlowNodeButton: View {
    let icon: String
    let title: String
    let subtitle: String
    let tileBackground: Color
    let iconColor: Color
    let subtitleColor: Color
    let action: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            HStack(alignment: .center, spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: DS.flowTileRadius, style: .continuous)
                        .fill(tileBackground)
                        .frame(width: 44, height: 44)
                        .overlay {
                            if isHovered {
                                RoundedRectangle(cornerRadius: DS.flowTileRadius, style: .continuous)
                                    .strokeBorder(DS.fieldBorder, lineWidth: 1)
                            } else if colorScheme == .light {
                                RoundedRectangle(cornerRadius: DS.flowTileRadius, style: .continuous)
                                    .strokeBorder(Color.black.opacity(0.04), lineWidth: 0.5)
                            }
                        }
                    Image(systemName: icon)
                        .font(.system(size: 20, weight: .regular))
                        .foregroundStyle(iconColor)
                }
                .animation(reduceMotion ? nil : .easeInOut(duration: 0.28), value: tileBackground)

                VStack(alignment: .leading, spacing: 1) {
                    Text(title)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    Text(subtitle)
                        .font(.system(size: 12))
                        .foregroundStyle(subtitleColor)
                        .monospacedDigit()
                        .lineLimit(1)
                }
            }
            .fixedSize(horizontal: true, vertical: false)
            .contentShape(RoundedRectangle(cornerRadius: DS.flowTileRadius, style: .continuous))
        }
        .buttonStyle(WxPressOpacityButtonStyle())
        .onHover { isHovered = $0 }
    }
}

private enum FlowLineStyle: Equatable {
    case solid(color: Color)
    case dots(color: Color, animated: Bool)
}

private struct FlowHorizontalLine: View {
    let style: FlowLineStyle
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        switch style {
        case .solid(let color):
            Rectangle()
                .fill(color)
                .frame(height: 2)
        case .dots(let color, let animated):
            if animated && !reduceMotion {
                TimelineView(.animation) { context in
                    let phase = CGFloat(
                        context.date.timeIntervalSinceReferenceDate
                            .truncatingRemainder(dividingBy: 0.6) / 0.6
                    ) * 8.0
                    dottedCanvas(color: color, phase: phase)
                }
            } else {
                dottedCanvas(color: color, phase: 0)
            }
        }
    }

    private func dottedCanvas(color: Color, phase: CGFloat) -> some View {
        Canvas { ctx, size in
            let pitch: CGFloat = 8.0
            let radius: CGFloat = 1.4
            let y = size.height / 2
            var x = radius + phase.truncatingRemainder(dividingBy: pitch) - pitch
            while x <= size.width + radius {
                if x >= -radius && x <= size.width + radius {
                    let dotRect = CGRect(x: x - radius, y: y - radius, width: radius * 2, height: radius * 2)
                    ctx.fill(Path(ellipseIn: dotRect), with: .color(color))
                }
                x += pitch
            }
        }
        .frame(height: 3)
        .clipped()
    }
}

private struct FlowVerticalLine: View {
    let style: FlowLineStyle
    let upward: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        switch style {
        case .solid(let color):
            Rectangle()
                .fill(color)
                .frame(width: 2)
        case .dots(let color, let animated):
            if animated && !reduceMotion {
                TimelineView(.animation) { context in
                    let t = CGFloat(
                        context.date.timeIntervalSinceReferenceDate
                            .truncatingRemainder(dividingBy: 0.6) / 0.6
                    ) * 6.0
                    verticalCanvas(color: color, phase: upward ? (6.0 - t) : t)
                }
            } else {
                verticalCanvas(color: color, phase: 0)
            }
        }
    }

    private func verticalCanvas(color: Color, phase: CGFloat) -> some View {
        Canvas { ctx, size in
            let pitch: CGFloat = 6.0
            let radius: CGFloat = 1.4
            let x = size.width / 2
            var y = radius + phase.truncatingRemainder(dividingBy: pitch) - pitch
            while y <= size.height + radius {
                if y >= -radius && y <= size.height + radius {
                    let dotRect = CGRect(x: x - radius, y: y - radius, width: radius * 2, height: radius * 2)
                    ctx.fill(Path(ellipseIn: dotRect), with: .color(color))
                }
                y += pitch
            }
        }
        .clipped()
    }
}
