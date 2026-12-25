import AppKit
import SwiftUI

/// Dynamic menu bar icon rendered in `MenuBarExtra`'s label.
struct MenuBarIconLabel: View {
    let status: AppStatus

    var body: some View {
        Image(nsImage: MenuBarIconRenderer.image(for: status))
            .accessibilityLabel("WxDbSync：\(status.title)")
    }
}

/// 340pt Menu Bar popover panel implementing HANDOFF §5 across all global states.
struct MenuBarPanelView: View {
    let manager: SyncManager
    let openMainWindow: () -> Void
    let openSettings: () -> Void
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void
    let quitApp: () -> Void

    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast

    private struct MetricItem: Identifiable {
        let id: String
        let value: String
        let unit: String
        let label: String
    }

    var body: some View {
        Group {
            switch manager.appStatus {
            case .offline, .syncing:
                TimelineView(.periodic(from: .now, by: 1.0)) { context in
                    panelBody(now: context.date)
                }
            case .healthy:
                TimelineView(.periodic(from: .now, by: 30.0)) { context in
                    panelBody(now: context.date)
                }
            case .authError, .serviceUnavailable, .paused, .setup:
                panelBody(now: Date())
            }
        }
        .frame(width: DS.panelWidth)
        .background {
            if reduceTransparency {
                DS.window
            }
        }
    }

