import AppKit
import SwiftUI

/// Settings window implementing HANDOFF §6:
/// - Seamless unified window background with centered tab title and macOS 26/27 Liquid Glass pill tab switcher
/// - Smooth window height resize per tab (`服务器` ~337, `同步` ~568, `数据源` ~422)
/// - No global save bar: Sync & Data Source changes apply immediately with a 1.8s inline green "✓ 已生效" indicator
/// - Server tab verifies URL & Token before saving (Enter to submit, "还原", and "仍要保存" on 401/503/timeout)
struct SettingsWindowView: View {
    @Bindable var manager: SyncManager

    @State private var draftURL: String = ""
    @State private var draftToken: String = ""
    @State private var revealToken: Bool = false
    @State private var serverOutcome: ServerVerificationOutcome?
    @State private var lastVerifiedResult: ConnectionTestResult?
    @State private var lastTestWasSave: Bool = false

    @State private var draftKeychainAccount: String = ""

    @State private var savedBadgeGroup: SavedGroup?
    @State private var savedBadgeTask: Task<Void, Never>?
    @State private var measuredContentHeight: CGFloat = 0

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast
    @Namespace private var tabThumbNamespace

    private enum SavedGroup: Equatable {
        case sched
        case mem
        case src
        case spool
    }

    var body: some View {
        VStack(spacing: 0) {
            // 28pt titlebar safe area + 14pt top + 56pt pill + 18pt bottom = 116pt floating header
            floatingTabBar
                .padding(.top, 14)
                .padding(.bottom, 18)

            // Active tab content pinned to top-leading without cross-tab height/transition fighting
            Group {
                switch manager.selectedSettingsTab {
                case .server:
                    serverTabContent
                case .sync:
                    syncTabContent
                case .source:
                    sourceTabContent
                }
            }
            .frame(width: DS.settingsWidth, alignment: .topLeading)
            .transaction { $0.animation = nil }
        }
        .fixedSize(horizontal: false, vertical: true)
        .onGeometryChange(for: CGFloat.self) { proxy in
            ceil(proxy.size.height)
        } action: { newHeight in
            if newHeight > 0 && abs(newHeight - measuredContentHeight) >= 1 {
                measuredContentHeight = newHeight
            }
        }
        .frame(
            minWidth: DS.settingsWidth,
            maxWidth: DS.settingsWidth,
            minHeight: 0,
            maxHeight: .infinity,
            alignment: .top
        )
        .clipped()
        .overlay(alignment: .top) {
            ZStack {
                WindowDragHandle()
                Text(manager.selectedSettingsTab.rawValue)
                    .font(.system(size: 13, weight: .bold))
                    .foregroundStyle(.primary)
                    .allowsHitTesting(false)
            }
            .frame(height: 28)
            .frame(maxWidth: .infinity)
            .frame(maxHeight: .infinity, alignment: .top)
            .ignoresSafeArea(.container, edges: .top)
        }
        .background(DS.window.ignoresSafeArea())
        .background(
            TopPinnedWindowChromeConfigurator(
                title: manager.selectedSettingsTab.rawValue,
                width: DS.settingsWidth,
                contentHeight: measuredContentHeight,
                reduceMotion: reduceMotion
            )
        )
        .windowMinimizeBehavior(.disabled)
        .windowResizeBehavior(.disabled)
        .windowFullScreenBehavior(.disabled)
        .onAppear {
            syncServerDraftFromManager()
            draftKeychainAccount = manager.config.account
            refreshSystemStatus()
        }
        .onDisappear {
            commitKeychainAccount()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            refreshSystemStatus()
        }
        .onChange(of: manager.selectedSettingsTab) { oldTab, newTab in
            if oldTab == .source {
                commitKeychainAccount()
            }
            if newTab == .server {
                if !isServerDirty {
                    draftURL = manager.config.apiBaseURL
                    draftToken = manager.apiToken
                }
                syncServerOutcomeWithAuthError()
            }
        }
        .onChange(of: manager.detectedAuthErrorCode) { _, _ in
            syncServerOutcomeWithAuthError()
        }
        .onChange(of: manager.config.apiBaseURL) { _, newValue in
            if !isServerDirty {
                draftURL = newValue
            }
        }
        .onChange(of: manager.apiToken) { _, newValue in
            if !isServerDirty {
                draftToken = newValue
            }
        }
        .onChange(of: manager.config.account) { _, newValue in
            if draftKeychainAccount != newValue {
                draftKeychainAccount = newValue
            }
        }
    }

