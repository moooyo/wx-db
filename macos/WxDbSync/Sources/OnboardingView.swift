import AppKit
import SwiftUI

/// First-run 3-step onboarding window (`760 × 566`, non-resizable, titlebar-only).
struct OnboardingWindowView: View {
    @Bindable var manager: SyncManager
    let onDismiss: () -> Void

    @State private var step: Int = 1
    @State private var serverURL: String = ""
    @State private var token: String = ""
    @State private var revealToken: Bool = false
    @State private var testResult: ConnectionTestResult?
    @State private var isTesting: Bool = false
    @State private var enableRealtime: Bool = true
    @State private var enableLoginItem: Bool = true
    @State private var isFinishing: Bool = false

    private let stepNames = ["磁盘权限", "归档服务器", "开始同步"]

    var body: some View {
        VStack(spacing: 0) {
            // Centered Brand Header
            VStack(spacing: 0) {
                AppLogoView(size: 64, dropShadow: true)

                Text("欢迎使用 WxDbSync")
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(DS.label)
                    .padding(.top, 12)

                Text("只读采集本机微信，实时同步到你自己的归档服务器")
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .padding(.top, 4)
            }
            .padding(.top, 16)
            .padding(.horizontal, 40)

            // 3-Step Horizontal Stepper
            stepperBar
                .padding(.top, 20)

            // Step Body
            VStack(alignment: .leading, spacing: 12) {
                switch step {
                case 1:
                    step1PermissionContent
                case 2:
                    step2ServerContent
                default:
                    step3StartContent
                }
                Spacer(minLength: 0)
            }
            .padding(.top, 22)
            .padding(.horizontal, 40)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)

            // Footer Bar (No "第 n 步，共 3 步" text)
            Divider().overlay(DS.separator)
            HStack(spacing: 10) {
                if step == 1 {
                    Button("稍后设置") {
                        manager.onboardingDismissed = true
                        onDismiss()
                    }
                    .buttonStyle(.plain)
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(DS.accentText)
                    .padding(.horizontal, 6)
                } else {
                    Button("返回") {
                        if step > 1 { step -= 1 }
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.regular)
                }

                Spacer()

                Button {
                    handlePrimaryAction()
                } label: {
                    Text(step == 3 ? (isFinishing ? "启动中…" : "开始同步") : "继续")
                        .font(.system(size: 13, weight: .semibold))
                        .padding(.horizontal, 8)
                }
                .buttonStyle(.glassProminent)
                .buttonBorderShape(.capsule)
                .tint(DS.action)
                .controlSize(.regular)
                .disabled(!canContinue || isFinishing)
            }
            .padding(.vertical, 14)
            .padding(.horizontal, 20)
        }
        .frame(width: 760, height: 566)
        .background(DS.settingsBackground)
        .onAppear {
            serverURL = manager.config.apiBaseURL
            token = manager.apiToken
            enableRealtime = manager.config.realtimeEnabled
            enableLoginItem = true
            manager.refreshPermissions()
            if manager.hasFullDiskAccess && manager.appHealth == .setupRequired(reason: .missingServer) {
                step = 2
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            if step == 1 {
                manager.refreshPermissions()
            }
        }
        .onChange(of: serverURL) { _, _ in
            testResult = nil
        }
        .onChange(of: token) { _, _ in
            testResult = nil
        }
    }

