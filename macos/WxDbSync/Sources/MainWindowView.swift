import SwiftUI

struct MainWindowView: View {
    @Bindable var manager: SyncManager
    let openSettingsServer: () -> Void
    let openOnboarding: () -> Void

    var body: some View {
        NavigationSplitView {
            sidebarContent
                .toolbar(removing: .sidebarToggle)
                .navigationSplitViewColumnWidth(min: 224, ideal: 232, max: 280)
        } detail: {
            ScrollView {
                VStack(alignment: .leading, spacing: DS.headerToCards) {
                    StatusHeaderView(
                        manager: manager,
                        openSettingsServer: openSettingsServer,
                        openOnboarding: openOnboarding
                    )

                    switch manager.selectedSection {
                    case .overview:
                        OverviewPage(manager: manager)
                    case .history:
                        HistoryPage(manager: manager)
                    case .queue:
                        QueuePage(manager: manager)
                    case .diagnostics:
                        DiagnosticsPage(manager: manager)
                    }
                }
                .padding(.horizontal, DS.contentInsetH)
                .padding(.top, DS.contentTop)
                .padding(.bottom, 28)
            }
            .ignoresSafeArea(.container, edges: .top)
            .scrollEdgeEffectStyle(.soft, for: .top)
            .background(DS.windowBackground.ignoresSafeArea())
            .toolbar(removing: .title)
            .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        }
        .toolbar(removing: .title)
        .toolbar(removing: .sidebarToggle)
        .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
    }

    private var sidebarContent: some View {
        List(SidebarSection.allCases, selection: $manager.selectedSection) { section in
            HStack(spacing: 8) {
                Label {
                    Text(section.rawValue)
                        .lineLimit(1)
                        .fixedSize(horizontal: true, vertical: false)
                } icon: {
                    Image(systemName: section.icon)
                        .foregroundStyle(Color.accentColor)
                }

                Spacer(minLength: 4)

                if section == .queue && manager.queueBadgeCount > 0 {
                    SidebarBadgePill(count: manager.queueBadgeCount, fill: DS.orangeFill)
                        .accessibilityLabel("\(manager.queueBadgeCount) 批待补传")
                } else if section == .diagnostics && manager.diagnosticsBadgeCount > 0 {
                    SidebarBadgePill(count: manager.diagnosticsBadgeCount, fill: DS.redFill)
                        .accessibilityLabel("\(manager.diagnosticsBadgeCount) 个问题")
                }
            }
            .tag(section)
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            VStack(alignment: .leading, spacing: 3) {
                Divider()
                    .padding(.bottom, 8)
                Text(manager.config.wxid.isEmpty ? "未识别微信账号" : manager.config.wxid)
                    .font(.callout.weight(.semibold).monospaced())
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(manager.config.serverHostDisplay)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .padding(.horizontal, 10)
            .padding(.bottom, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(minWidth: 224)
    }
}

private struct SidebarBadgePill: View {
    let count: Int
    let fill: Color

    var body: some View {
        Text("\(count)")
            .font(.subheadline.weight(.bold))
            .monospacedDigit()
            .foregroundStyle(.white)
            .padding(.horizontal, 6)
            .frame(minWidth: 20, minHeight: 18)
            .background(fill, in: Capsule())
    }
}

struct PipelineMiniStat: View {
    let value: String
    let label: String
    var valueColor: Color = .primary
    var valueFont: Font = .system(size: 20, weight: .semibold)

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(value)
                .font(valueFont)
                .foregroundStyle(valueColor)
                .monospacedDigit()
                .lineLimit(1)
            Text(label)
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
