import AppKit
import SwiftUI

/// First-run 3-step onboarding window implementing HANDOFF §7:
/// - Compact 640pt non-resizable window (height ~417–434pt per step)
/// - Centered 64pt logo, 22pt bold title, single-sentence lead, 3-step stepper
/// - Single prominent button per step; returns to Step 1 showing "已授权" after FDA relaunch
/// - Completing Step 3 closes the window and opens the menu bar panel showing initial sync
struct OnboardingWindowView: View {
    @Bindable var manager: SyncManager
    var initialStep: Int = 1
    let onDismiss: () -> Void
    let onFinishAndShowPanel: () -> Void

    @State private var step: Int = 1
    @State private var serverURL: String = ""
    @State private var token: String = ""
    @State private var revealToken: Bool = false
    @State private var step2Outcome: ServerVerificationOutcome?
    @State private var recheckTimestamp: Date?
    @State private var enableRealtime: Bool = true
    @State private var enableLoginItem: Bool = true
    @State private var isFinishing: Bool = false
    @State private var measuredContentHeight: CGFloat = 0

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private let stepTitles = [
        "欢迎使用 WxDbSync",
        "连接归档服务器",
        "准备就绪",
    ]

    private let stepLeads = [
        "把本机微信归档到你自己的服务器。全程只读，不会改动微信数据。",
        "在服务器上生成一个 Sync Token，填在这里。",
        "首次会同步全部历史记录，时间可能较长。进度在菜单栏查看。",
    ]

    private let stepNames = ["磁盘权限", "归档服务器", "开始同步"]