    // MARK: - Floating Liquid Glass Pill Tab Bar

    private var floatingTabBar: some View {
        HStack(spacing: 0) {
            ForEach(SettingsTab.allCases) { tab in
                let isSelected = manager.selectedSettingsTab == tab
                Button {
                    guard manager.selectedSettingsTab != tab else { return }
                    manager.selectedSettingsTab = tab
                } label: {
                    VStack(spacing: 2) {
                        Image(systemName: tab.icon)
                            .font(.system(size: 17, weight: .medium))
                            .foregroundStyle(isSelected ? DS.accentText : DS.secondaryLabel)
                        Text(tab.rawValue)
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(isSelected ? Color.primary : DS.secondaryLabel)
                    }
                    .frame(maxWidth: .infinity)
                    .frame(height: 48)
                    .background {
                        if isSelected {
                            Capsule()
                                .fill(DS.buttonFill)
                                .matchedGeometryEffect(id: "settings-tab-thumb", in: tabThumbNamespace)
                        }
                    }
                    .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(isSelected ? [.isSelected] : [])
            }
        }
        .padding(4)
        .frame(width: 264, height: 56)
        .animation(
            reduceMotion ? nil : .spring(response: 0.24, dampingFraction: 0.84),
            value: manager.selectedSettingsTab
        )
        .background {
            if reduceTransparency {
                Capsule()
                    .fill(DS.groupFill)
                    .overlay(Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1))
            } else {
                Capsule()
                    .fill(Color.clear)
                    .glassEffect(.regular, in: .capsule)
                    .overlay {
                        if contrast == .increased {
                            Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1)
                        }
                    }
            }
        }
        .onKeyPress(.leftArrow) {
            moveTab(delta: -1)
        }
        .onKeyPress(.rightArrow) {
            moveTab(delta: 1)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("设置分页")
    }

    private func moveTab(delta: Int) -> KeyPress.Result {
        let all = SettingsTab.allCases
        guard let idx = all.firstIndex(of: manager.selectedSettingsTab) else { return .ignored }
        let next = all[(idx + delta + all.count) % all.count]
        manager.selectedSettingsTab = next
        return .handled
    }

    // MARK: - Tab 1: Server

    private var isServerDirty: Bool {
        draftURL != manager.config.apiBaseURL || draftToken != manager.apiToken
    }

