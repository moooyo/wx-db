import SwiftUI

/// Shared status header rendered at the top of every main-window page.
/// Reflects the global `AppHealth` state regardless of the active sidebar tab.
struct StatusHeaderView: View {
    let manager: SyncManager
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            HStack(alignment: .center, spacing: 16) {
                orbView

                VStack(alignment: .leading, spacing: 4) {
                    Text(titleText)
                        .font(.system(size: 26, weight: .bold))
                        .foregroundStyle(DS.label)
                        .lineLimit(1)
                    Text(subtitleText(now: context.date))
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                        .lineLimit(1)
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                rightSection(now: context.date)

                HStack(spacing: 20) {
                    Rectangle()
                        .fill(DS.separator)
                        .frame(width: 1, height: 36)

                    SyncCircleButton(health: manager.appHealth) {
                        manager.triggerSyncNow(trigger: .manual)
                    }
                }
                .padding(.leading, 4)
            }
        }
    }

    @ViewBuilder
    private var orbView: some View {
        switch manager.appHealth {
        case .healthy:
            StatusOrb(
                icon: "checkmark",
                fill: DS.greenFill,
                ring: DS.greenTint,
                shadowColor: DS.greenFill,
                size: 52,
                iconSize: 24
            )
        case .syncing:
            StatusOrb(
                icon: "arrow.triangle.2.circlepath",
                fill: DS.action,
                ring: DS.accentTint,
                shadowColor: DS.action,
                size: 52,
                iconSize: 23
            )
        case .offline:
            StatusOrb(
                icon: "wifi.slash",
                fill: DS.orangeFill,
                ring: DS.orangeTint,
                shadowColor: DS.orangeFill,
                size: 52,
                iconSize: 22
            )
        case .authError:
            StatusOrb(
                icon: "key",
                fill: DS.redFill,
                ring: DS.redTint,
                shadowColor: DS.redFill,
                size: 52,
                iconSize: 22
            )
        case .setupRequired:
            StatusOrb(
                icon: "lock",
                fill: DS.orangeFill,
                ring: DS.orangeTint,
                shadowColor: DS.orangeFill,
                size: 52,
                iconSize: 22
            )
        }
    }

    private var titleText: String {
        switch manager.appHealth {
        case .healthy:
            "同步运行正常"
        case .syncing:
            "正在同步…"
        case .offline:
            "服务器不可达，已切换硬盘兜底"
        case .authError(let code, _, _):
            code == 503 ? "推送已暂停：服务端未开启同步接口" : "推送已暂停：Sync Token 无效"
        case .setupRequired:
            "需要完成初始设置"
        }
    }

    private func subtitleText(now: Date) -> String {
        switch manager.appHealth {
        case .healthy:
            let watchPart: String
            if manager.realtimeRunning {
                watchPart = "实时监听 \(manager.realtimeMessageShards) 个消息分片、\(manager.realtimeMediaShards) 个语音分片"
            } else {
                watchPart = "实时监听已暂停"
            }
            if let last = manager.lastSyncDate {
                return "\(watchPart) · 上次同步 \(Format.hms(last))"
            }
            return "\(watchPart) · 等待首次同步"

        case .syncing(let progress):
            return "\(progress.trigger.rawValue)触发 · \(Format.hms(progress.startedAt)) 开始"

        case .offline(let since, let reason):
            return "已离线 \(Format.offlineDuration(since: since, now: now)) · \(reason)，恢复后自动补传"

        case .authError(let code, let ts, _):
            let timePart = ts.map { " · \(Format.hms($0))" } ?? ""
            return "服务端返回 \(code)\(timePart) · 本地采集不受影响"

        case .setupRequired(let reason):
            return "\(reason.shortDescription) · 完成后将自动开始同步"
        }
    }

    @ViewBuilder
    private func rightSection(now: Date) -> some View {
        switch manager.appHealth {
        case .healthy:
            HStack(spacing: 28) {
                HeaderMetric(
                    value: manager.remoteLatencyMs.map(String.init) ?? "—",
                    unit: manager.remoteLatencyMs != nil ? " ms" : nil,
                    label: "服务器延迟"
                )
                HeaderMetric(
                    value: Format.int(manager.realtimeSpool?.delivered_records_total ?? 0),
                    unit: nil,
                    label: "本次运行直推"
                )
                HeaderMetric(
                    value: Format.int(manager.realtimeSpool?.recalls_captured_total ?? 0),
                    unit: nil,
                    label: "防撤回捕获"
                )
            }

        case .syncing(let progress):
            let elapsed = max(0, Int(now.timeIntervalSince(progress.startedAt)))
            HStack(spacing: 28) {
                HeaderMetric(
                    value: Format.int(progress.recordsExtracted),
                    unit: nil,
                    label: "已提取记录"
                )
                HeaderMetric(
                    value: Format.int(progress.pendingBlobs),
                    unit: nil,
                    label: "待上传媒体"
                )
                HeaderMetric(
                    value: "\(elapsed)",
                    unit: " s",
                    label: "已用时"
                )
            }

        case .offline:
            let diskParts = splitFormattedBytes(manager.queue.totalDiskBytes)
            HStack(spacing: 28) {
                HeaderMetric(
                    value: "\(manager.queue.outboxBatches.count)",
                    unit: " 批",
                    label: "待补传"
                )
                HeaderMetric(
                    value: Format.int(manager.realtimeSpool?.pending_blobs ?? manager.queue.stagedFileCount),
                    unit: nil,
                    label: "暂存媒体"
                )
                HeaderMetric(
                    value: diskParts.number,
                    unit: diskParts.unit.map { " \($0)" },
                    label: "硬盘占用"
                )
            }

        case .authError:
            HStack(spacing: 12) {
                Button {
                    Task { await manager.refreshRemoteStatus() }
                } label: {
                    Text(manager.isTestingAPI ? "测试中…" : "重新测试")
                        .font(.system(size: 13, weight: .medium))
                        .padding(.horizontal, 6)
                }
                .buttonStyle(.glass)
                .buttonBorderShape(.capsule)
                .controlSize(.large)
                .disabled(manager.isTestingAPI)

                Button {
                    openSettingsServer()
                } label: {
                    Text("更新 Token…")
                        .font(.system(size: 13, weight: .semibold))
                        .padding(.horizontal, 8)
                }
                .buttonStyle(.glassProminent)
                .buttonBorderShape(.capsule)
                .tint(DS.action)
                .controlSize(.large)
            }

        case .setupRequired:
            Button {
                openOnboarding()
            } label: {
                Text("完成设置")
                    .font(.system(size: 13, weight: .semibold))
                    .padding(.horizontal, 8)
            }
            .buttonStyle(.glassProminent)
            .buttonBorderShape(.capsule)
            .tint(DS.action)
            .controlSize(.large)
        }
    }

    private func splitFormattedBytes(_ bytes: Int64) -> (number: String, unit: String?) {
        let formatted = Format.bytes(bytes)
        let parts = formatted.split(separator: " ", maxSplits: 1)
        if parts.count == 2 {
            return (String(parts[0]), String(parts[1]))
        }
        return (formatted, nil)
    }
}

