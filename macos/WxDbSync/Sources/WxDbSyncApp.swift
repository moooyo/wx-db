import AppKit
import SwiftUI

@main
struct WxDbSyncApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var manager = SyncManager()
    @State private var checkedInitialLaunch = false
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow

    var body: some Scene {
        // 1. Menu Bar Resident Extra (HANDOFF §2 & §5)
        MenuBarExtra(isInserted: .constant(true)) {
            MenuBarPanelView(
                manager: manager,
                openMainWindow: { showMainOrOnboarding() },
                openSettings: { showSettings(tab: nil) },
                openSettingsServer: { showSettings(tab: .server) },
                openOnboarding: { showOnboarding() },
                quitApp: { NSApp.terminate(nil) }
            )
        } label: {
            MenuBarIconLabel(status: manager.appStatus)
                .task {
                    wireDelegateActions()
                    guard !checkedInitialLaunch else { return }
                    checkedInitialLaunch = true
                    if manager.shouldPresentOnboardingOnLaunch {
                        showOnboarding()
                    }
                }
        }
        .menuBarExtraStyle(.window)

        // 2. Main Window (HANDOFF §2 & §4) — unified toolbar preserves macOS 26/27 floating inset glass sidebar
        Window("WxDbSync", id: "main") {
            MainWindowView(
                manager: manager,
                openSettingsServer: { showSettings(tab: .server) },
                openOnboarding: { showOnboarding() }
            )
            .frame(minWidth: 1080, idealWidth: 1280, minHeight: 580, idealHeight: 760)
            .background(WindowLifecycleAccessor(id: "main", delegate: appDelegate, clearInitialFocus: false) { window in
                window.tabbingMode = .disallowed
                window.minSize = NSSize(width: 1080, height: 640)
                if window.toolbar == nil {
                    let tb = NSToolbar(identifier: "WxDbSyncMainToolbar")
                    tb.displayMode = .iconOnly
                    window.toolbar = tb
                }
                window.toolbarStyle = .unified
                window.titleVisibility = .hidden
                window.titlebarAppearsTransparent = true
                window.titlebarSeparatorStyle = .none
                window.styleMask.insert(.fullSizeContentView)
            })
            .onAppear {
                wireDelegateActions()
            }
        }
        .windowToolbarStyle(.unified)
        .defaultSize(width: 1280, height: 760)
        .defaultLaunchBehavior(.suppressed)
        .commands {
            // App menu: Settings… (⌘,) opens our seamless hiddenTitleBar Settings window
            CommandGroup(replacing: .appSettings) {
                Button("设置…") {
                    showSettings(tab: nil)
                }
                .keyboardShortcut(",", modifiers: .command)
            }

            // File menu: keep Close Window (⌘W), omit New item
            CommandGroup(replacing: .newItem) {}
            CommandGroup(replacing: .saveItem) {
                Button("关闭窗口") {
                    NSApp.keyWindow?.performClose(nil)
                }
                .keyboardShortcut("w", modifiers: .command)
                .disabled(NSApp.keyWindow == nil)
            }

            // View menu: 概览 ⌘1 / 同步记录 ⌘2 / 传输队列 ⌘3 / 诊断 ⌘4 (with current page checkmark)
            CommandGroup(replacing: .sidebar) {
                ForEach(Array(SidebarSection.allCases.enumerated()), id: \.element.id) { index, section in
                    Toggle(section.rawValue, isOn: Binding(
                        get: { manager.selectedSection == section },
                        set: { selected in
                            guard selected else { return }
                            manager.selectedSection = section
                            showMainOrOnboarding()
                        }
                    ))
                    .keyboardShortcut(KeyEquivalent(Character("\(index + 1)")), modifiers: .command)
                }
            }

            // Sync menu: 立即同步 ⌘R; 实时监听 / 定期兜底同步 toggles
            CommandMenu("同步") {
                Button("立即同步") {
                    manager.triggerSyncOrRetry()
                }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(manager.isSyncing || manager.appStatus.isSetup)

                Divider()

                Toggle("实时监听", isOn: Binding(
                    get: { manager.config.realtimeEnabled },
                    set: { manager.toggleRealtime($0) }
                ))
                .disabled(manager.appStatus.isSetup)

                Toggle("定期兜底同步", isOn: Binding(
                    get: { manager.config.autoSyncEnabled },
                    set: { manager.toggleAutoSync($0) }
                ))
                .disabled(manager.appStatus.isSetup)
            }

            // Help menu: 重新运行设置引导…
            CommandGroup(replacing: .help) {
                Button("重新运行设置引导…") {
                    showOnboarding()
                }
            }
        }

        // 3. Settings Window (HANDOFF §2 & §6) — hiddenTitleBar + top-pinned AppKit height resize
        Window("设置", id: "settings") {
            SettingsWindowView(manager: manager)
                .background(WindowLifecycleAccessor(id: "settings", delegate: appDelegate, clearInitialFocus: true) { _ in })
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: DS.settingsWidth, height: 568)
        .defaultPosition(.center)
        .defaultLaunchBehavior(.suppressed)
        .restorationBehavior(.disabled)

        // 4. First-Run Onboarding Window (HANDOFF §2 & §7)
        Window("欢迎使用 WxDbSync", id: "onboarding") {
            OnboardingWindowView(
                manager: manager,
                onDismiss: { dismissWindow(id: "onboarding") },
                onFinishAndShowPanel: {
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                        appDelegate.openMenuBarExtraPanel()
                    }
                }
            )
            .background(WindowLifecycleAccessor(id: "onboarding", delegate: appDelegate, clearInitialFocus: true) { window in
                window.titleVisibility = .hidden
                window.titlebarAppearsTransparent = true
                window.titlebarSeparatorStyle = .none
                window.styleMask.insert(.fullSizeContentView)
                window.backgroundColor = NSColor(named: NSColor.Name("WxWindow")) ?? NSColor(DS.window)
                window.isMovableByWindowBackground = true
            })
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
        .defaultPosition(.center)
        .defaultLaunchBehavior(.suppressed)
        .restorationBehavior(.disabled)
    }

    // MARK: - Window Navigation Helpers

    private func wireDelegateActions() {
        appDelegate.reopenPrimaryWindow = {
            showMainOrOnboarding()
        }
    }

    private func showMainOrOnboarding() {
        appDelegate.closeMenuBarExtraPopover()
        appDelegate.promoteToRegular()
        if manager.needsInitialSetup {
            openWindow(id: "onboarding")
        } else {
            openWindow(id: "main")
        }
        NSApp.activate()
    }

    private func showSettings(tab: SettingsTab?) {
        appDelegate.closeMenuBarExtraPopover()
        appDelegate.promoteToRegular()
        if let tab {
            manager.selectedSettingsTab = tab
        }
        openWindow(id: "settings")
        NSApp.activate()
    }

    private func showOnboarding() {
        appDelegate.closeMenuBarExtraPopover()
        appDelegate.promoteToRegular()
        openWindow(id: "onboarding")
        NSApp.activate()
    }
}