    private var serverTabContent: some View {
        let outcome = serverOutcome
        let isRunning = outcome?.isRunning == true
        let showForceSave = isServerDirty && lastTestWasSave && (outcome?.canForceSave == true)

        return VStack(alignment: .leading, spacing: 0) {
            WxGroupBox {
                VStack(spacing: 0) {
                    // Row 1: Server URL
                    HStack(spacing: 12) {
                        Text("服务器地址")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        WxTextField(
                            placeholder: "https://archive.example.com",
                            text: Binding(
                                get: { draftURL },
                                set: { newValue in
                                    guard newValue != draftURL else { return }
                                    draftURL = newValue
                                    serverOutcome = nil
                                }
                            ),
                            isError: outcome?.highlightsURL == true,
                            onSubmit: { handleServerSubmit() }
                        )
                        .frame(width: 380)
                    }
                    .frame(minHeight: 54)

                    WxDivider()

                    // Row 2: Sync Token
                    HStack(spacing: 12) {
                        Text("Sync Token")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        WxTokenField(
                            token: Binding(
                                get: { draftToken },
                                set: { newValue in
                                    guard newValue != draftToken else { return }
                                    draftToken = newValue
                                    serverOutcome = nil
                                }
                            ),
                            reveal: $revealToken,
                            isError: outcome?.highlightsToken == true,
                            onSubmit: { handleServerSubmit() }
                        )
                        .frame(width: 380)
                    }
                    .frame(minHeight: 54)

                    WxDivider()

                    // Row 3: Fixed-height Verification Status + Action Buttons
                    HStack(spacing: 12) {
                        HStack(spacing: 10) {
                            if let outcome {
                                outcomeIcon(outcome)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(outcome.title)
                                        .font(.system(size: 13, weight: .semibold))
                                        .foregroundStyle(outcome.isFailure ? DS.redText : Color.primary)
                                        .monospacedDigit()
                                        .lineLimit(1)
                                    Text(outcome.subtitle)
                                        .font(.system(size: 12))
                                        .foregroundStyle(DS.secondaryLabel)
                                        .lineLimit(1)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        if showForceSave {
                            Button("仍要保存") {
                                forceSaveServerSettings()
                            }
                            .buttonStyle(WxCapsuleButtonStyle(prominent: false))
                            .disabled(isRunning)
                        }

                        if !isServerDirty {
                            Button("测试连接") {
                                runServerVerification(saveOnSuccess: false)
                            }
                            .buttonStyle(WxCapsuleButtonStyle(prominent: false))
                            .disabled(isRunning)
                        } else {
                            Button("还原") {
                                serverOutcome = nil
                                lastVerifiedResult = nil
                                lastTestWasSave = false
                                syncServerDraftFromManager()
                            }
                            .buttonStyle(WxCapsuleButtonStyle(prominent: false))
                            .disabled(isRunning)

                            Button("验证并保存") {
                                runServerVerification(saveOnSuccess: true)
                            }
                            .buttonStyle(WxCapsuleButtonStyle(prominent: true))
                            .disabled(isRunning)
                        }
                    }
                    .frame(minHeight: 54)
                }
            }

            Text("Token 只能写入同步数据和查看汇总，读不到聊天内容；保存在 macOS 钥匙串。")
                .font(.system(size: 12))
                .foregroundStyle(DS.secondaryLabel)
                .padding(.top, 8)
                .padding(.horizontal, 4)
        }
        .padding(.top, 4)
        .padding(.horizontal, 32)
        .padding(.bottom, 28)
    }

    @ViewBuilder
    private func outcomeIcon(_ outcome: ServerVerificationOutcome) -> some View {
        switch outcome {
        case .verifying:
            WxSpinnerArc(size: 16, lineWidth: 2.2, color: DS.accent)
                .frame(width: 20, height: 20)
        case .testOK, .saved:
            WxCheckDot(state: .ok, size: 20)
        case .unauthorized401, .unavailable503, .timeout, .badURL:
            WxCheckDot(state: .bad, size: 20)
        }
    }

    private func refreshSystemStatus() {
        manager.loginItemEnabled = LoginItemService.isInstalled()
        manager.refreshPermissions()
    }

    private func syncServerDraftFromManager() {
        draftURL = manager.config.apiBaseURL
        draftToken = manager.apiToken
        syncServerOutcomeWithAuthError()
    }

    private func syncServerOutcomeWithAuthError() {
        guard !isServerDirty, serverOutcome?.isRunning != true else { return }
        if let code = manager.detectedAuthErrorCode {
            if code == 401 {
                serverOutcome = .unauthorized401
            } else if code == 503 {
                serverOutcome = .unavailable503
            }
        } else if serverOutcome == .unauthorized401 || serverOutcome == .unavailable503 {
            serverOutcome = nil
        }
    }

    private func handleServerSubmit() {
        guard serverOutcome?.isRunning != true else { return }
        runServerVerification(saveOnSuccess: isServerDirty)
    }

    private func runServerVerification(saveOnSuccess: Bool) {
        let url = draftURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let tok = draftToken.trimmingCharacters(in: .whitespacesAndNewlines)
        lastTestWasSave = saveOnSuccess
        lastVerifiedResult = nil

        guard AppConfig.isValidServerURL(url) else {
            serverOutcome = .badURL
            return
        }

        serverOutcome = .verifying(host: AppConfig.hostDisplay(for: url))
        Task {
            let result = await manager.testConnection(baseURL: url, token: tok)
            lastVerifiedResult = result
            let mapped = ServerVerificationOutcome.from(connectionResult: result)
            if mapped.isSuccess && saveOnSuccess {
                manager.saveServerSettings(baseURL: url, token: tok, verifiedResult: result, forced: false)
                draftURL = manager.config.apiBaseURL
                draftToken = manager.apiToken
                serverOutcome = .saved
            } else {
                serverOutcome = mapped
            }
        }
    }

    private func forceSaveServerSettings() {
        let url = draftURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let tok = draftToken.trimmingCharacters(in: .whitespacesAndNewlines)
        manager.saveServerSettings(baseURL: url, token: tok, verifiedResult: lastVerifiedResult, forced: true)
        draftURL = manager.config.apiBaseURL
        draftToken = manager.apiToken
        serverOutcome = .saved
        lastTestWasSave = false
    }

    // MARK: - Tab 2: Sync

    private var syncTabContent: some View {
        let schedEnabled = manager.config.autoSyncEnabled
        let memEnabled = manager.config.pureMemoryMode

        return VStack(alignment: .leading, spacing: 20) {
            // Group 1: Launch at Login
            WxGroupBox {
                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 1) {
                        Text("登录时启动")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                        Text("在菜单栏静默运行，不打开窗口")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    Toggle("登录时启动", isOn: Binding(
                        get: { manager.loginItemEnabled },
                        set: { manager.toggleLoginItem($0) }
                    ))
                    .toggleStyle(.switch)
                    .labelsHidden()
                }
                .frame(minHeight: 50)
            }

            // Group 2: Scheduled Catch-up Sync
            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("定期兜底同步", showSaved: savedBadgeGroup == .sched)

                WxGroupBox {
                    HStack(spacing: 12) {
                        VStack(alignment: .leading, spacing: 1) {
                            Text("同步间隔")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                            if !schedEnabled {
                                Text("已关闭，可在概览中打开")
                                    .font(.system(size: 12))
                                    .foregroundStyle(DS.secondaryLabel)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)

                        WxSegmentedPicker(
                            options: [
                                WxSegmentOption(value: 180, label: "3 分钟"),
                                WxSegmentOption(value: 600, label: "10 分钟"),
                                WxSegmentOption(value: 1800, label: "30 分钟"),
                                WxSegmentOption(value: 3600, label: "60 分钟"),
                            ],
                            selection: Binding(
                                get: { manager.config.syncIntervalSeconds },
                                set: { newValue in
                                    guard newValue != manager.config.syncIntervalSeconds else { return }
                                    manager.updateSyncInterval(newValue)
                                    flashSaved(.sched)
                                }
                            ),
                            accessibilityLabelText: "同步间隔"
                        )
                    }
                    .frame(minHeight: 50)
                    .disabled(!schedEnabled)
                    .opacity(schedEnabled ? 1.0 : 0.4)
                }
            }

            // Group 3: Real-time Capture
            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("实时采集", showSaved: savedBadgeGroup == .mem)

                WxGroupBox {
                    VStack(spacing: 0) {
                        HStack(spacing: 12) {
                            VStack(alignment: .leading, spacing: 1) {
                                Text("纯内存模式")
                                    .font(.system(size: 13))
                                    .foregroundStyle(.primary)
                                Text(memEnabled ? "数据在内存里攒批直推，日常不写硬盘" : "已关闭，新消息会直接写入硬盘队列后再推送")
                                    .font(.system(size: 12))
                                    .foregroundStyle(DS.secondaryLabel)
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            Toggle("纯内存模式", isOn: Binding(
                                get: { manager.config.pureMemoryMode },
                                set: { newValue in
                                    guard newValue != manager.config.pureMemoryMode else { return }
                                    manager.togglePureMemoryMode(newValue)
                                    flashSaved(.mem)
                                }
                            ))
                            .toggleStyle(.switch)
                            .labelsHidden()
                        }
                        .frame(minHeight: 50)

                        WxDivider()

                        HStack(spacing: 12) {
                            Text("内存上限")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(maxWidth: .infinity, alignment: .leading)

                            WxSegmentedPicker(
                                options: [
                                    WxSegmentOption(value: 32, label: "32 MiB"),
                                    WxSegmentOption(value: 64, label: "64 MiB"),
                                    WxSegmentOption(value: 128, label: "128 MiB"),
                                    WxSegmentOption(value: 256, label: "256 MiB"),
                                ],
                                selection: Binding(
                                    get: { manager.config.maxMemorySpoolMiB },
                                    set: { newValue in
                                        guard newValue != manager.config.maxMemorySpoolMiB else { return }
                                        manager.updateMemorySpoolMiB(newValue)
                                        flashSaved(.mem)
                                    }
                                ),
                                accessibilityLabelText: "内存上限"
                            )
                        }
                        .frame(minHeight: 50)
                        .disabled(!memEnabled)
                        .opacity(memEnabled ? 1.0 : 0.4)

                        WxDivider()

                        HStack(spacing: 12) {
                            Text("断网多久后写入硬盘")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(maxWidth: .infinity, alignment: .leading)

                            WxSegmentedPicker(
                                options: [
                                    WxSegmentOption(value: 30, label: "30 秒"),
                                    WxSegmentOption(value: 60, label: "60 秒"),
                                    WxSegmentOption(value: 300, label: "5 分钟"),
                                ],
                                selection: Binding(
                                    get: { manager.config.spillAfterSeconds },
                                    set: { newValue in
                                        guard newValue != manager.config.spillAfterSeconds else { return }
                                        manager.updateSpillAfterSeconds(newValue)
                                        flashSaved(.mem)
                                    }
                                ),
                                accessibilityLabelText: "断网多久后写入硬盘"
                            )
                        }
                        .frame(minHeight: 50)
                        .disabled(!memEnabled)
                        .opacity(memEnabled ? 1.0 : 0.4)

                        WxDivider()

                        HStack(spacing: 12) {
                            Text("推送间隔")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(maxWidth: .infinity, alignment: .leading)

                            WxSegmentedPicker(
                                options: [
                                    WxSegmentOption(value: 2, label: "2 秒"),
                                    WxSegmentOption(value: 5, label: "5 秒"),
                                    WxSegmentOption(value: 10, label: "10 秒"),
                                ],
                                selection: Binding(
                                    get: { manager.config.flushIntervalSeconds },
                                    set: { newValue in
                                        guard newValue != manager.config.flushIntervalSeconds else { return }
                                        manager.updateFlushIntervalSeconds(newValue)
                                        flashSaved(.mem)
                                    }
                                ),
                                accessibilityLabelText: "推送间隔"
                            )
                        }
                        .frame(minHeight: 50)
                        .disabled(!memEnabled)
                        .opacity(memEnabled ? 1.0 : 0.4)
                    }
                }

                Text(
                    memEnabled
                        ? "内存到达上限、离线时遇到撤回，或退出 App 时，也会立即写入硬盘。"
                        : "关闭纯内存模式后，新采集的消息会立即写入硬盘队列，内存上限等参数不生效。"
                )
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.top, 8)
                    .padding(.horizontal, 4)
            }
        }
        .padding(.top, 4)
        .padding(.horizontal, 32)
        .padding(.bottom, 28)
    }

