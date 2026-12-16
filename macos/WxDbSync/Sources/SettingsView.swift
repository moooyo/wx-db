import AppKit
import SwiftUI

/// Native macOS `Settings` scene content with toolbar Liquid Glass tab switcher (`服务器` / `同步` / `数据源`),
/// dynamic per-tab height, solid grouped sections, and sticky Save & Apply footer bar.
struct SettingsWindowView: View {
    @Bindable var manager: SyncManager

    @State private var draftConfig: AppConfig = AppConfig.defaultConfig()
    @State private var draftToken: String = ""
    @State private var draftLoginItem: Bool = false
    @State private var initializedDraft: Bool = false

    @State private var revealToken: Bool = false
    @State private var testResult: ConnectionTestResult?
    @State private var isTestingDraft: Bool = false
    @State private var isSaving: Bool = false
    @State private var savedBanner: Bool = false

    var body: some View {
        TabView(selection: $manager.selectedSettingsTab) {
            Tab(SettingsTab.server.rawValue, systemImage: SettingsTab.server.icon, value: SettingsTab.server) {
                tabShell {
                    serverTabContent
                }
            }

            Tab(SettingsTab.sync.rawValue, systemImage: SettingsTab.sync.icon, value: SettingsTab.sync) {
                tabShell {
                    syncTabContent
                }
            }

            Tab(SettingsTab.source.rawValue, systemImage: SettingsTab.source.icon, value: SettingsTab.source) {
                tabShell {
                    sourceTabContent
                }
            }
        }
        .frame(width: 720)
        .background(DS.settingsBackground)
        .onAppear {
            syncDraftFromManager()
            seedInitialTestResultIfNeeded()
        }
        .onChange(of: draftConfig) { _, _ in
            if isDirty { savedBanner = false }
        }
        .onChange(of: draftToken) { _, _ in
            if isDirty { savedBanner = false }
        }
        .onChange(of: draftLoginItem) { _, _ in
            if isDirty { savedBanner = false }
        }
    }

    private func tabShell<Content: View>(@ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 18) {
                content()
            }
            .padding(.horizontal, 32)
            .padding(.top, 12)
            .padding(.bottom, 22)

            Spacer(minLength: 0)

