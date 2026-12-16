import AppKit
import SwiftUI

/// Native macOS 26 / 27 `Settings` scene content:
/// - Toolbar Liquid Glass tab switcher via `TabView` inside `Settings`
/// - Native `Form` + `.formStyle(.grouped)` + `LabeledContent` + native `.segmented` `Picker`
/// - Soft scroll edge transition into sticky bottom Liquid Glass action bar (`GlassEffectContainer`)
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
                settingsPane(idealFormHeight: 280) {
                    serverFormSections
                }
            }

            Tab(SettingsTab.sync.rawValue, systemImage: SettingsTab.sync.icon, value: SettingsTab.sync) {
                settingsPane(idealFormHeight: 540) {
                    syncFormSections
                }
            }

            Tab(SettingsTab.source.rawValue, systemImage: SettingsTab.source.icon, value: SettingsTab.source) {
                settingsPane(idealFormHeight: 380) {
                    sourceFormSections
                }
            }
        }
        .frame(width: 720)
        .windowMinimizeBehavior(.disabled)
        .windowResizeBehavior(.disabled)
        .windowFullScreenBehavior(.disabled)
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

    private func settingsPane<Sections: View>(
        idealFormHeight: CGFloat,
        @ViewBuilder sections: () -> Sections
    ) -> some View {
        VStack(spacing: 0) {
            Form {
                sections()
            }
            .formStyle(.grouped)
            .scrollEdgeEffectStyle(.soft, for: .bottom)
            .frame(height: idealFormHeight)

            footerActionBar
        }
        .frame(width: 720)
    }

    // MARK: - Tab 1: Server

    @ViewBuilder
    private var serverFormSections: some View {
        let hasTokenError = (testResult?.succeeded == false && (testResult?.httpStatus == 401 || testResult?.httpStatus == 503))
            || (testResult == nil && manager.appHealth.isAuthError)

        Section {
            LabeledContent("服务器地址") {
                TextField("", text: $draftConfig.apiBaseURL, prompt: Text(verbatim: "https://archive.example.com"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 360)
            }

            LabeledContent("Sync Token") {
                TokenInputField(
                    token: $draftToken,
                    reveal: $revealToken,
                    isError: hasTokenError,
                    width: 360
                )
            }
        } header: {
            Text("归档服务器")
        } footer: {
            Text("专用 Token 只能写入同步数据和查看汇总，无法读取聊天内容；保存在 macOS 钥匙串。")
        }

        Section("连接测试") {
            HStack(spacing: 14) {
                Button {
                    runDraftConnectionTest()
                } label: {
                    HStack(spacing: 6) {
                        if isTestingDraft {
                            ProgressView().controlSize(.mini)
                        }
                        Text(isTestingDraft ? "测试中…" : "测试连接")
                    }
                    .padding(.horizontal, 4)
                }
                .buttonStyle(.bordered)
                .buttonBorderShape(.capsule)
                .disabled(isTestingDraft)

                if let res = testResult {
                    ResultCircleBadge(success: res.succeeded, size: 20)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(res.title)
                            .font(.headline)
                            .foregroundStyle(res.succeeded ? DS.greenText : DS.redText)
                        Text(res.subtitle)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                    }
                } else {
                    Text("点击测试服务器连通性与 Token 权限")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }

                Spacer(minLength: 0)
            }
            .padding(.vertical, 2)
        }
    }

    // MARK: - Tab 2: Sync

    @ViewBuilder
    private var syncFormSections: some View {
        Section("启动") {
            Toggle(isOn: $draftLoginItem) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("开机自启")
                    Text("登录 macOS 时在菜单栏静默启动")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }
        }

        Section("定期兜底同步") {
            Toggle(isOn: $draftConfig.autoSyncEnabled) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("启用")
                    Text("按周期增量补同步；App 启动与 Mac 唤醒后也会自动触发")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }

            LabeledContent("同步间隔") {
                Picker("同步间隔", selection: $draftConfig.syncIntervalSeconds) {
                    Text("3 分钟").tag(180)
                    Text("10 分钟").tag(600)
                    Text("30 分钟").tag(1800)
                    Text("60 分钟").tag(3600)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
            .disabled(!draftConfig.autoSyncEnabled)
        }

        Section {
            Toggle(isOn: $draftConfig.realtimeEnabled) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("启用")
                    Text("监听微信数据库变化，秒级推送并在撤回前留存")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }

            LabeledContent("内存缓冲上限") {
                Picker("内存缓冲上限", selection: $draftConfig.maxMemorySpoolMiB) {
                    Text("32 MiB").tag(32)
                    Text("64 MiB").tag(64)
                    Text("128 MiB").tag(128)
                    Text("256 MiB").tag(256)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
            .disabled(!draftConfig.realtimeEnabled)

            LabeledContent("断网溢写落盘阈值") {
                Picker("断网溢写落盘阈值", selection: $draftConfig.spillAfterSeconds) {
                    Text("30 秒").tag(30)
                    Text("60 秒").tag(60)
                    Text("5 分钟").tag(300)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
            .disabled(!draftConfig.realtimeEnabled)

            LabeledContent("正常攒批推送间隔") {
                Picker("正常攒批推送间隔", selection: $draftConfig.flushIntervalSeconds) {
                    Text("2 秒").tag(2)
                    Text("5 秒").tag(5)
                    Text("10 秒").tag(10)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
            .disabled(!draftConfig.realtimeEnabled)
        } header: {
            Text("纯内存实时采集")
        } footer: {
            Text("仅在断网超时、内存到达上限、离线遇撤回或退出时，才写入本机硬盘队列。")
        }
    }

    // MARK: - Tab 3: Data Source

    @ViewBuilder
    private var sourceFormSections: some View {
        let inferredWxid = AppConfig.inferWxid(from: draftConfig.wechatDir)
        let isAutoDetected = inferredWxid != nil && inferredWxid == draftConfig.wxid

        Section("本地微信") {
            LabeledContent("微信账号目录") {
                HStack(spacing: 12) {
                    Text(draftConfig.wechatDir.isEmpty ? "未选择目录" : Format.abbreviateHomePath(draftConfig.wechatDir))
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: 340, alignment: .trailing)

                    Button("选择…") {
                        chooseWeChatDirectory()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
            }

            LabeledContent("WXID") {
                if isAutoDetected {
                    HStack(spacing: 10) {
                        Text(draftConfig.wxid)
                            .font(.callout.monospaced())
                            .foregroundStyle(.primary)

                        Text("自动识别")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(DS.greenText)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 3)
                            .background(DS.greenTint, in: Capsule())
                    }
                } else {
                    TextField("", text: $draftConfig.wxid, prompt: Text(verbatim: "wxid_..."))
                        .labelsHidden()
                        .textFieldStyle(.roundedBorder)
                        .font(.callout.monospaced())
                        .frame(width: 260)
                }
            }

            LabeledContent("解密钥匙串账户名") {
                TextField("", text: $draftConfig.account, prompt: Text(verbatim: "personal"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 260)
            }
        }

        Section("本机暂存") {
            LabeledContent("Spool 暂存目录") {
                HStack(spacing: 12) {
                    Text(Format.abbreviateHomePath(draftConfig.spoolDir))
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .frame(maxWidth: 320, alignment: .trailing)

                    Button("在访达中显示") {
                        manager.revealSpoolInFinder()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
            }
        }

        Section("权限") {
            LabeledContent("完全磁盘访问权限") {
                HStack(spacing: 12) {
                    HStack(spacing: 6) {
                        ResultCircleBadge(success: manager.hasFullDiskAccess, size: 18)
                        Text(manager.hasFullDiskAccess ? "已授权 · 只读访问" : "未授权")
                            .font(.body.weight(.semibold))
                            .foregroundStyle(manager.hasFullDiskAccess ? DS.greenText : DS.redText)
                    }

                    Button("打开系统设置…") {
                        manager.openFullDiskAccessSettings()
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                }
            }
        }
    }

    // MARK: - Sticky Bottom Action Bar (Liquid Glass Control Cluster)

    private var footerActionBar: some View {
        VStack(spacing: 0) {
            Divider()
            HStack(spacing: 10) {
                Circle()
                    .fill(footerDotColor)
                    .frame(width: 8, height: 8)

                Text(footerStatusText)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)

                Spacer()

                GlassEffectContainer(spacing: 10) {
                    HStack(spacing: 10) {
                        Button("还原") {
                            syncDraftFromManager()
                            savedBanner = false
                        }
                        .buttonStyle(.glass)
                        .buttonBorderShape(.capsule)
                        .disabled(!isDirty || isSaving)

                        Button {
                            saveAndApply()
                        } label: {
                            Text(isSaving ? "保存中…" : "保存并应用")
                                .font(.body.weight(.semibold))
                                .padding(.horizontal, 4)
                        }
                        .buttonStyle(.glassProminent)
                        .buttonBorderShape(.capsule)
                        .tint(DS.action)
                        .disabled(!isDirty || isSaving)
                    }
                }
            }
            .padding(.vertical, 14)
            .padding(.horizontal, 24)
        }
        .background(DS.windowBackground)
    }

    // MARK: - Dirty Change Tracking & Actions

    private var draftDiff: SettingsDraftDiff {
        SettingsDraftDiff(
            savedConfig: manager.config,
            savedToken: manager.apiToken,
            savedLoginItem: manager.loginItemEnabled,
            draftConfig: draftConfig,
            draftToken: draftToken,
            draftLoginItem: draftLoginItem,
            initialized: initializedDraft,
            savedBanner: savedBanner
        )
    }

    private var isDirty: Bool {
        draftDiff.isDirty
    }

    private var footerDotColor: Color {
        draftDiff.isDirty ? DS.orange : DS.green
    }

    private var footerStatusText: String {
        draftDiff.footerStatusText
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

/// Native rounded-border token field with inline visibility toggle and semantic error outline.
struct TokenInputField: View {
    @Binding var token: String
    @Binding var reveal: Bool
    var isError: Bool = false
    var width: CGFloat? = nil

    var body: some View {
        HStack(spacing: 6) {
            Group {
                if reveal {
                    TextField("", text: $token, prompt: Text("输入 Sync Token"))
                        .font(.body.monospaced())
                } else {
                    SecureField("", text: $token, prompt: Text("输入 Sync Token"))
                }
            }
            .labelsHidden()
            .textFieldStyle(.roundedBorder)
            .overlay {
                if isError {
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .strokeBorder(DS.red, lineWidth: 1.5)
                        .allowsHitTesting(false)
                }
            }

            Button {
                reveal.toggle()
            } label: {
                Image(systemName: reveal ? "eye.slash" : "eye")
                    .font(.callout)
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help(reveal ? "隐藏 Token" : "显示 Token 明文")
            .accessibilityLabel(reveal ? "隐藏 Token" : "显示 Token 明文")
        }
        .frame(width: width)
    }
}

/// Pure, testable diff calculator for Settings draft dirty state and footer summary copy.
struct SettingsDraftDiff: Equatable, Sendable {
    let savedConfig: AppConfig
    let savedToken: String
    let savedLoginItem: Bool
    let draftConfig: AppConfig
    let draftToken: String
    let draftLoginItem: Bool
    let initialized: Bool
    let savedBanner: Bool

    var pendingChanges: [String] {
        var changes: [String] = []
        if draftConfig.apiBaseURL != savedConfig.apiBaseURL {
            changes.append("服务器地址")
        }
        if draftToken != savedToken {
            changes.append("Sync Token")
        }
        if draftLoginItem != savedLoginItem {
            changes.append("开机自启 \(savedLoginItem ? "开" : "关") → \(draftLoginItem ? "开" : "关")")
        }
        if draftConfig.autoSyncEnabled != savedConfig.autoSyncEnabled {
            changes.append("定期兜底同步 \(savedConfig.autoSyncEnabled ? "开" : "关") → \(draftConfig.autoSyncEnabled ? "开" : "关")")
        }
        if draftConfig.syncIntervalSeconds != savedConfig.syncIntervalSeconds {
            changes.append("同步间隔 \(Format.intervalLabel(savedConfig.syncIntervalSeconds)) → \(Format.intervalLabel(draftConfig.syncIntervalSeconds))")
        }
        if draftConfig.realtimeEnabled != savedConfig.realtimeEnabled {
            changes.append("纯内存实时采集 \(savedConfig.realtimeEnabled ? "开" : "关") → \(draftConfig.realtimeEnabled ? "开" : "关")")
        }
        if draftConfig.maxMemorySpoolMiB != savedConfig.maxMemorySpoolMiB {
            changes.append("内存缓冲上限 \(savedConfig.maxMemorySpoolMiB) MiB → \(draftConfig.maxMemorySpoolMiB) MiB")
        }
        if draftConfig.spillAfterSeconds != savedConfig.spillAfterSeconds {
            changes.append("断网溢写落盘阈值 \(Format.intervalLabel(savedConfig.spillAfterSeconds)) → \(Format.intervalLabel(draftConfig.spillAfterSeconds))")
        }
        if draftConfig.flushIntervalSeconds != savedConfig.flushIntervalSeconds {
            changes.append("正常攒批推送间隔 \(Format.intervalLabel(savedConfig.flushIntervalSeconds)) → \(Format.intervalLabel(draftConfig.flushIntervalSeconds))")
        }
        if draftConfig.wechatDir != savedConfig.wechatDir {
            changes.append("微信账号目录")
        }
        if draftConfig.wxid != savedConfig.wxid {
            changes.append("WXID")
        }
        if draftConfig.account != savedConfig.account {
            changes.append("解密钥匙串账户名")
        }
        if draftConfig.spoolDir != savedConfig.spoolDir {
            changes.append("Spool 暂存目录")
        }
        return changes
    }

    var isDirty: Bool {
        initialized && !pendingChanges.isEmpty
    }

    var footerStatusText: String {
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
}