    // MARK: - Tab 3: Data Source

    private var sourceTabContent: some View {
        let labelWidth: CGFloat = 132

        return VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("本机微信", showSaved: savedBadgeGroup == .src)

                WxGroupBox {
                    VStack(spacing: 0) {
                        // Row 1: WeChat Account
                        HStack(spacing: 12) {
                            Text("微信账号")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(width: labelWidth, alignment: .leading)

                            Text(Format.wechatContainerDisplayPath(manager.config.wechatDir))
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(DS.secondaryLabel)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(maxWidth: .infinity, alignment: .leading)

                            accountPopupMenu
                        }
                        .frame(minHeight: 50)

                        WxDivider()

                        // Row 2: Keychain Account
                        HStack(spacing: 12) {
                            Text("密钥钥匙串账户")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(width: labelWidth, alignment: .leading)

                            WxTextField(
                                placeholder: "personal",
                                text: $draftKeychainAccount,
                                onSubmit: { commitKeychainAccount() },
                                onFocusChange: { focused in
                                    if !focused {
                                        commitKeychainAccount()
                                    }
                                }
                            )
                        }
                        .frame(minHeight: 50)

                        WxDivider()

                        // Row 3: Full Disk Access
                        HStack(spacing: 12) {
                            Text("完全磁盘访问")
                                .font(.system(size: 13))
                                .foregroundStyle(.primary)
                                .frame(width: labelWidth, alignment: .leading)

                            HStack(spacing: 7) {
                                WxCheckDot(state: manager.hasFullDiskAccess ? .ok : .bad, size: 18)
                                Text(manager.hasFullDiskAccess ? "已授权，仅读取" : "未授权")
                                    .font(.system(size: 13))
                                    .foregroundStyle(manager.hasFullDiskAccess ? Color.primary : DS.redText)
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)

                            Button("打开系统设置…") {
                                manager.openFullDiskAccessSettings()
                            }
                            .buttonStyle(WxCapsuleButtonStyle(prominent: false, small: true))
                        }
                        .frame(minHeight: 50)
                    }
                }
            }

            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("硬盘队列", showSaved: savedBadgeGroup == .spool)