            footerActionBar
        }
        .frame(width: 720)
        .frame(maxHeight: .infinity, alignment: .top)
        .background(DS.settingsBackground)
    }

    // MARK: - Tab 1: Server

    private var serverTabContent: some View {
        let hasTokenError = (testResult?.succeeded == false && (testResult?.httpStatus == 401 || testResult?.httpStatus == 503))
            || (testResult == nil && manager.appHealth.isAuthError)

        return VStack(alignment: .leading, spacing: 18) {
            SettingsGroup(
                title: "归档服务器",
                footer: "专用 Token 只能写入同步数据和查看汇总，无法读取聊天内容；保存在 macOS 钥匙串。"
            ) {
                HStack(spacing: 12) {
                    Text("服务器地址")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                    Spacer()
                    TextField("https://archive.example.com", text: $draftConfig.apiBaseURL)
                        .textFieldStyle(.plain)
                        .font(.system(size: 13))
                        .padding(.horizontal, 10)
                        .frame(width: 360, height: 30)
                        .background(DS.fieldBackground, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(DS.cardBorder, lineWidth: 1)
                        )
                }
                .frame(height: 52)

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("Sync Token")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                    Spacer()
                    TokenInputField(
                        token: $draftToken,
                        reveal: $revealToken,
                        isError: hasTokenError,
                        width: 360,
                        height: 30
                    )
                }
                .frame(height: 52)
            }

            SettingsGroup(title: "连接测试") {
                HStack(spacing: 14) {
                    Button {
                        runDraftConnectionTest()
                    } label: {
                        HStack(spacing: 6) {
                            if isTestingDraft {
                                ProgressView().controlSize(.mini)
                            }
                            Text(isTestingDraft ? "测试中…" : "测试连接")
                                .font(.system(size: 13, weight: .medium))
                        }
                        .padding(.horizontal, 4)
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.regular)
                    .disabled(isTestingDraft)

                    if let res = testResult {
                        ResultCircleBadge(success: res.succeeded, size: 20)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(res.title)
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(res.succeeded ? DS.greenText : DS.redText)
                            Text(res.subtitle)
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                                .lineLimit(2)
                        }
                    } else {
                        Text("点击测试服务器连通性与 Token 权限")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.vertical, 14)
            }
        }
    }

    // MARK: - Tab 2: Sync

    private var syncTabContent: some View {
        VStack(alignment: .leading, spacing: 18) {
            SettingsGroup(title: "启动") {
                SettingsToggleRow(
                    title: "开机自启",
                    subtitle: "登录 macOS 时在菜单栏静默启动",
                    isOn: $draftLoginItem
                )
            }

            SettingsGroup(title: "定期兜底同步") {
                SettingsToggleRow(
                    title: "启用",
                    subtitle: "按周期增量补同步；App 启动与 Mac 唤醒后也会自动触发",
                    isOn: $draftConfig.autoSyncEnabled
                )

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("同步间隔")
                        .font(.system(size: 13))
                        .foregroundStyle(draftConfig.autoSyncEnabled ? DS.label : DS.secondaryLabel)
                    Spacer()
                    PillSegmentedControl(
                        selection: $draftConfig.syncIntervalSeconds,
                        options: [
                            .init(value: 180, label: "3 分钟"),
                            .init(value: 600, label: "10 分钟"),
                            .init(value: 1800, label: "30 分钟"),
                            .init(value: 3600, label: "60 分钟"),
                        ],
                        height: 26,
                        isDisabled: !draftConfig.autoSyncEnabled
                    )
                }
                .frame(height: 50)
            }

            SettingsGroup(
                title: "纯内存实时采集",
                footer: "仅在断网超时、内存到达上限、离线遇撤回或退出时，才写入本机硬盘队列。"
            ) {
                SettingsToggleRow(
                    title: "启用",
                    subtitle: "监听微信数据库变化，秒级推送并在撤回前留存",
                    isOn: $draftConfig.realtimeEnabled
                )

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("内存缓冲上限")
                        .font(.system(size: 13))
                        .foregroundStyle(draftConfig.realtimeEnabled ? DS.label : DS.secondaryLabel)
                    Spacer()
                    PillSegmentedControl(
                        selection: $draftConfig.maxMemorySpoolMiB,
                        options: [
                            .init(value: 32, label: "32 MiB"),
                            .init(value: 64, label: "64 MiB"),
                            .init(value: 128, label: "128 MiB"),
                            .init(value: 256, label: "256 MiB"),
                        ],
                        height: 26,
                        isDisabled: !draftConfig.realtimeEnabled
                    )
                }
                .frame(height: 50)

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("断网溢写落盘阈值")
                        .font(.system(size: 13))
                        .foregroundStyle(draftConfig.realtimeEnabled ? DS.label : DS.secondaryLabel)
                    Spacer()
                    PillSegmentedControl(
                        selection: $draftConfig.spillAfterSeconds,
                        options: [
                            .init(value: 30, label: "30 秒"),
                            .init(value: 60, label: "60 秒"),
                            .init(value: 300, label: "5 分钟"),
                        ],
                        height: 26,
                        isDisabled: !draftConfig.realtimeEnabled
                    )
                }
                .frame(height: 50)

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("正常攒批推送间隔")
                        .font(.system(size: 13))
                        .foregroundStyle(draftConfig.realtimeEnabled ? DS.label : DS.secondaryLabel)
                    Spacer()
                    PillSegmentedControl(
                        selection: $draftConfig.flushIntervalSeconds,
                        options: [
                            .init(value: 2, label: "2 秒"),
                            .init(value: 5, label: "5 秒"),
                            .init(value: 10, label: "10 秒"),
                        ],
                        height: 26,
                        isDisabled: !draftConfig.realtimeEnabled
                    )
                }
                .frame(height: 50)
            }
        }
    }

    // MARK: - Tab 3: Data Source

    private var sourceTabContent: some View {
        let inferredWxid = AppConfig.inferWxid(from: draftConfig.wechatDir)
        let isAutoDetected = inferredWxid != nil && inferredWxid == draftConfig.wxid

        return VStack(alignment: .leading, spacing: 18) {
            SettingsGroup(title: "本地微信") {
                HStack(spacing: 12) {
                    Text("微信账号目录")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .frame(width: 150, alignment: .leading)

                    Text(draftConfig.wechatDir.isEmpty ? "未选择目录" : Format.abbreviateHomePath(draftConfig.wechatDir))
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(DS.secondaryLabel)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: .infinity, alignment: .leading)

                    Button("选择…") {
                        chooseWeChatDirectory()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
                .frame(height: 52)

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("WXID")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .frame(width: 150, alignment: .leading)

                    if isAutoDetected {
                        Text(draftConfig.wxid)
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(DS.label)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text("自动识别")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(DS.greenText)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 3)
                            .background(DS.greenTint, in: Capsule())
                    } else {
                        TextField("wxid_...", text: $draftConfig.wxid)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12, design: .monospaced))
                            .padding(.horizontal, 10)
                            .frame(height: 30)
                            .background(DS.fieldBackground, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                    .strokeBorder(DS.cardBorder, lineWidth: 1)
                            )
                    }
                }
                .frame(height: 52)

                Divider().overlay(DS.separator)

                HStack(spacing: 12) {
                    Text("解密钥匙串账户名")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .frame(width: 150, alignment: .leading)

                    TextField("personal", text: $draftConfig.account)
                        .textFieldStyle(.plain)
                        .font(.system(size: 13))
                        .padding(.horizontal, 10)
                        .frame(height: 30)
                        .background(DS.fieldBackground, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(DS.cardBorder, lineWidth: 1)
                        )
                }
                .frame(height: 52)
            }

            SettingsGroup(title: "本机暂存") {
                HStack(spacing: 12) {
                    Text("Spool 暂存目录")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .frame(width: 150, alignment: .leading)

                    Text(Format.abbreviateHomePath(draftConfig.spoolDir))
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(DS.secondaryLabel)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: .infinity, alignment: .leading)

                    Button("在访达中显示") {
                        manager.revealSpoolInFinder()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
                .frame(height: 52)
            }

            SettingsGroup(title: "权限") {
                HStack(spacing: 12) {
                    Text("完全磁盘访问权限")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.label)
                        .frame(width: 150, alignment: .leading)

                    HStack(spacing: 6) {
                        ResultCircleBadge(success: manager.hasFullDiskAccess, size: 18)
                        Text(manager.hasFullDiskAccess ? "已授权 · 只读访问" : "未授权")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(manager.hasFullDiskAccess ? DS.greenText : DS.redText)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    Button("打开系统设置…") {
                        manager.openFullDiskAccessSettings()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
                .frame(height: 52)
            }
        }
    }

    // MARK: - Sticky Bottom Action Bar

    private var footerActionBar: some View {
        VStack(spacing: 0) {
            Divider().overlay(DS.separator)
            HStack(spacing: 10) {
                Circle()
                    .fill(footerDotColor)
                    .frame(width: 8, height: 8)

                Text(footerStatusText)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .lineLimit(1)

                Spacer()

                Button("还原") {
                    syncDraftFromManager()
                    savedBanner = false
                }
                .buttonStyle(.bordered)
                .buttonBorderShape(.capsule)
                .controlSize(.regular)
                .disabled(!isDirty || isSaving)

                Button {
                    saveAndApply()
                } label: {
                    Text(isSaving ? "保存中…" : "保存并应用")
                        .font(.system(size: 13, weight: .semibold))
                        .padding(.horizontal, 4)
                }
                .buttonStyle(.glassProminent)
                .buttonBorderShape(.capsule)
                .tint(DS.action)
                .controlSize(.regular)
                .disabled(!isDirty || isSaving)
            }
            .padding(.vertical, 14)
            .padding(.horizontal, 24)
        }
    }

    // MARK: - Dirty Change Tracking & Actions

    private var pendingChanges: [String] {
        var changes: [String] = []
        if draftConfig.apiBaseURL != manager.config.apiBaseURL {
            changes.append("服务器地址")
        }
        if draftToken != manager.apiToken {
            changes.append("Sync Token")
        }
        if draftLoginItem != manager.loginItemEnabled {
            changes.append("开机自启 \(manager.loginItemEnabled ? "开" : "关") → \(draftLoginItem ? "开" : "关")")
        }
        if draftConfig.autoSyncEnabled != manager.config.autoSyncEnabled {
            changes.append("定期兜底同步 \(manager.config.autoSyncEnabled ? "开" : "关") → \(draftConfig.autoSyncEnabled ? "开" : "关")")
        }
        if draftConfig.syncIntervalSeconds != manager.config.syncIntervalSeconds {
            changes.append("同步间隔 \(Format.intervalLabel(manager.config.syncIntervalSeconds)) → \(Format.intervalLabel(draftConfig.syncIntervalSeconds))")
        }
        if draftConfig.realtimeEnabled != manager.config.realtimeEnabled {
            changes.append("纯内存实时采集 \(manager.config.realtimeEnabled ? "开" : "关") → \(draftConfig.realtimeEnabled ? "开" : "关")")
        }
        if draftConfig.maxMemorySpoolMiB != manager.config.maxMemorySpoolMiB {
            changes.append("内存缓冲上限 \(manager.config.maxMemorySpoolMiB) MiB → \(draftConfig.maxMemorySpoolMiB) MiB")
        }
        if draftConfig.spillAfterSeconds != manager.config.spillAfterSeconds {
            changes.append("断网溢写落盘阈值 \(Format.intervalLabel(manager.config.spillAfterSeconds)) → \(Format.intervalLabel(draftConfig.spillAfterSeconds))")
        }
        if draftConfig.flushIntervalSeconds != manager.config.flushIntervalSeconds {
            changes.append("正常攒批推送间隔 \(Format.intervalLabel(manager.config.flushIntervalSeconds)) → \(Format.intervalLabel(draftConfig.flushIntervalSeconds))")
        }
        if draftConfig.wechatDir != manager.config.wechatDir {
            changes.append("微信账号目录")
        }
        if draftConfig.wxid != manager.config.wxid {
            changes.append("WXID")
        }
        if draftConfig.account != manager.config.account {
            changes.append("解密钥匙串账户名")
        }
        if draftConfig.spoolDir != manager.config.spoolDir {
            changes.append("Spool 暂存目录")
        }
        return changes
    }

    private var isDirty: Bool {
        initializedDraft && !pendingChanges.isEmpty
    }

    private var footerDotColor: Color {
        if isDirty { return DS.orange }
        if savedBanner { return DS.green }
        return DS.green
    }

    private var footerStatusText: String {
        if isDirty {
            let list = pendingChanges
            if list.count == 1, let first = list.first {
                return "1 项更改未保存：\(first)"
            }
            return "\(list.count) 项更改未保存：\(list.prefix(2).joined(separator: "、"))"
        }
        if savedBanner {
            return "已保存并应用 · 连接与监听状态已刷新"
        }
        return "当前配置已生效"
    }

    private func syncDraftFromManager() {
        draftConfig = manager.config
        draftToken = manager.apiToken
        draftLoginItem = manager.loginItemEnabled
        initializedDraft = true
    }

    private func seedInitialTestResultIfNeeded() {
        guard testResult == nil else { return }
        if let err = manager.remoteError {
            let ts = Format.hms(manager.lastRemoteErrorDate ?? Date())
            if manager.remoteHTTPStatus == 401 {
                testResult = ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 401,
                    latencyMs: manager.remoteLatencyMs,
                    title: "401 · Token 无效或已吊销",
                    subtitle: "服务端拒绝了这个 Token，请在服务端重新生成后粘贴 · \(ts)",
                    testedAt: manager.lastRemoteErrorDate ?? Date(),
                    remoteStatus: nil
                )
            } else if manager.remoteHTTPStatus == 503 {
                testResult = ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 503,
                    latencyMs: manager.remoteLatencyMs,
                    title: "503 · 服务端未开启同步接口",
                    subtitle: "请在服务端环境变量中配置 WX_DB_SYNC_TOKEN 后重试 · \(ts)",
                    testedAt: manager.lastRemoteErrorDate ?? Date(),
                    remoteStatus: nil
                )
            } else {
                testResult = ConnectionTestResult(
                    succeeded: false,
                    httpStatus: manager.remoteHTTPStatus,
                    latencyMs: manager.remoteLatencyMs,
                    title: err,
                    subtitle: "请检查网络或服务器地址 · \(ts)",
                    testedAt: manager.lastRemoteErrorDate ?? Date(),
                    remoteStatus: nil
                )
            }
        } else if let ms = manager.remoteLatencyMs, let st = manager.remoteStatus {
            let ts = Format.hms(manager.lastRemoteRefreshDate ?? Date())
            testResult = ConnectionTestResult(
                succeeded: true,
                httpStatus: 200,
                latencyMs: ms,
                title: "连接成功 · \(ms) ms",
                subtitle: "服务端同步接口已开启 · \(ts) 测试",
                testedAt: manager.lastRemoteRefreshDate ?? Date(),
                remoteStatus: st
            )
        }
    }

    private func runDraftConnectionTest() {
        guard !isTestingDraft else { return }
        isTestingDraft = true
        let url = draftConfig.apiBaseURL
        let tok = draftToken
        Task {
            let res = await manager.testConnection(baseURL: url, token: tok)
            testResult = res
            isTestingDraft = false
        }
    }

    private func saveAndApply() {
        guard isDirty, !isSaving else { return }
        isSaving = true
        let cfg = draftConfig
        let tok = draftToken
        let login = draftLoginItem
        Task {
            await manager.applyConfiguration(newConfig: cfg, newToken: tok, loginItem: login)
            syncDraftFromManager()
            testResult = nil
            seedInitialTestResultIfNeeded()
            isSaving = false
            savedBanner = true
        }
    }

    private func chooseWeChatDirectory() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.message = "选择本地微信账号目录（通常以 wxid_ 开头）"
        if !draftConfig.wechatDir.isEmpty {
            panel.directoryURL = URL(fileURLWithPath: draftConfig.wechatDir, isDirectory: true)
        }
        if panel.runModal() == .OK, let url = panel.url {
            draftConfig.wechatDir = url.path
            if let inferred = AppConfig.inferWxid(from: url.path) {
                draftConfig.wxid = inferred
            }
        }
    }
}

