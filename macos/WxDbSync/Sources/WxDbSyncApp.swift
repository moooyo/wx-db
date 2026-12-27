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
                    if manager.hasPendingFDARelaunchOnboarding {
                        manager.consumePendingFDARelaunchOnboarding()
                        showOnboarding()
                    } else if manager.shouldPresentOnboardingOnLaunch {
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

            // File menu: omit New and Save items (macOS native Close Window ⌘W handles closing the key window)
            CommandGroup(replacing: .newItem) {}
            CommandGroup(replacing: .saveItem) {}

            // View menu: 概览 ⌘1 / 同步记录 ⌘2 / 传输队列 ⌘3 / 诊断 ⌘4 (with current page checkmark)
            CommandGroup(replacing: .sidebar) {
                ForEach(Array(SidebarSection.allCases.enumerated()), id: \.element.id) { index, section in
                    Toggle(section.rawValue, isOn: Binding(
                        get: { manager.selectedSection == section },
                        set: { _ in
                            manager.selectedSection = section
                            showMainOrOnboarding()
                        }
                    ))
                    .keyboardShortcut(KeyEquivalent(Character("\(index + 1)")), modifiers: .command)
                }
            }
            CommandGroup(replacing: .toolbar) {}

            // Sync menu: 立即同步 ⌘R; 实时监听 / 定期兜底同步 toggles
            CommandMenu("同步") {
                Button("立即同步") {
                    manager.triggerSyncOrRetry()
                }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(manager.appStatus.isSyncing || manager.isRetryingSync || manager.appStatus.isSetup)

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

        // 4. First-Run Onboarding Window (HANDOFF §2 & §7) — top-pinned smooth AppKit height resize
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
            .background(WindowLifecycleAccessor(id: "onboarding", delegate: appDelegate, clearInitialFocus: true) { _ in })
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: DS.onboardingWidth, height: 434)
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
    private var windowIDByKey: [ObjectIdentifier: String] = [:]
    private var globalWindowCloseObserver: NSObjectProtocol?

    override init() {
        super.init()
        globalWindowCloseObserver = NotificationCenter.default.addObserver(
            forName: NSWindow.willCloseNotification,
            object: nil,
            queue: .main
        ) { [weak self] notification in
            let closingWindow = notification.object as? NSWindow
            let closingKey = closingWindow.map(ObjectIdentifier.init)
            MainActor.assumeIsolated {
                self?.handleAnyWindowWillClose(windowKey: closingKey)
            }
        }
    }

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
        windowIDByKey[ObjectIdentifier(window)] = id
        promoteToRegular()
    }

    private func handleAnyWindowWillClose(windowKey: ObjectIdentifier?) {
        if let windowKey, let id = windowIDByKey.removeValue(forKey: windowKey) {
            openWindowIDs.remove(id)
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

    private func hasVisibleMenuBarExtraPopover() -> Bool {
        NSApp.windows.contains { win in
            win.isVisible && NSStringFromClass(type(of: win)).contains("MenuBarExtra")
        }
    }

    private func findStatusBarButton(in view: NSView?) -> NSStatusBarButton? {
        guard let view else { return nil }
        if let button = view as? NSStatusBarButton {
            return button
        }
        for subview in view.subviews {
            if let found = findStatusBarButton(in: subview) {
                return found
            }
        }
        return nil
    }

    /// Programmatically opens the `MenuBarExtra(.window)` popover in-process via the app's own
    /// `NSStatusBarWindow` / `NSStatusBarButton` without requiring Accessibility permissions.
    func openMenuBarExtraPanel() {
        NSApp.activate(ignoringOtherApps: true)
        DispatchQueue.main.async { [weak self] in
            guard let self, !self.hasVisibleMenuBarExtraPopover() else { return }
            for win in NSApp.windows {
                let cls = NSStringFromClass(type(of: win))
                guard cls.contains("StatusBar"),
                      win.isVisible,
                      win.frame.width > 0
                else { continue }

                let button = self.findStatusBarButton(in: win.contentView)
                if let button {
                    button.performClick(nil)
                    if self.hasVisibleMenuBarExtraPopover() {
                        return
                    }
                }

                let locInWindow: NSPoint
                if let button {
                    locInWindow = button.convert(
                        NSPoint(x: button.bounds.midX, y: button.bounds.midY),
                        to: nil
                    )
                } else {
                    locInWindow = NSPoint(x: win.frame.width / 2, y: win.frame.height / 2)
                }
                let ts = ProcessInfo.processInfo.systemUptime
                if let down = NSEvent.mouseEvent(
                    with: .leftMouseDown,
                    location: locInWindow,
                    modifierFlags: [],
                    timestamp: ts,
                    windowNumber: win.windowNumber,
                    context: nil,
                    eventNumber: 0,
                    clickCount: 1,
                    pressure: 1.0
                ), let up = NSEvent.mouseEvent(
                    with: .leftMouseUp,
                    location: locInWindow,
                    modifierFlags: [],
                    timestamp: ts + 0.02,
                    windowNumber: win.windowNumber,
                    context: nil,
                    eventNumber: 0,
                    clickCount: 1,
                    pressure: 0.0
                ) {
                    win.sendEvent(down)
                    win.sendEvent(up)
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
