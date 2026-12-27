import SwiftUI

/// Shared 104pt status header pinned at the top of every main-window page (HANDOFF §4.3).
/// Trailing metrics and sync button live in the 332pt `MainGrid` secondary column so their
/// leading edge locks onto the global `x = 916` vertical rail.
struct StatusHeaderView: View {
    let manager: SyncManager
    var opaqueBackground: Bool = false
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void

    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        Group {
            switch manager.appStatus {
            case .syncing, .offline:
                TimelineView(.periodic(from: .now, by: 1.0)) { context in
                    headerContent(now: context.date)
                }
            case .healthy:
                TimelineView(.periodic(from: .now, by: 30.0)) { context in
                    headerContent(now: context.date)
                }
            case .authError, .serviceUnavailable, .paused, .setup:
                headerContent(now: Date())
            }
        }
        .frame(maxWidth: .infinity)
        .frame(height: DS.headerHeight, alignment: .top)
        .background {
            ZStack {
                if opaqueBackground || reduceTransparency || contrast == .increased {
                    DS.window
                } else {
                    DS.window.opacity(0.93)
                        .mask(
                            LinearGradient(
                                stops: [
                                    .init(color: .black, location: 0.0),
                                    .init(color: .black, location: 0.84),
                                    .init(color: .clear, location: 1.0),
                                ],
                                startPoint: .top,
                                endPoint: .bottom
                            )
                        )
                }
                WindowDragHandle()
            }
        }
    }

    private func headerContent(now: Date) -> some View {
        let status = manager.appStatus

        return MainGrid(alignment: .center) {
            HStack(alignment: .center, spacing: 14) {
                StatusOrb(status: status, size: 44)

                VStack(alignment: .leading, spacing: 1) {
                    Text(status.title)
                        .font(.system(size: 22, weight: .bold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)

                    Text(manager.mainHeaderSubtitle(now: now))
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                        .lineLimit(1)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        } side: {
            HStack(alignment: .center, spacing: 16) {
                switch status {
                case .authError:
                    Spacer(minLength: 0)
                    HeaderFixButton(title: "更新 Token…", action: openSettingsServer)

                case .setup:
                    Spacer(minLength: 0)
                    HeaderFixButton(title: "完成设置…", action: openOnboarding)

                default:
                    metricsStrip(status: status)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }

                SyncCircleButton(
                    status: status,
                    isRetrying: manager.isRetryingSync,
                    isDoneFlash: manager.syncDoneFlash
                ) {
                    manager.triggerSyncOrRetry()
                }
            }
            .frame(width: DS.secondaryColumnWidth, alignment: .trailing)
        }
        .padding(.top, DS.headerPaddingTop)
        .padding(.horizontal, DS.pagePaddingX)
    }

    private func metricsStrip(status: AppStatus) -> some View {
        let directRecords = Format.int(manager.realtimeSpool?.delivered_records_total ?? 0)
        let recalls = Format.int(manager.realtimeSpool?.recalls_captured_total ?? 0)

        return HStack(alignment: .center, spacing: 8) {
            if case .offline(_, let batches) = status {
                HeaderMetricCell(value: "\(batches)", unit: "批", label: "待补传")
            } else {
                HeaderMetricCell(
                    value: manager.remoteLatencyMs.map(String.init) ?? "—",
                    unit: manager.remoteLatencyMs != nil ? "ms" : nil,
                    label: "服务器延迟"
                )
            }
            HeaderMetricCell(value: directRecords, unit: nil, label: "本次直推")
            HeaderMetricCell(value: recalls, unit: nil, label: "防撤回")
        }
    }
}

private struct HeaderMetricCell: View {
    let value: String
    let unit: String?
    let label: String

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 0) {
                Text(value)
                    .font(.system(size: 20, weight: .semibold))
                    .foregroundStyle(.primary)
                    .monospacedDigit()
                    .lineLimit(1)
                    .minimumScaleFactor(0.8)
                if let unit {
                    Text(" \(unit)")
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(DS.secondaryLabel)
                        .lineLimit(1)
                }
            }
            .frame(height: 27, alignment: .leading)

            Text(label)
                .font(.system(size: 12))
                .foregroundStyle(DS.secondaryLabel)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Prominent 44pt capsule fix button rendered beside the circular sync button on auth/setup states.
private struct HeaderFixButton: View {
    let title: String
    let action: () -> Void
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 18)
                .frame(height: 44)
                .contentShape(Capsule())
        }
        .buttonStyle(HeaderFixButtonStyle(reduceTransparency: reduceTransparency))
    }
}

private struct HeaderFixButtonStyle: ButtonStyle {
    let reduceTransparency: Bool
    @Environment(\.colorSchemeContrast) private var contrast

    func makeBody(configuration: Configuration) -> some View {
        Group {
            if reduceTransparency {
                configuration.label
                    .background(DS.action, in: Capsule())
                    .overlay {
                        if configuration.isPressed {
                            Capsule().fill(Color.black.opacity(0.16))
                        }
                    }
            } else {
                configuration.label
                    .glassEffect(.regular.tint(DS.action).interactive(), in: .capsule)
            }
        }
        .overlay {
            if contrast == .increased {
                Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1)
            }
        }
        .shadow(color: DS.action.opacity(0.28), radius: 8, x: 0, y: 3)
    }
}