// MARK: - Shared Settings Group & Input Controls

struct SettingsGroup<Content: View>: View {
    let title: String
    var footer: String? = nil
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(DS.label)
                .padding(.horizontal, 4)

            VStack(alignment: .leading, spacing: 0) {
                content()
            }
            .padding(.horizontal, 16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(DS.card, in: RoundedRectangle(cornerRadius: DS.settingsGroupRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: DS.settingsGroupRadius, style: .continuous)
                    .strokeBorder(DS.cardBorder, lineWidth: 1)
            )

            if let footer {
                Text(footer)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.horizontal, 4)
            }
        }
    }
}

private struct SettingsToggleRow: View {
    let title: String
    let subtitle: String
    @Binding var isOn: Bool

    var body: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(DS.label)
                Text(subtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(DS.secondaryLabel)
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            Toggle(title, isOn: $isOn)
                .toggleStyle(.switch)
                .labelsHidden()
        }
        .frame(height: 50)
    }
}

struct TokenInputField: View {
    @Binding var token: String
    @Binding var reveal: Bool
    var isError: Bool = false
    var width: CGFloat? = nil
    var height: CGFloat = 30

    var body: some View {
        HStack(spacing: 4) {
            Group {
                if reveal {
                    TextField("输入 Sync Token", text: $token)
                        .font(.system(size: 13, design: .monospaced))
                } else {
                    SecureField("输入 Sync Token", text: $token)
                        .font(.system(size: 13))
                }
            }
            .textFieldStyle(.plain)

            Button {
                reveal.toggle()
            } label: {
                Image(systemName: reveal ? "eye.slash" : "eye")
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .frame(width: 26, height: 22)
            }
            .buttonStyle(.plain)
            .help(reveal ? "隐藏 Token" : "显示 Token 明文")
            .accessibilityLabel(reveal ? "隐藏 Token" : "显示 Token 明文")
        }
        .padding(.leading, 10)
        .padding(.trailing, 4)
        .frame(width: width, height: height)
        .background(DS.fieldBackground, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(isError ? DS.red : DS.cardBorder, lineWidth: 1)
        )
    }
}