                WxGroupBox {
                    HStack(spacing: 12) {
                        Text("暂存目录")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .frame(width: labelWidth, alignment: .leading)

                        Text(Format.abbreviateHomePath(manager.config.spoolDir))
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(DS.secondaryLabel)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        spoolPopupMenu
                    }
                    .frame(minHeight: 50)
                }
            }
        }
        .padding(.top, 4)
        .padding(.horizontal, 32)
        .padding(.bottom, 28)
    }

    private var accountPopupMenu: some View {
        let currentWxid = manager.config.wxid.isEmpty ? "选择账号" : manager.config.wxid
        let accounts: [DiscoveredWeChatAccount] = {
            var list = manager.discoveredAccounts
            if !manager.config.wxid.isEmpty && !list.contains(where: { $0.wxid == manager.config.wxid }) {
                list.insert(DiscoveredWeChatAccount(dir: manager.config.wechatDir, wxid: manager.config.wxid), at: 0)
            }
            return list
        }()

        return Menu {
            ForEach(accounts) { acct in
                Button {
                    guard acct.dir != manager.config.wechatDir || acct.wxid != manager.config.wxid else { return }
                    manager.selectWeChatAccount(dir: acct.dir, wxid: acct.wxid)
                    flashSaved(.src)
                } label: {
                    if acct.wxid == manager.config.wxid {
                        Label(acct.wxid, systemImage: "checkmark")
                    } else {
                        Text(acct.wxid)
                    }
                }
            }
            if !accounts.isEmpty {
                Divider()
            }
            Button("选择文件夹…") {
                chooseWeChatDirectory()
            }
        } label: {
            PopupCapsuleLabel(title: currentWxid, monospaced: !manager.config.wxid.isEmpty)
        }
        .menuStyle(.button)
        .buttonStyle(PopupCapsuleButtonStyle())
        .menuIndicator(.hidden)
        .fixedSize()
        .accessibilityLabel("微信账号：\(currentWxid)")
    }

    private var spoolPopupMenu: some View {
        let currentLabel = manager.config.spoolDisplayName
        let defaultPath = AppConfig.defaultSpoolDirPath
        let docsPath = AppConfig.documentsSpoolDirPath

        return Menu {
            Button {
                guard defaultPath != manager.config.spoolDir else { return }
                manager.updateSpoolDir(defaultPath)
                flashSaved(.spool)
            } label: {
                if currentLabel == "默认位置" {
                    Label("默认位置", systemImage: "checkmark")
                } else {
                    Text("默认位置")
                }
            }

            Button {
                guard docsPath != manager.config.spoolDir else { return }
                manager.updateSpoolDir(docsPath)
                flashSaved(.spool)
            } label: {
                if currentLabel == "文稿 / WxDbSync" {
                    Label("文稿 / WxDbSync", systemImage: "checkmark")
                } else {
                    Text("文稿 / WxDbSync")
                }
            }

            Divider()

            Button("选择文件夹…") {
                chooseSpoolDirectory()
            }
        } label: {
            PopupCapsuleLabel(title: currentLabel, monospaced: false)
        }
        .menuStyle(.button)
        .buttonStyle(PopupCapsuleButtonStyle())
        .menuIndicator(.hidden)
        .fixedSize()
        .accessibilityLabel("暂存目录：\(currentLabel)")
    }

    // MARK: - Helpers

    private func sectionHeader(_ title: String, showSaved: Bool) -> some View {
        HStack {
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.primary)
            Spacer()
            if showSaved {
                HStack(spacing: 4) {
                    Image(systemName: "checkmark")
                        .font(.system(size: 11, weight: .bold))
                    Text("已生效")
                        .font(.system(size: 12, weight: .semibold))
                }
                .foregroundStyle(DS.greenText)
                .transition(.opacity)
            }
        }
        .frame(height: 18)
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.16), value: showSaved)
        .padding(.horizontal, 4)
        .padding(.bottom, 8)
    }

    private func flashSaved(_ group: SavedGroup) {
        savedBadgeGroup = group
        savedBadgeTask?.cancel()
        savedBadgeTask = Task {
            try? await Task.sleep(for: .seconds(1.8))
            guard !Task.isCancelled else { return }
            savedBadgeGroup = nil
        }
    }

    private func commitKeychainAccount() {
        let trimmed = draftKeychainAccount.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            draftKeychainAccount = manager.config.account
            return
        }
        guard trimmed != manager.config.account else {
            draftKeychainAccount = trimmed
            return
        }
        manager.updateKeychainAccount(trimmed)
        draftKeychainAccount = trimmed
        flashSaved(.src)
    }

    private func chooseWeChatDirectory() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = "选择本地微信账号目录（通常以 wxid_ 开头）"
        if !manager.config.wechatDir.isEmpty {
            panel.directoryURL = URL(fileURLWithPath: manager.config.wechatDir, isDirectory: true)
        }
        if panel.runModal() == .OK, let url = panel.url {
            let inferred = AppConfig.inferWxid(from: url.path) ?? url.lastPathComponent
            guard url.path != manager.config.wechatDir || inferred != manager.config.wxid else { return }
            manager.selectWeChatAccount(dir: url.path, wxid: inferred)
            flashSaved(.src)
        }
    }

    private func chooseSpoolDirectory() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.canCreateDirectories = true
        panel.message = "选择硬盘队列暂存目录"
        if !manager.config.spoolDir.isEmpty {
            panel.directoryURL = URL(fileURLWithPath: manager.config.spoolDir, isDirectory: true)
        }
        if panel.runModal() == .OK, let url = panel.url {
            guard url.path != manager.config.spoolDir else { return }
            manager.updateSpoolDir(url.path)
            flashSaved(.spool)
        }
    }
}

