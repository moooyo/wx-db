import AppKit
import SwiftUI

/// Menu bar status icon label for `MenuBarExtra`.
struct MenuBarStatusIcon: View {
    let manager: SyncManager
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var spinPhase: Double = 0

    var body: some View {
        switch manager.appHealth {
        case .syncing:
            Image(systemName: "arrow.triangle.2.circlepath")
                .symbolRenderingMode(.monochrome)
                .rotationEffect(.degrees(reduceMotion ? 0 : spinPhase))
                .onAppear {
                    guard !reduceMotion else { return }
                    spinPhase = 0
                    withAnimation(.linear(duration: 1.6).repeatForever(autoreverses: false)) {
                        spinPhase = 360
                    }
                }
                .onDisappear {
                    spinPhase = 0
                }
                .accessibilityLabel("WxDbSync 菜单栏图标：同步中")

        case .setupRequired:
            let img = MenuBarIconRenderer.renderedIcon(
                badge: .none,
                dimmed: true,
                isDarkMenuBar: colorScheme == .dark
            )
            Image(nsImage: img)
                .accessibilityLabel("WxDbSync 菜单栏图标：未配置")

        case .offline:
            let img = MenuBarIconRenderer.renderedIcon(
                badge: .orange,
                dimmed: false,
                isDarkMenuBar: colorScheme == .dark
            )
            Image(nsImage: img)
                .accessibilityLabel("WxDbSync 菜单栏图标：离线")

        case .authError:
            let img = MenuBarIconRenderer.renderedIcon(
                badge: .red,
                dimmed: false,
                isDarkMenuBar: colorScheme == .dark
            )
            Image(nsImage: img)
                .accessibilityLabel("WxDbSync 菜单栏图标：推送已暂停")

        case .healthy:
            if manager.doctorFailureCount > 0 {
                let img = MenuBarIconRenderer.renderedIcon(
                    badge: .red,
                    dimmed: false,
                    isDarkMenuBar: colorScheme == .dark
                )
                Image(nsImage: img)
                    .accessibilityLabel("WxDbSync 菜单栏图标：自检存在问题")
            } else if let tpl = MenuBarIconRenderer.templateImage() {
                Image(nsImage: tpl)
                    .renderingMode(.template)
                    .accessibilityLabel("WxDbSync 菜单栏图标：正常")
            } else {
                Image(systemName: "icloud.and.arrow.up")
                    .accessibilityLabel("WxDbSync 菜单栏图标：正常")
            }
        }
    }
}