// MARK: - 44×44 Circular Liquid Glass Sync Button (HANDOFF §4.3 & controls/01–07)

struct SyncCircleButton: View {
    let status: AppStatus
    let isRetrying: Bool
    let isDoneFlash: Bool
    let action: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast

    private var isProminent: Bool {
        switch status {
        case .healthy, .offline, .paused:
            return !isRetrying && !isDoneFlash
        case .syncing, .authError, .serviceUnavailable, .setup:
            return false
        }
    }

    private var isDisabled: Bool {
        status.isSyncing || status.isSetup || isRetrying
    }

    private var helpText: String {
        if case .syncing(let progress) = status {
            if let pct = progress.percent {
                return "正在同步，\(pct)%"
            }
            return "正在同步"
        }
        if isRetrying { return "正在重试" }
        if isDoneFlash { return "已同步" }
        return "立即同步"
    }

    var body: some View {
        Button(action: action) {
            ZStack {
                switch status {
                case .syncing(let progress):
                    if let pct = progress.percent {
                        Circle()
                            .stroke(DS.track, lineWidth: 3)
                            .frame(width: 38, height: 38)
                        Circle()
                            .trim(from: 0, to: CGFloat(pct) / 100.0)
                            .stroke(DS.accent, style: StrokeStyle(lineWidth: 3, lineCap: .round))
                            .rotationEffect(.degrees(-90))
                            .frame(width: 38, height: 38)
                        Text("\(pct)")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                    } else {
                        WxSpinnerArc(size: 20, lineWidth: 2.5, color: DS.accent)
                    }

                default:
                    if isRetrying {
                        WxSpinnerArc(size: 20, lineWidth: 2.5, color: DS.accent)
                    } else if isDoneFlash {
                        Image(systemName: "checkmark")
                            .font(.system(size: 20, weight: .bold))
                            .foregroundStyle(.white)
                    } else {
                        Image(systemName: "arrow.triangle.2.circlepath")
                            .font(.system(size: 20, weight: .semibold))
                            .foregroundStyle(isProminent ? Color.white : Color.primary)
                    }
                }
            }
            .frame(width: 44, height: 44)
            .contentShape(Circle())
        }
        .buttonStyle(
            SyncCircleStyle(
                visualKind: visualKind,
                reduceMotion: reduceMotion,
                reduceTransparency: reduceTransparency,
                increasedContrast: contrast == .increased
            )
        )
        .disabled(isDisabled)
        .help(helpText)
        .accessibilityLabel(helpText)
    }

    private enum VisualKind: Equatable {
        case prominentBlue
        case doneGreen
        case neutralSurface
        case neutralGlass
    }

    private var visualKind: VisualKind {
        if status.isSyncing || isRetrying {
            return .neutralSurface
        }
        if isDoneFlash {
            return .doneGreen
        }
        if isProminent {
            return .prominentBlue
        }
        return .neutralGlass
    }

    private struct SyncCircleStyle: ButtonStyle {
        let visualKind: VisualKind
        let reduceMotion: Bool
        let reduceTransparency: Bool
        let increasedContrast: Bool

        func makeBody(configuration: Configuration) -> some View {
            Group {
                switch visualKind {
                case .prominentBlue:
                    if reduceTransparency {
                        configuration.label
                            .background(DS.action, in: Circle())
                            .overlay {
                                if configuration.isPressed {
                                    Circle().fill(Color.black.opacity(0.16))
                                }
                            }
                    } else {
                        configuration.label
                            .glassEffect(.regular.tint(DS.action).interactive(), in: .circle)
                    }

                case .doneGreen:
                    configuration.label
                        .background(DS.greenFill, in: Circle())

                case .neutralSurface:
                    configuration.label
                        .background(DS.controlSurface, in: Circle())
                        .overlay(
                            Circle()
                                .strokeBorder(DS.fieldBorder, lineWidth: 1)
                        )
                        .shadow(color: Color.black.opacity(0.10), radius: 6, x: 0, y: 2)

                case .neutralGlass:
                    if reduceTransparency {
                        configuration.label
                            .background(DS.controlSurface, in: Circle())
                            .overlay(
                                Circle()
                                    .strokeBorder(DS.fieldBorder, lineWidth: 1)
                            )
                    } else {
                        configuration.label
                            .glassEffect(.regular.interactive(), in: .circle)
                    }
                }
            }
            .overlay {
                if increasedContrast && visualKind != .neutralSurface && !(visualKind == .neutralGlass && reduceTransparency) {
                    Circle().strokeBorder(DS.fieldBorder, lineWidth: 1)
                }
            }
            .shadow(
                color: visualKind == .prominentBlue ? DS.action.opacity(0.32) : .clear,
                radius: visualKind == .prominentBlue ? 8 : 0,
                x: 0,
                y: visualKind == .prominentBlue ? 4 : 0
            )
            .scaleEffect(configuration.isPressed && !reduceMotion ? 1.05 : 1.0)
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.28), value: visualKind)
            .animation(reduceMotion ? nil : .spring(response: 0.18, dampingFraction: 0.65), value: configuration.isPressed)
        }
    }
}