private struct HeaderMetric: View {
    let value: String
    let unit: String?
    let label: String

    var body: some View {
        VStack(alignment: .trailing, spacing: 2) {
            HStack(alignment: .firstTextBaseline, spacing: 0) {
                Text(value)
                    .font(.system(size: 22, weight: .semibold))
                    .foregroundStyle(DS.label)
                    .monospacedDigit()
                if let unit {
                    Text(unit)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(DS.secondaryLabel)
                }
            }
            Text(label)
                .font(.system(size: 12))
                .foregroundStyle(DS.secondaryLabel)
                .fixedSize(horizontal: true, vertical: false)
        }
    }
}

// MARK: - 44pt Circular Sync Button (Liquid Glass)

struct SyncCircleButton: View {
    let health: AppHealth
    let action: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var spinAngle: Double = 0

    var body: some View {
        switch health {
        case .syncing(let progress):
            let helpLabel = progress.fraction.map { "同步中 \(Int(($0 * 100).rounded()))%" } ?? "同步中…"
            Button(action: {}) {
                ZStack {
                    Circle()
                        .stroke(DS.track, lineWidth: 3)
                        .frame(width: 38, height: 38)

                    if let fraction = progress.fraction {
                        Circle()
                            .trim(from: 0, to: min(1.0, max(0.05, fraction)))
                            .stroke(DS.accent, style: StrokeStyle(lineWidth: 3, lineCap: .round))
                            .rotationEffect(.degrees(-90))
                            .frame(width: 38, height: 38)
                    } else {
                        Circle()
                            .trim(from: 0, to: 0.35)
                            .stroke(DS.accent, style: StrokeStyle(lineWidth: 3, lineCap: .round))
                            .rotationEffect(.degrees(reduceMotion ? -90 : spinAngle - 90))
                            .frame(width: 38, height: 38)
                    }

                    Image(systemName: "arrow.triangle.2.circlepath")
                        .font(.system(size: 17, weight: .semibold))
                        .foregroundStyle(DS.accent)
                }
                .frame(width: 44, height: 44)
            }
            .buttonStyle(.glass)
            .buttonBorderShape(.circle)
            .disabled(true)
            .help(helpLabel)
            .accessibilityLabel(helpLabel)
            .onAppear {
                guard !reduceMotion else { return }
                spinAngle = 0
                withAnimation(.linear(duration: 1.1).repeatForever(autoreverses: false)) {
                    spinAngle = 360
                }
            }
            .onDisappear {
                spinAngle = 0
            }

        case .authError, .setupRequired:
            Button(action: action) {
                Image(systemName: "arrow.triangle.2.circlepath")
                    .font(.system(size: 19, weight: .semibold))
                    .frame(width: 32, height: 32)
            }
            .buttonStyle(.glass)
            .buttonBorderShape(.circle)
            .controlSize(.large)
            .disabled(health.isSetupRequired)
            .help("立即同步")
            .accessibilityLabel("立即同步")

        case .healthy, .offline:
            Button(action: action) {
                Image(systemName: "arrow.triangle.2.circlepath")
                    .font(.system(size: 19, weight: .semibold))
                    .frame(width: 32, height: 32)
            }
            .buttonStyle(.glassProminent)
            .buttonBorderShape(.circle)
            .controlSize(.large)
            .tint(DS.action)
            .help("立即同步")
            .accessibilityLabel("立即同步")
        }
    }
}
