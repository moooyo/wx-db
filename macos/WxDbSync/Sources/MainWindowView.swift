import SwiftUI

/// Main window shell implementing HANDOFF §4.1–4.3:
/// - 212pt native macOS 26/27 floating inset Liquid Glass sidebar (kept active via hidden unified toolbar)
/// - Single-layer `WxAccentTint` active row capsule (dimming to neutral `WxSunken` when window inactive)
/// - Shared 104pt StatusHeader pinned above scrollable content; Diagnostics fills fixed window height
struct MainWindowView: View {
    @Bindable var manager: SyncManager
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void

    @Environment(\.controlActiveState) private var controlActiveState
    @FocusState private var sidebarFocused: Bool
    @State private var detailViewportHeight: CGFloat = 760

    var body: some View {
        NavigationSplitView {
            sidebarContent
                .toolbar(removing: .sidebarToggle)
                .navigationSplitViewColumnWidth(DS.sidebarWidth)
        } detail: {
            detailContent
                .background(DS.window.ignoresSafeArea())
                .toolbar(removing: .title)
                .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        }
        .toolbar(removing: .title)
        .toolbar(removing: .sidebarToggle)
        .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
    }

    @ViewBuilder
    private var detailContent: some View {
        if manager.selectedSection == .diagnostics {
            VStack(spacing: 0) {
                StatusHeaderView(
                    manager: manager,
                    opaqueBackground: true,
                    openSettingsServer: openSettingsServer,
                    openOnboarding: openOnboarding
                )
                DiagnosticsPage(manager: manager)
                    .padding(.horizontal, DS.pagePaddingX)
                    .padding(.bottom, DS.pagePaddingBottom)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .clipped()
            .ignoresSafeArea(.container, edges: .top)
        } else {
            ScrollView {
                Group {
                    switch manager.selectedSection {
                    case .overview:
                        OverviewPage(manager: manager, viewportHeight: detailViewportHeight)
                    case .history:
                        HistoryPage(manager: manager)
                    case .queue:
                        QueuePage(manager: manager)
                    case .diagnostics:
                        EmptyView()
                    }
                }
                .padding(.horizontal, DS.pagePaddingX)
                .padding(.bottom, DS.pagePaddingBottom)
            }
            .onGeometryChange(for: CGFloat.self) { proxy in
                proxy.size.height
            } action: { newHeight in
                if newHeight > 0 && abs(newHeight - detailViewportHeight) >= 1 {
                    detailViewportHeight = newHeight
                }
            }
            .scrollIndicators(.hidden)
            .scrollEdgeEffectStyle(.soft, for: .top)
            .safeAreaBar(edge: .top, spacing: 0) {
                StatusHeaderView(
                    manager: manager,
                    opaqueBackground: false,
                    openSettingsServer: openSettingsServer,
                    openOnboarding: openOnboarding
                )
            }
            .ignoresSafeArea(.container, edges: .top)
        }
    }

    private var sidebarContent: some View {
        let isInactive = controlActiveState == .inactive

        return List {
            ForEach(SidebarSection.allCases) { section in
                SidebarNavRow(
                    section: section,
                    isSelected: manager.selectedSection == section,
                    isInactive: isInactive,
                    badgeCount: badgeCount(for: section),
                    badgeFill: section == .queue ? DS.orangeFill : DS.redFill,
                    badgeAccessibility: section == .queue
                        ? "\(manager.queueBadgeCount) 批待补传"
                        : "\(manager.diagnosticsBadgeCount) 个问题"
                ) {
                    manager.selectedSection = section
                    sidebarFocused = true
                }
                .listRowInsets(EdgeInsets(top: 1, leading: 2, bottom: 1, trailing: 2))
                .listRowBackground(Color.clear)
                .listRowSeparator(.hidden)
            }
        }
        .listStyle(.sidebar)
        .focusable()
        .focused($sidebarFocused)
        .focusEffectDisabled()
        .onKeyPress(.upArrow) {
            moveSidebarSelection(delta: -1)
        }
        .onKeyPress(.downArrow) {
            moveSidebarSelection(delta: 1)
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            SidebarAccountFooter(
                account: manager.config.wxid.isEmpty ? "未识别微信账号" : manager.config.wxid,
                host: manager.config.serverHostDisplay,
                action: openSettingsServer
            )
            .padding(.horizontal, 10)
            .padding(.bottom, 10)
        }
    }

    private func moveSidebarSelection(delta: Int) -> KeyPress.Result {
        let all = SidebarSection.allCases
        guard let idx = all.firstIndex(of: manager.selectedSection) else { return .ignored }
        let nextIdx = min(all.count - 1, max(0, idx + delta))
        manager.selectedSection = all[nextIdx]
        return .handled
    }

    private func badgeCount(for section: SidebarSection) -> Int {
        switch section {
        case .queue: manager.queueBadgeCount
        case .diagnostics: manager.diagnosticsBadgeCount
        case .overview, .history: 0
        }
    }
}

private struct SidebarNavRow: View {
    let section: SidebarSection
    let isSelected: Bool
    let isInactive: Bool
    let badgeCount: Int
    let badgeFill: Color
    let badgeAccessibility: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 10) {
                Image(systemName: section.icon)
                    .font(.system(size: 16, weight: .medium))
                    .foregroundStyle(isInactive ? DS.secondaryLabel : DS.accent)
                    .frame(width: 18, alignment: .center)

                Text(section.rawValue)
                    .font(.system(size: 13, weight: isSelected ? .semibold : .regular))
                    .foregroundStyle(.primary)
                    .lineLimit(1)

                Spacer(minLength: 4)

                if badgeCount > 0 {
                    SidebarBadgePill(count: badgeCount, fill: badgeFill)
                        .accessibilityLabel(badgeAccessibility)
                }
            }
            .padding(.leading, 10)
            .padding(.trailing, 8)
            .frame(height: 32)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .buttonStyle(SidebarNavRowButtonStyle(isSelected: isSelected, isInactive: isInactive))
        .accessibilityAddTraits(isSelected ? [.isSelected] : [])
    }
}

private struct SidebarNavRowButtonStyle: ButtonStyle {
    let isSelected: Bool
    let isInactive: Bool
    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: 8, style: .continuous)
        configuration.label
            .background(backgroundColor(isPressed: configuration.isPressed), in: shape)
            .contentShape(shape)
            .onHover { isHovered = $0 }
    }

    private func backgroundColor(isPressed: Bool) -> Color {
        if isPressed {
            return DS.pressedOverlay
        }
        if isSelected {
            return isInactive ? DS.sunken : DS.accentTint
        }
        return isHovered ? DS.hoverOverlay : Color.clear
    }
}

private struct SidebarAccountFooter: View {
    let account: String
    let host: String
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            VStack(alignment: .leading, spacing: 1) {
                Text(account)
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(host)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .padding(.horizontal, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .frame(height: 50)
            .background(
                isHovered ? DS.hoverOverlay : .clear,
                in: RoundedRectangle(cornerRadius: 8, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        }
        .buttonStyle(WxPressOpacityButtonStyle())
        .help("服务器设置")
        .onHover { isHovered = $0 }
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