// MARK: - AppDelegate & Dynamic Accessory ↔ Regular Activation Policy (HANDOFF §2)

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    var reopenPrimaryWindow: (() -> Void)?
    private var openWindowIDs: Set<String> = []
    private var closeObservers: [ObjectIdentifier: NSObjectProtocol] = [:]

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows {
            reopenPrimaryWindow?()
        }
        return true
    }

    func promoteToRegular() {
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
    }

    func registerOpenWindow(id: String, window: NSWindow) {
        openWindowIDs.insert(id)
        promoteToRegular()

        let key = ObjectIdentifier(window)
        guard closeObservers[key] == nil else { return }
        closeObservers[key] = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification,
            object: window,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.handleWindowClosed(id: id, windowKey: key)
            }
        }
    }

    private func handleWindowClosed(id: String, windowKey: ObjectIdentifier) {
        openWindowIDs.remove(id)
        if let token = closeObservers.removeValue(forKey: windowKey) {
            NotificationCenter.default.removeObserver(token)
        }
        DispatchQueue.main.async { [weak self] in
            self?.demoteToAccessoryIfNoStandardWindows()
        }
    }

    private func demoteToAccessoryIfNoStandardWindows() {
        let hasVisibleStandardWindow = !openWindowIDs.isEmpty || NSApp.windows.contains { win in
            guard win.isVisible else { return false }
            let cls = NSStringFromClass(type(of: win))
            if cls.contains("StatusBar") || cls.contains("MenuBarExtra") {
                return false
            }
            return win.level == .normal
        }
        if !hasVisibleStandardWindow && NSApp.activationPolicy() != .accessory {
            NSApp.setActivationPolicy(.accessory)
        }
    }

    func closeMenuBarExtraPopover() {
        for win in NSApp.windows where win.isVisible {
            let cls = NSStringFromClass(type(of: win))
            if cls.contains("MenuBarExtra") {
                win.orderOut(nil)
            }
        }
    }

    /// Programmatically opens the `MenuBarExtra(.window)` popover by clicking its visible
    /// `NSStatusBarWindow` center once (SwiftUI on macOS 26/27 leaves `NSStatusBarButton.action == nil`).
    func openMenuBarExtraPanel() {
        NSApp.activate(ignoringOtherApps: true)
        DispatchQueue.main.async {
            guard let screenHeight = NSScreen.screens.first?.frame.height else { return }
            for win in NSApp.windows {
                let cls = NSStringFromClass(type(of: win))
                guard cls.contains("StatusBar"),
                      win.isVisible,
                      win.frame.width > 0,
                      win.frame.origin.y > 0
                else { continue }
                let pt = CGPoint(x: win.frame.midX, y: screenHeight - win.frame.midY)
                if let down = CGEvent(mouseEventSource: nil, mouseType: .leftMouseDown, mouseCursorPosition: pt, mouseButton: .left),
                   let up = CGEvent(mouseEventSource: nil, mouseType: .leftMouseUp, mouseCursorPosition: pt, mouseButton: .left)
                {
                    down.post(tap: .cghidEventTap)
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.04) {
                        up.post(tap: .cghidEventTap)
                    }
                }
                return
            }
        }
    }
}

private struct WindowLifecycleAccessor: NSViewRepresentable {
    let id: String
    let delegate: AppDelegate
    let clearInitialFocus: Bool
    let configure: (NSWindow) -> Void

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        attachWhenReady(view, coordinator: context.coordinator)
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        attachWhenReady(nsView, coordinator: context.coordinator)
    }

    private func attachWhenReady(_ view: NSView, coordinator: Coordinator) {
        DispatchQueue.main.async {
            if let window = view.window {
                configure(window)
                delegate.registerOpenWindow(id: id, window: window)
                if clearInitialFocus && !coordinator.clearedFocus {
                    coordinator.clearedFocus = true
                    window.initialFirstResponder = nil
                    DispatchQueue.main.async {
                        window.makeFirstResponder(nil)
                    }
                }
            }
        }
    }

    final class Coordinator {
        var clearedFocus = false
    }
}