/// Floating Liquid Glass popover panel for `MenuBarExtra(.window)`.
/// Uses semantic `.primary` / `.secondary` / `.quaternary` and `ConcentricRectangle` so
/// macOS 26/27 Liquid Glass vibrancy and concentric corner radii work natively.
struct MenuBarPopoverView: View {
    let manager: SyncManager
    let openMainWindow: () -> Void
    let openSettings: (SettingsTab?) -> Void
    let openOnboarding: () -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            VStack(alignment: .leading, spacing: 12) {
                headerRow

                statusRow(now: context.date)

                if !manager.appHealth.isSetupRequired {
                    metricsTray
                    progressRow
                }

                primaryActionButton

                Divider()
                    .padding(.horizontal, 2)

                menuRows
            }
            .padding(14)
            .frame(width: 340)
            .containerShape(.rect(cornerRadius: 18))
        }
    }

    // 1. Header: 28pt AppLogo + WxDbSync + wxid (no status pill)
    private var headerRow: some View {
        HStack(spacing: 10) {
            AppLogoView(size: 28)
            VStack(alignment: .leading, spacing: 1) {
                Text("WxDbSync")
                    .font(.headline)
                    .foregroundStyle(.primary)
                Text(manager.config.wxid.isEmpty ? "未识别微信账号" : manager.config.wxid)
                    .font(.subheadline.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer(minLength: 0)
        }
    }

    // 2. Status Row: 36pt orb + title2 semibold + callout secondary
    private func statusRow(now: Date) -> some View {
        HStack(spacing: 12) {
            popoverOrb
            VStack(alignment: .leading, spacing: 2) {
                Text(statusTitle)
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                Text(statusSubtitle(now: now))
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
        }
    }

    @ViewBuilder
    private var popoverOrb: some View {
        switch manager.appHealth {
        case .healthy:
            StatusOrb(icon: "checkmark", fill: DS.greenFill, ring: .clear, shadowColor: DS.greenFill, size: 36, iconSize: 17, showHalo: false)
        case .syncing:
            StatusOrb(icon: "arrow.triangle.2.circlepath", fill: DS.action, ring: .clear, shadowColor: DS.action, size: 36, iconSize: 17, showHalo: false)
        case .offline:
            StatusOrb(icon: "wifi.slash", fill: DS.orangeFill, ring: .clear, shadowColor: DS.orangeFill, size: 36, iconSize: 16, showHalo: false)
        case .authError:
            StatusOrb(icon: "key", fill: DS.redFill, ring: .clear, shadowColor: DS.redFill, size: 36, iconSize: 16, showHalo: false)
        case .setupRequired:
            StatusOrb(icon: "lock", fill: DS.orangeFill, ring: .clear, shadowColor: DS.orangeFill, size: 36, iconSize: 16, showHalo: false)
        }
    }

    private var statusTitle: String {
        switch manager.appHealth {
        case .healthy:
            "一切正常"
        case .syncing(let progress):
            if let stepName = progress.currentStepName {
                "正在同步 · \(stepName)"
            } else {
                "正在同步"
            }
        case .offline:
            "服务器不可达"
        case .authError(let code, _, _):
            code == 503 ? "同步接口未开启" : "Sync Token 无效"
        case .setupRequired:
            "需要完成设置"
        }
    }

    private func statusSubtitle(now: Date) -> String {
        switch manager.appHealth {
        case .healthy:
            let lastPart = manager.lastSyncDate.map { "上次同步 \(Format.relativeAgo($0, now: now))" } ?? "实时监听运行中"
            if manager.config.autoSyncEnabled, let next = manager.nextCatchupDate {
                return "\(lastPart) · 下次兜底 \(Format.countdownMMSS(until: next, now: now)) 后"
            }
            return lastPart

        case .syncing(let progress):
            let elapsed = max(0, Int(now.timeIntervalSince(progress.startedAt)))
            return "\(progress.trigger.rawValue)触发 · 已用时 \(elapsed) 秒"

        case .offline(let since, _):
            return "已离线 \(Format.offlineShortMinutes(since: since, now: now)) · 网络恢复后自动补传"

        case .authError(let code, _, _):
            return "服务端返回 \(code) · 推送已暂停"

        case .setupRequired(let reason):
            return reason.shortDescription
        }
    }

    // 3. Three-Column Metric Strip (Concentric with popover)
    private var metricsTray: some View {
        let items = metricItems
        return HStack(spacing: 8) {
            ForEach(Array(items.enumerated()), id: \.offset) { _, item in
                VStack(alignment: .leading, spacing: 2) {
                    Text(item.value)
                        .font(.title2.weight(.semibold))
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                        .lineLimit(1)
                        .minimumScaleFactor(0.75)
                    Text(item.label)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.vertical, 10)
        .padding(.horizontal, 12)
        .background(.quaternary, in: ConcentricRectangle(corners: .concentric(minimum: 10), isUniform: true))
    }

    private var metricItems: [(value: String, label: String)] {
        switch manager.appHealth {
        case .healthy:
            return [
                (Format.int(manager.realtimeSpool?.delivered_records_total ?? 0), "本次直推"),
                (Format.int(manager.realtimeSpool?.recalls_captured_total ?? 0), "防撤回捕获"),
                (manager.remoteLatencyMs.map { "\($0) ms" } ?? "—", "服务器延迟"),
            ]
        case .syncing(let progress):
            return [
                (Format.int(progress.recordsExtracted), "已提取记录"),
                (Format.int(progress.pendingBlobs), "待上传媒体"),
                (Format.int(progress.deliveredBatches), "已送达批次"),
            ]
        case .offline:
            return [
                ("\(manager.queue.outboxBatches.count) 批", "待补传"),
                (Format.bytes(manager.queue.totalDiskBytes), "硬盘暂存"),
                (Format.int(manager.realtimeSpool?.pending_records ?? 0), "待发送记录"),
            ]
        case .authError:
            return [
                (Format.int(manager.realtimeSpool?.pending_records ?? 0), "待发送记录"),
                (Format.int(manager.realtimeSpool?.pending_blobs ?? 0), "待发送媒体"),
                (manager.lastSuccessfulPushDate.map { Format.hm($0) } ?? "—", "上次成功"),
            ]
        case .setupRequired:
            return []
        }
    }

    // 4. Progress Row
    @ViewBuilder
    private var progressRow: some View {
        switch manager.appHealth {
        case .syncing(let progress):
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("总进度")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(progress.fraction.map { "\(Int(($0 * 100).rounded()))%" } ?? "进行中")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                }
                ProgressTrackBar(fraction: progress.fraction, tint: DS.accent, height: 6, accessibilityLabelText: "总进度")
            }

        case .offline:
            let spilling = manager.realtimeSpool?.has_disk_spillover == true
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(spilling ? "内存缓冲 · 已开始溢写" : "内存缓冲")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Text(Format.mibPair(usedBytes: manager.memoryUsedBytes, maxBytes: manager.memoryMaxBytes))
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                }
                ProgressTrackBar(fraction: manager.memoryUsageFraction, tint: DS.orange, height: 6, accessibilityLabelText: "内存缓冲")
            }

        case .healthy, .authError:
            let barTint = manager.memoryUsageFraction >= 0.8 ? DS.orange : DS.accent
            VStack(alignment: .leading, spacing: 6) {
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
                ProgressTrackBar(fraction: manager.memoryUsageFraction, tint: barTint, height: 6, accessibilityLabelText: "内存缓冲")
            }

        case .setupRequired:
            EmptyView()
        }
    }

    // 5. Single Full-Width Capsule Liquid Glass Button
    @ViewBuilder
    private var primaryActionButton: some View {
        switch manager.appHealth {
        case .healthy, .offline:
            Button {
                manager.triggerSyncNow(trigger: .manual)
            } label: {
                Label("立即同步", systemImage: "arrow.triangle.2.circlepath")
                    .font(.body.weight(.semibold))
                    .frame(maxWidth: .infinity)
                    .frame(height: 28)
            }
            .buttonStyle(.glassProminent)
            .buttonBorderShape(.capsule)
            .tint(DS.action)
            .keyboardShortcut("r", modifiers: .command)

        case .syncing:
            Button(action: {}) {
                HStack(spacing: 6) {
                    ProgressView()
                        .controlSize(.mini)
                        .tint(DS.accent)
                    Text("同步中…")
                        .font(.body.weight(.semibold))
                }
                .frame(maxWidth: .infinity)
                .frame(height: 28)
            }
            .buttonStyle(.glass)
            .buttonBorderShape(.capsule)
            .disabled(true)

        case .authError:
            Button {
                dismiss()
                openSettings(.server)
            } label: {
                Label("更新 Token…", systemImage: "key")
                    .font(.body.weight(.semibold))
                    .frame(maxWidth: .infinity)
                    .frame(height: 28)
            }
            .buttonStyle(.glassProminent)
            .buttonBorderShape(.capsule)
            .tint(DS.action)

        case .setupRequired:
            Button {
                dismiss()
                openOnboarding()
            } label: {
                Text("完成设置")
                    .font(.body.weight(.semibold))
                    .frame(maxWidth: .infinity)
                    .frame(height: 28)
            }
            .buttonStyle(.glassProminent)
            .buttonBorderShape(.capsule)
            .tint(DS.action)
        }
    }

    // 6. Three Menu Rows (dismiss popover cleanly on navigation)
    private var menuRows: some View {
        VStack(spacing: 2) {
            PopoverMenuRow(title: "打开主窗口", shortcut: "⌘O") {
                dismiss()
                openMainWindow()
            }
            .keyboardShortcut("o", modifiers: .command)

            PopoverMenuRow(title: "设置…", shortcut: "⌘,") {
                dismiss()
                openSettings(nil)
            }
            .keyboardShortcut(",", modifiers: .command)

            PopoverMenuRow(title: "退出 WxDbSync", shortcut: "⌘Q") {
                NSApplication.shared.terminate(nil)
            }
            .keyboardShortcut("q", modifiers: .command)
        }
        .padding(.horizontal, -4)
    }
}

private struct PopoverMenuRow: View {
    let title: String
    let shortcut: String
    let action: () -> Void
    @State private var isHovering = false

    var body: some View {
        let shape = ConcentricRectangle(corners: .concentric(minimum: 8), isUniform: true)
        Button(action: action) {
            HStack {
                Text(title)
                    .font(.body)
                    .foregroundStyle(.primary)
                Spacer()
                Text(shortcut)
                    .font(.body)
                    .foregroundStyle(.secondary)
            }
            .padding(.horizontal, 10)
            .frame(height: 28)
            .background {
                if isHovering {
                    shape.fill(.quaternary)
                }
            }
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .onHover { hovering in
            isHovering = hovering
        }
    }
}