    private func panelBody(now: Date) -> some View {
        let status = manager.appStatus
        return VStack(alignment: .leading, spacing: 14) {
            // 1. Header row: 38pt orb + title/subtitle + 28pt logo
            HStack(alignment: .center, spacing: 12) {
                StatusOrb(status: status, size: 38)

                VStack(alignment: .leading, spacing: 1) {
                    Text(status.title)
                        .font(.system(size: 17, weight: .semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                    Text(manager.panelShortSubtitle(now: now))
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                        .lineLimit(2)
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                WxLogoView(size: 28)
                    .frame(maxHeight: .infinity, alignment: .top)
            }
            .fixedSize(horizontal: false, vertical: true)

            // 2. Three state-specific metrics (omitted in .setup)
            if !status.isSetup {
                let items = metrics(for: status, now: now)
                HStack(spacing: 8) {
                    ForEach(items) { item in
                        VStack(alignment: .leading, spacing: 1) {
                            HStack(alignment: .firstTextBaseline, spacing: 0) {
                                Text(item.value)
                                    .font(.system(size: 17, weight: .semibold))
                                    .foregroundStyle(.primary)
                                    .monospacedDigit()
                                    .lineLimit(1)
                                    .minimumScaleFactor(0.8)
                                if !item.unit.isEmpty {
                                    Text(" \(item.unit)")
                                        .font(.system(size: 12, weight: .medium))
                                        .foregroundStyle(DS.secondaryLabel)
                                        .lineLimit(1)
                                }
                            }
                            Text(item.label)
                                .font(.system(size: 11))
                                .foregroundStyle(DS.secondaryLabel)
                                .lineLimit(1)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .padding(.vertical, 10)
                .padding(.horizontal, 14)
                .background(
                    DS.sunken,
                    in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                )
                .overlay {
                    if contrast == .increased {
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .strokeBorder(DS.highContrastBorder, lineWidth: 1)
                    }
                }
            }

            // 3. Full-width 36pt action / progress button
            primaryActionButton(status: status)

            // 4. Bottom menu commands
            VStack(spacing: 0) {
                WxDivider()
                    .padding(.bottom, 8)

                PanelMenuRow(title: "打开主窗口", shortcut: nil) {
                    if status.isSetup {
                        openOnboarding()
                    } else {
                        openMainWindow()
                    }
                }

                PanelMenuRow(title: "设置…", shortcut: "⌘,") {
                    openSettings()
                }

                PanelMenuRow(title: "退出 WxDbSync", shortcut: "⌘Q") {
                    quitApp()
                }
            }
        }
        .padding(12)
    }

    @ViewBuilder
    private func primaryActionButton(status: AppStatus) -> some View {
        if case .setup = status {
            Button(action: openOnboarding) {
                Text("完成设置…")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(WxCapsuleButtonStyle(prominent: true, height: 36, horizontalPadding: 14))
        } else if case .authError = status, !manager.isRetryingSync, !manager.syncDoneFlash {
            Button(action: openSettingsServer) {
                HStack(spacing: 6) {
                    Image(systemName: "key")
                        .font(.system(size: 13, weight: .semibold))
                    Text("更新 Token…")
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(WxCapsuleButtonStyle(prominent: true, height: 36, horizontalPadding: 14))
        } else if case .syncing(let progress) = status {
            if let pct = progress.percent {
                GeometryReader { geo in
                    ZStack {
                        Capsule()
                            .fill(DS.track)
                        HStack(spacing: 0) {
                            Rectangle()
                                .fill(Color(red: 0, green: 0.533, blue: 1.0, opacity: colorScheme == .dark ? 0.30 : 0.20))
                                .frame(width: geo.size.width * CGFloat(pct) / 100.0)
                            Spacer(minLength: 0)
                        }
                        .clipShape(Capsule())
                        Text("\(pct)%")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                    }
                }
                .frame(height: 36)
                .accessibilityElement(children: .ignore)
                .accessibilityLabel("正在同步")
                .accessibilityValue("\(pct)%")
            } else {
                ZStack {
                    Capsule().fill(DS.track)
                    HStack(spacing: 8) {
                        WxSpinnerArc(size: 15, lineWidth: 2.2, color: DS.accent)
                        Text("正在同步…")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                    }
                }
                .frame(height: 36)
                .accessibilityLabel("正在同步")
            }
        } else if manager.isRetryingSync {
            ZStack {
                Capsule().fill(DS.track)
                WxSpinnerArc(size: 17, lineWidth: 2.2, color: DS.accent)
            }
            .frame(height: 36)
            .accessibilityLabel("正在重试")
        } else if manager.syncDoneFlash {
            ZStack {
                Capsule().fill(DS.greenTint)
                HStack(spacing: 6) {
                    Image(systemName: "checkmark")
                        .font(.system(size: 13, weight: .bold))
                    Text("已同步")
                        .font(.system(size: 13, weight: .semibold))
                }
                .foregroundStyle(DS.greenText)
            }
            .frame(height: 36)
            .accessibilityLabel("已同步")
        } else {
            Button {
                manager.triggerSyncOrRetry()
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "arrow.triangle.2.circlepath")
                        .font(.system(size: 13, weight: .semibold))
                    Text("立即同步")
                }
                .frame(maxWidth: .infinity)
            }
            .buttonStyle(WxCapsuleButtonStyle(prominent: true, height: 36, horizontalPadding: 14))
        }
    }

    private func metrics(for status: AppStatus, now: Date) -> [MetricItem] {
        let directRecords = Format.int(manager.realtimeSpool?.delivered_records_total ?? 0)
        let recalls = Format.int(manager.realtimeSpool?.recalls_captured_total ?? 0)

        switch status {
        case .syncing(let progress):
            let elapsed = max(0, Int(now.timeIntervalSince(progress.startedAt)))
            let first: MetricItem
            if progress.isBackfill {
                first = MetricItem(
                    id: "backfill",
                    value: "\(progress.completedBatches)/\(max(1, progress.totalBatches))",
                    unit: "批",
                    label: "已补传"
                )
            } else {
                first = MetricItem(
                    id: "extracted",
                    value: Format.int(progress.completedRecords),
                    unit: "",
                    label: "已提取"
                )
            }
            return [
                first,
                MetricItem(id: "media", value: Format.int(progress.completedMedia), unit: "", label: "已传媒体"),
                MetricItem(id: "elapsed", value: "\(elapsed)", unit: "s", label: "已用时"),
            ]

        case .offline(_, let batches):
            return [
                MetricItem(id: "batches", value: "\(batches)", unit: "批", label: "待补传"),
                MetricItem(id: "disk", value: Format.mbDecimal(manager.remainingDiskBytes), unit: "MB", label: "硬盘占用"),
                MetricItem(id: "recalls", value: recalls, unit: "", label: "防撤回"),
            ]

        case .authError:
            let pendingRec = Format.int(manager.realtimeSpool?.pending_records ?? 0)
            let pendingMed = Format.int(manager.realtimeSpool?.pending_blobs ?? 0)
            let lastSuccess = manager.lastSuccessfulPushDate.map { Format.hm($0) }
                ?? manager.lastSyncDate.map { Format.hm($0) }
                ?? "—"
            return [
                MetricItem(id: "pending-rec", value: pendingRec, unit: "", label: "待发送记录"),
                MetricItem(id: "pending-med", value: pendingMed, unit: "", label: "待发送媒体"),
                MetricItem(id: "last-ok", value: lastSuccess, unit: "", label: "上次成功"),
            ]

        case .healthy, .paused, .serviceUnavailable, .setup:
            return [
                MetricItem(
                    id: "latency",
                    value: manager.remoteLatencyMs.map(String.init) ?? "—",
                    unit: manager.remoteLatencyMs != nil ? "ms" : "",
                    label: "服务器延迟"
                ),
                MetricItem(id: "direct", value: directRecords, unit: "", label: "本次直推"),
                MetricItem(id: "recalls", value: recalls, unit: "", label: "防撤回"),
            ]
        }
    }
}

private struct PanelMenuRow: View {
    let title: String
    let shortcut: String?
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(isHovered ? Color.white : Color.primary)
                Spacer(minLength: 8)
                if let shortcut {
                    Text(shortcut)
                        .font(.system(size: 13))
                        .foregroundStyle(isHovered ? Color.white.opacity(0.9) : DS.secondaryLabel)
                }
            }
            .padding(.horizontal, 10)
            .frame(height: 28)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isHovered ? DS.action : Color.clear,
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
        }
        .buttonStyle(.plain)
        .onHover { isHovered = $0 }
    }
}