    private var stepperBar: some View {
        HStack(spacing: 12) {
            ForEach(Array(stepNames.enumerated()), id: \.offset) { idx, label in
                let num = idx + 1
                let done = num < step
                let current = num == step

                if idx > 0 {
                    Capsule()
                        .fill(num <= step ? DS.greenFill : DS.separator)
                        .frame(width: 44, height: 2)
                }

                HStack(spacing: 8) {
                    ZStack {
                        if done {
                            Circle()
                                .fill(DS.greenFill)
                                .frame(width: 24, height: 24)
                            Image(systemName: "checkmark")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(.white)
                        } else if current {
                            Circle()
                                .fill(DS.action)
                                .frame(width: 24, height: 24)
                            Text("\(num)")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(.white)
                        } else {
                            Circle()
                                .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                                .frame(width: 24, height: 24)
                            Text("\(num)")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                    }

                    Text(label)
                        .font(.system(size: 13, weight: current ? .semibold : .medium))
                        .foregroundStyle((current || done) ? DS.label : DS.secondaryLabel)
                }
            }
        }
    }

    // MARK: - Step 1: Full Disk Access

    private var step1PermissionContent: some View {
        let granted = manager.hasFullDiskAccess

        return VStack(alignment: .leading, spacing: 12) {
            ContentCard(paddingV: 18, paddingH: 18, cornerRadius: DS.onboardingCardRadius) {
                VStack(alignment: .leading, spacing: 14) {
                    HStack(alignment: .top, spacing: 14) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .fill(granted ? DS.greenTint : DS.orangeTint)
                                .frame(width: 40, height: 40)
                            Image(systemName: "lock")
                                .font(.system(size: 18, weight: .medium))
                                .foregroundStyle(granted ? DS.greenText : DS.orangeText)
                        }

                        VStack(alignment: .leading, spacing: 3) {
                            Text("需要「完全磁盘访问权限」")
                                .font(.system(size: 15, weight: .semibold))
                                .foregroundStyle(DS.label)
                            Text("macOS 默认禁止读取微信容器目录。WxDbSync 全程只读访问，不会修改任何微信数据。")
                                .font(.system(size: 13))
                                .foregroundStyle(DS.secondaryLabel)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }

                    HStack(spacing: 10) {
                        if granted {
                            HStack(spacing: 5) {
                                Image(systemName: "checkmark")
                                    .font(.system(size: 10, weight: .bold))
                                Text("已授权")
                                    .font(.system(size: 12, weight: .semibold))
                            }
                            .foregroundStyle(DS.greenText)
                            .padding(.horizontal, 10)
                            .padding(.vertical, 4)
                            .background(DS.greenTint, in: Capsule())

                            Text(permissionCheckTimeLabel)
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                                .monospacedDigit()
                        } else {
                            StatusPill(text: "未授权", dotColor: DS.red, textColor: DS.redText, background: DS.redTint)
                            Text(permissionCheckTimeLabel)
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                                .monospacedDigit()
                        }

                        Spacer()

                        Button("重新检测") {
                            manager.refreshPermissions()
                        }
                        .buttonStyle(.bordered)
                        .buttonBorderShape(.capsule)
                        .controlSize(.regular)

                        Button {
                            manager.openFullDiskAccessSettings()
                        } label: {
                            Text("打开系统设置…")
                                .font(.system(size: 13, weight: .semibold))
                                .padding(.horizontal, 4)
                        }
                        .buttonStyle(.glassProminent)
                        .buttonBorderShape(.capsule)
                        .tint(DS.action)
                        .controlSize(.regular)
                    }

                    Divider().overlay(DS.separator)

                    HStack(spacing: 8) {
                        Image(systemName: "info.circle")
                            .font(.system(size: 14))
                            .foregroundStyle(DS.accent)
                        Text("在「隐私与安全性 › 完全磁盘访问权限」中打开 WxDbSync，然后回到这里点「重新检测」。")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                    }
                }
            }

            ContentCard(paddingV: 14, paddingH: 18, cornerRadius: DS.onboardingCardRadius) {
                let detected = !manager.config.wxid.isEmpty && !manager.config.wechatDir.isEmpty
                HStack(spacing: 12) {
                    ResultCircleBadge(success: detected, size: 20)
                    VStack(alignment: .leading, spacing: 2) {
                        if detected {
                            let ver = manager.wechatVersion.map { " · \($0)" } ?? ""
                            Text("已自动识别本机微信\(ver)")
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(DS.label)
                            Text("\(manager.config.wxid) · \(Format.abbreviateHomePath(manager.config.wechatDir))")
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(DS.secondaryLabel)
                                .lineLimit(1)
                                .truncationMode(.middle)
                        } else {
                            Text("尚未自动识别本机微信目录")
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(DS.label)
                            Text("授予完全磁盘访问权限后点「重新检测」，或稍后在「设置 › 数据源」中手动选择。")
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                    }
                    Spacer(minLength: 0)
                }
            }
        }
    }

    private var permissionCheckTimeLabel: String {
        guard let dt = manager.lastPermissionCheckDate else { return "等待检测" }
        if Date().timeIntervalSince(dt) < 10 {
            return "刚刚检测"
        }
        return "上次检测 \(Format.hms(dt))"
    }

    // MARK: - Step 2: Archive Server

    private var step2ServerContent: some View {
        let hasTokenError = testResult?.succeeded == false && (testResult?.httpStatus == 401 || testResult?.httpStatus == 503)

        return ContentCard(paddingV: 18, paddingH: 18, cornerRadius: DS.onboardingCardRadius) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 12) {
                    Text("服务器地址")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
                        .frame(width: 108, alignment: .leading)

                    TextField("https://archive.example.com", text: $serverURL)
                        .textFieldStyle(.plain)
                        .font(.system(size: 13))
                        .padding(.horizontal, 12)
                        .frame(height: 32)
                        .background(DS.fieldBackground, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .strokeBorder(DS.cardBorder, lineWidth: 1)
                        )
                }

                HStack(spacing: 12) {
                    Text("Sync Token")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.secondaryLabel)
                        .frame(width: 108, alignment: .leading)

                    TokenInputField(
                        token: $token,
                        reveal: $revealToken,
                        isError: hasTokenError,
                        width: nil,
                        height: 32
                    )
                }

                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "key")
                        .font(.system(size: 13))
                        .foregroundStyle(DS.accent)
                        .padding(.top, 1)
                    Text("专用 Token 只能写入同步数据和查看汇总状态，无法读取聊天内容；保存后存入 macOS 钥匙串。")
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.leading, 120)

                Divider()
                    .overlay(DS.separator)
                    .padding(.leading, 120)

                HStack(spacing: 12) {
                    Button {
                        runConnectionTest()
                    } label: {
                        HStack(spacing: 6) {
                            if isTesting {
                                ProgressView().controlSize(.mini)
                            }
                            Text(isTesting ? "测试中…" : "测试连接")
                                .font(.system(size: 13, weight: .medium))
                        }
                        .padding(.horizontal, 4)
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.regular)
                    .disabled(isTesting || serverURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)

                    if let res = testResult {
                        HStack(spacing: 6) {
                            ResultCircleBadge(success: res.succeeded, size: 18)
                            Text(res.title)
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(res.succeeded ? DS.greenText : DS.redText)
                        }
                        Text(res.succeeded ? "服务端同步接口已开启" : res.subtitle)
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                            .lineLimit(1)
                    }

                    Spacer(minLength: 0)
                }
                .padding(.leading, 120)
            }
        }
    }

    // MARK: - Step 3: Start Sync

    private var step3StartContent: some View {
        let host: String = {
            if let url = URL(string: serverURL.trimmingCharacters(in: .whitespacesAndNewlines)),
               let h = url.host, !h.isEmpty
            {
                return url.port.map { "\(h):\($0)" } ?? h
            }
            return serverURL
        }()
        let latencyPart = testResult?.latencyMs.map { " · \($0) ms" } ?? ""
        let verPart = manager.wechatVersion.map { " · 微信 \($0)" } ?? ""

        return VStack(alignment: .leading, spacing: 12) {
            ContentCard(paddingV: 6, paddingH: 18, cornerRadius: DS.onboardingCardRadius) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 10) {
                        ResultCircleBadge(success: true, size: 18)
                        Text("已授予完全磁盘访问权限")
                            .font(.system(size: 13))
                            .foregroundStyle(DS.label)
                    }
                    .frame(height: 36)

                    Divider().overlay(DS.separator)

                    HStack(spacing: 10) {
                        ResultCircleBadge(success: true, size: 18)
                        HStack(spacing: 4) {
                            Text("已连接 \(host)")
                                .font(.system(size: 13))
                                .foregroundStyle(DS.label)
                            if !latencyPart.isEmpty {
                                Text(latencyPart)
                                    .font(.system(size: 13))
                                    .foregroundStyle(DS.secondaryLabel)
                                    .monospacedDigit()
                            }
                        }
                    }
                    .frame(height: 36)

                    Divider().overlay(DS.separator)

                    HStack(spacing: 10) {
                        ResultCircleBadge(success: true, size: 18)
                        HStack(spacing: 4) {
                            Text("已识别 \(manager.config.wxid.isEmpty ? "本机微信" : manager.config.wxid)")
                                .font(.system(size: 13))
                                .foregroundStyle(DS.label)
                            if !verPart.isEmpty {
                                Text(verPart)
                                    .font(.system(size: 13))
                                    .foregroundStyle(DS.secondaryLabel)
                            }
                        }
                    }
                    .frame(height: 36)
                }
            }

            ContentCard(paddingV: 4, paddingH: 18, cornerRadius: DS.onboardingCardRadius) {
                VStack(alignment: .leading, spacing: 0) {
                    HStack(spacing: 12) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(DS.accentTint)
                                .frame(width: 28, height: 28)
                            Image(systemName: "bolt")
                                .font(.system(size: 14, weight: .medium))
                                .foregroundStyle(DS.accent)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text("实时监听（推荐）")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(DS.label)
                            Text("秒级推送，并在消息撤回前留存记录")
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                        Spacer()
                        Toggle("实时监听", isOn: $enableRealtime)
                            .toggleStyle(.switch)
                            .labelsHidden()
                    }
                    .frame(height: 52)

                    Divider().overlay(DS.separator)

                    HStack(spacing: 12) {
                        ZStack {
                            RoundedRectangle(cornerRadius: 8, style: .continuous)
                                .fill(DS.accentTint)
                                .frame(width: 28, height: 28)
                            Image(systemName: "power")
                                .font(.system(size: 14, weight: .medium))
                                .foregroundStyle(DS.accent)
                        }
                        VStack(alignment: .leading, spacing: 2) {
                            Text("开机自启")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(DS.label)
                            Text("登录后在菜单栏静默运行")
                                .font(.system(size: 12))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                        Spacer()
                        Toggle("开机自启", isOn: $enableLoginItem)
                            .toggleStyle(.switch)
                            .labelsHidden()
                    }
                    .frame(height: 52)
                }
            }
        }
    }

    // MARK: - Navigation Logic

    private var canContinue: Bool {
        switch step {
        case 1:
            return manager.hasFullDiskAccess
        case 2:
            return testResult?.succeeded == true
        default:
            return true
        }
    }

    private func runConnectionTest() {
        guard !isTesting else { return }
        isTesting = true
        let u = serverURL
        let t = token
        Task {
            let res = await manager.testConnection(baseURL: u, token: t)
            testResult = res
            isTesting = false
        }
    }

    private func handlePrimaryAction() {
        guard canContinue else { return }
        if step < 3 {
            step += 1
            return
        }
        isFinishing = true
        let u = serverURL
        let t = token
        let rt = enableRealtime
        let li = enableLoginItem
        Task {
            await manager.completeOnboarding(
                serverURL: u,
                token: t,
                enableRealtime: rt,
                enableLoginItem: li
            )
            isFinishing = false
            onDismiss()
        }
    }
}