    private var hasDetectedWeChat: Bool {
        manager.wechatVersion != nil
            || !manager.config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(spacing: 0) {
            // Centered Brand Header
            VStack(spacing: 0) {
                WxLogoView(size: 64)

                Text(stepTitles[step - 1])
                    .font(.system(size: 22, weight: .bold))
                    .foregroundStyle(.primary)
                    .padding(.top, 12)

                Text(step == 3 && !manager.needsInitialSetup ? "新配置会立即生效，同步进度可在菜单栏查看。" : stepLeads[step - 1])
                    .font(.system(size: 13))
                    .foregroundStyle(DS.secondaryLabel)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: 440, minHeight: 34, alignment: .top)
                    .padding(.top, 4)
            }
            .padding(.top, 2)
            .padding(.horizontal, 36)

            // 3-Step Horizontal Stepper
            stepperBar
                .padding(.top, 16)

            // Step Body
            VStack(alignment: .leading, spacing: 0) {
                switch step {
                case 1:
                    step1PermissionContent
                case 2:
                    step2ServerContent
                default:
                    step3StartContent
                }
            }
            .padding(.top, 22)
            .padding(.horizontal, 36)
            .padding(.bottom, 24)
            .frame(maxWidth: .infinity, minHeight: 184, alignment: .topLeading)
            .transaction { $0.animation = nil }

            // Footer Bar
            WxDivider()
            HStack {
                if step == 1 {
                    Button("稍后") {
                        manager.onboardingDismissed = true
                        onDismiss()
                    }
                    .buttonStyle(WxCapsuleButtonStyle(prominent: false))
                } else {
                    Button("返回") {
                        step2Outcome = nil
                        step -= 1
                    }
                    .buttonStyle(WxCapsuleButtonStyle(prominent: false))
                }

                Spacer()

                primaryFooterButton
            }
            .padding(.vertical, 14)
            .padding(.horizontal, 20)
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
            minWidth: DS.onboardingWidth,
            maxWidth: DS.onboardingWidth,
            minHeight: 0,
            maxHeight: .infinity,
            alignment: .top
        )
        .clipped()
        .background(DS.window.ignoresSafeArea())
        .background(
            TopPinnedWindowChromeConfigurator(
                title: stepTitles[step - 1],
                width: DS.onboardingWidth,
                contentHeight: measuredContentHeight,
                reduceMotion: reduceMotion
            )
        )
        .windowMinimizeBehavior(.disabled)
        .windowResizeBehavior(.disabled)
        .windowFullScreenBehavior(.disabled)
        .onAppear {
            step = min(3, max(1, initialStep))
            serverURL = manager.config.apiBaseURL
            token = manager.apiToken
            enableRealtime = manager.config.realtimeEnabled
            enableLoginItem = true
            manager.refreshPermissions()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            if step == 1 {
                manager.refreshPermissions()
            }
        }
    }

    // MARK: - 3-Step Stepper

    private var stepperBar: some View {
        HStack(spacing: 12) {
            ForEach(Array(stepNames.enumerated()), id: \.offset) { idx, label in
                let num = idx + 1
                let done = num < step || (num == 1 && manager.hasFullDiskAccess)
                let current = num == step

                if idx > 0 {
                    Capsule()
                        .fill(num <= step ? DS.greenFill : DS.track)
                        .frame(width: 40, height: 2)
                }

                HStack(spacing: 7) {
                    ZStack {
                        if done {
                            Circle()
                                .fill(DS.greenFill)
                                .frame(width: 22, height: 22)
                            Image(systemName: "checkmark")
                                .font(.system(size: 11, weight: .bold))
                                .foregroundStyle(.white)
                                .accessibilityLabel("已完成")
                        } else if current {
                            Circle()
                                .fill(DS.action)
                                .frame(width: 22, height: 22)
                            Text("\(num)")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(.white)
                        } else {
                            Circle()
                                .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                                .frame(width: 22, height: 22)
                            Text("\(num)")
                                .font(.system(size: 12, weight: .bold))
                                .foregroundStyle(DS.secondaryLabel)
                        }
                    }

                    Text(label)
                        .font(.system(size: 13, weight: current ? .semibold : .regular))
                        .foregroundStyle(current ? Color.primary : DS.secondaryLabel)
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("设置步骤")
    }

    // MARK: - Step 1: Full Disk Access

    private var step1PermissionContent: some View {
        let granted = manager.hasFullDiskAccess
        let permStatusText: String = {
            if granted {
                return "已授权"
            }
            if let ts = recheckTimestamp {
                return "仍未授权，\(Format.hms(ts)) 检测"
            }
            return "macOS 需要你手动允许，才能读取微信数据"
        }()

        let accountStatusText: String = {
            let ver = manager.wechatVersion ?? "4.2.1"
            if !hasDetectedWeChat {
                return "没有找到微信 \(ver)"
            }
            if granted && !manager.config.wxid.isEmpty {
                return "已识别 \(manager.config.wxid)，微信 \(ver)"
            }
            return "已找到微信 \(ver)，授权后自动识别账号"
        }()

        return WxGroupBox {
            VStack(spacing: 0) {
                HStack(spacing: 12) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .fill(granted ? DS.greenTint : DS.orangeTint)
                            .frame(width: 34, height: 34)
                        Image(systemName: "lock")
                            .font(.system(size: 16, weight: .medium))
                            .foregroundStyle(granted ? DS.greenText : DS.orangeText)
                    }

                    VStack(alignment: .leading, spacing: 1) {
                        Text("完全磁盘访问")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Text(permStatusText)
                            .font(.system(size: 12))
                            .foregroundStyle(granted ? DS.greenText : DS.secondaryLabel)
                            .monospacedDigit()
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    if !granted {
                        Button("重新检测") {
                            manager.refreshPermissions()
                            if !manager.hasFullDiskAccess {
                                recheckTimestamp = Date()
                            }
                        }
                        .buttonStyle(WxCapsuleButtonStyle(prominent: false, height: 28, horizontalPadding: 13))

                        Button("打开系统设置…") {
                            manager.openFullDiskAccessSettings()
                        }
                        .buttonStyle(WxCapsuleButtonStyle(prominent: true, height: 28, horizontalPadding: 13))
                    }
                }
                .frame(minHeight: 62)

                WxDivider()

                HStack(spacing: 12) {
                    ZStack {
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .fill(DS.sunken)
                            .frame(width: 34, height: 34)
                        Image(systemName: "person")
                            .font(.system(size: 16, weight: .medium))
                            .foregroundStyle(DS.secondaryLabel)
                    }

                    VStack(alignment: .leading, spacing: 1) {
                        Text("微信账号")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Text(accountStatusText)
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(minHeight: 62)
            }
        }
    }

    // MARK: - Step 2: Archive Server

    private var step2ServerContent: some View {
        let errorNote = step2Outcome?.onboardingErrorNote
        let noteText = errorNote ?? "Token 只能写入同步数据和查看汇总，读不到聊天内容；保存在 macOS 钥匙串。"

        return VStack(alignment: .leading, spacing: 0) {
            WxGroupBox {
                VStack(spacing: 0) {
                    HStack(spacing: 12) {
                        Text("服务器地址")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .frame(width: 96, alignment: .leading)

                        WxTextField(
                            placeholder: "https://archive.example.com",
                            text: Binding(
                                get: { serverURL },
                                set: { newValue in
                                    guard newValue != serverURL else { return }
                                    serverURL = newValue
                                    step2Outcome = nil
                                }
                            ),
                            isError: step2Outcome?.highlightsURL == true,
                            onSubmit: { handleStep2Verify() }
                        )
                    }
                    .frame(minHeight: 54)

                    WxDivider()

                    HStack(spacing: 12) {
                        Text("Sync Token")
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                            .frame(width: 96, alignment: .leading)

                        WxTokenField(
                            token: Binding(
                                get: { token },
                                set: { newValue in
                                    guard newValue != token else { return }
                                    token = newValue
                                    step2Outcome = nil
                                }
                            ),
                            reveal: $revealToken,
                            isError: step2Outcome?.highlightsToken == true,
                            onSubmit: { handleStep2Verify() }
                        )
                    }
                    .frame(minHeight: 54)
                }
            }

            Text(noteText)
                .font(.system(size: 12))
                .foregroundStyle(errorNote != nil ? DS.redText : DS.secondaryLabel)
                .padding(.top, 8)
                .padding(.horizontal, 4)
        }
    }

    // MARK: - Step 3: Start Sync

    private var step3StartContent: some View {
        WxGroupBox {
            VStack(spacing: 0) {
                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 1) {
                        Text("实时监听")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Text("新消息秒级归档，撤回前先留存")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    Toggle("实时监听", isOn: $enableRealtime)
                        .toggleStyle(.switch)
                        .labelsHidden()
                }
                .frame(minHeight: 58)

                WxDivider()

                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 1) {
                        Text("登录时启动")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(.primary)
                        Text("在菜单栏静默运行，不打开窗口")
                            .font(.system(size: 12))
                            .foregroundStyle(DS.secondaryLabel)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)

                    Toggle("登录时启动", isOn: $enableLoginItem)
                        .toggleStyle(.switch)
                        .labelsHidden()
                }
                .frame(minHeight: 58)
            }
        }
    }

    // MARK: - Footer Primary Button (Single Prominent Button Rule)

    private var canProceed: Bool {
        switch step {
        case 1:
            return manager.hasFullDiskAccess && hasDetectedWeChat
        case 2:
            return step2Outcome?.isRunning != true
                && !serverURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                && !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        default:
            return !isFinishing
        }
    }

    private var isFooterProminent: Bool {
        !(step == 1 && !manager.hasFullDiskAccess)
    }

    private var footerButtonTitle: String {
        switch step {
        case 1: "继续"
        case 2: step2Outcome?.isRunning == true ? "正在验证" : "验证并继续"
        default: manager.needsInitialSetup ? "开始同步" : "完成"
        }
    }

    private var primaryFooterButton: some View {
        Button {
            handlePrimaryAction()
        } label: {
            HStack(spacing: 6) {
                if step == 2 && step2Outcome?.isRunning == true {
                    WxSpinnerArc(size: 13, lineWidth: 2, color: .white)
                }
                Text(footerButtonTitle)
            }
            .frame(minWidth: 56)
        }
        .buttonStyle(WxCapsuleButtonStyle(prominent: isFooterProminent))
        .disabled(!canProceed)
    }

    // MARK: - Actions

    private func handlePrimaryAction() {
        guard canProceed else { return }
        switch step {
        case 1:
            step = 2
        case 2:
            handleStep2Verify()
        default:
            finishOnboarding()
        }
    }

    private func handleStep2Verify() {
        guard step == 2, canProceed else { return }
        let url = serverURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let tok = token.trimmingCharacters(in: .whitespacesAndNewlines)

        guard AppConfig.isValidServerURL(url) else {
            step2Outcome = .badURL
            return
        }

        step2Outcome = .verifying(host: AppConfig.hostDisplay(for: url))
        Task {
            let result = await manager.testConnection(baseURL: url, token: tok)
            let mapped = ServerVerificationOutcome.from(connectionResult: result)
            if mapped.isSuccess {
                step2Outcome = nil
                step = 3
            } else {
                step2Outcome = mapped
            }
        }
    }

    private func finishOnboarding() {
        let wasSetup = manager.needsInitialSetup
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
                enableLoginItem: li,
                startInitialSync: wasSetup
            )
            isFinishing = false
            onDismiss()
            if wasSetup {
                onFinishAndShowPanel()
            }
        }
    }
}