private struct PopupCapsuleLabel: View {
    let title: String
    let monospaced: Bool

    var body: some View {
        HStack(spacing: 4) {
            Text(title)
                .font(monospaced ? .system(size: 12, design: .monospaced) : .system(size: 12, weight: .medium))
                .foregroundStyle(.primary)
            Image(systemName: "chevron.up.chevron.down")
                .font(.system(size: 10, weight: .semibold))
                .foregroundStyle(DS.secondaryLabel)
        }
    }
}

private struct PopupCapsuleButtonStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.colorSchemeContrast) private var contrast
    @State private var isHovered = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .padding(.leading, 12)
            .padding(.trailing, 8)
            .frame(height: 26)
            .opacity(isEnabled ? 1.0 : 0.42)
            .background(
                Capsule()
                    .fill(DS.buttonFill)
                    .overlay {
                        if configuration.isPressed {
                            Capsule().fill(DS.pressedOverlay)
                        } else if isHovered && isEnabled {
                            Capsule().fill(DS.hoverOverlay)
                        }
                    }
            )
            .overlay {
                if contrast == .increased {
                    Capsule().strokeBorder(DS.fieldBorder, lineWidth: 1)
                }
            }
            .contentShape(Capsule())
            .onHover { isHovered = $0 }
    }
}
