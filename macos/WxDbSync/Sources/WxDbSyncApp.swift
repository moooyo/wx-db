import AppKit
import SwiftUI

@main
struct WxDbSyncApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var manager = SyncManager()
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @Environment(\.openSettings) private var openSettings

    var body: some Scene {
        // 1. Always-resident Menu Bar Extra (primary daily entry)
        MenuBarExtra {
            MenuBarPopoverView(
                manager: manager,
                openMainWindow: {
                    presentMainWindow()
                },
                openSettings: { tab in
                    presentSettings(tab: tab)
                },
                openOnboarding: {
                    presentOnboarding()
                }
            )
            .onAppear {
                wireAppDelegate()
            }
        } label: {
            MenuBarStatusIcon(manager: manager)
                .onAppear {
                    wireAppDelegate()
                    if manager.shouldPresentOnboardingOnLaunch {
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
                            if manager.shouldPresentOnboardingOnLaunch {
                                presentOnboarding()
                            }
                        }
                    }
                }
        }
        .menuBarExtraStyle(.window)

        // 2. Main Window (NavigationSplitView, floating glass sidebar, no toolbar/title)
        Window("WxDbSync", id: "main") {
            MainWindowView(
                manager: manager,
                openSettingsServer: {
                    presentSettings(tab: .server)
                },
                openOnboarding: {
                    presentOnboarding()
                }
            )
            .frame(minWidth: 960, minHeight: 640)
            .background(WindowAccessor { window in
                configureMainWindow(window)
            })
            .onAppear {
                wireAppDelegate()
                WindowPolicyCoordinator.shared.markWindowVisible()
            }
            .onDisappear {
                WindowPolicyCoordinator.shared.reevaluateActivationPolicy()
            }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1280, height: 760)
        .commands {
            CommandGroup(after: .newItem) {
                Button("打开主窗口") {
                    presentMainWindow()
                }
                .keyboardShortcut("o", modifiers: .command)

                Button("立即同步") {
                    manager.triggerSyncNow(trigger: .manual)
                }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(manager.isSyncing || manager.appHealth.isSetupRequired)
            }
        }

        // 3. Settings Window (⌘, — toolbar Liquid Glass tabs, dynamic height per tab)
        Settings {
            SettingsWindowView(manager: manager)
                .background(WindowAccessor { window in
                    configureSettingsWindow(window)
                })
                .onAppear {
                    WindowPolicyCoordinator.shared.markWindowVisible()
                }
                .onDisappear {
                    WindowPolicyCoordinator.shared.reevaluateActivationPolicy()
                }
        }

        // 4. First-Run Onboarding Window (760×566, non-resizable, titlebar-only)
        Window("欢迎使用 WxDbSync", id: "onboarding") {
            OnboardingWindowView(
                manager: manager,
                onDismiss: {
                    dismissWindow(id: "onboarding")
                    WindowPolicyCoordinator.shared.reevaluateActivationPolicy()
                }
            )
            .background(WindowAccessor { window in
                configureOnboardingWindow(window)
            })
            .onAppear {
                WindowPolicyCoordinator.shared.markWindowVisible()
            }
            .onDisappear {
                WindowPolicyCoordinator.shared.reevaluateActivationPolicy()
            }
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
        .defaultPosition(.center)
    }

    // MARK: - Scene Presentation Helpers

    private func wireAppDelegate() {
        appDelegate.onReopenMainWindow = { [openWindow] in
            WindowPolicyCoordinator.shared.markWindowVisible()
            openWindow(id: "main")
            NSApp.activate(ignoringOtherApps: true)
        }
    }

    private func presentMainWindow() {
        WindowPolicyCoordinator.shared.markWindowVisible()
        openWindow(id: "main")
        NSApp.activate(ignoringOtherApps: true)
    }

    private func presentSettings(tab: SettingsTab?) {
        if let tab {
            manager.selectedSettingsTab = tab
        }
        WindowPolicyCoordinator.shared.markWindowVisible()
        openSettings()
        NSApp.activate(ignoringOtherApps: true)
    }

    private func presentOnboarding() {
        WindowPolicyCoordinator.shared.markWindowVisible()
        openWindow(id: "onboarding")
        NSApp.activate(ignoringOtherApps: true)
    }

    // MARK: - AppKit Window Refinements

    private func configureMainWindow(_ window: NSWindow) {
        window.titleVisibility = .hidden
        window.titlebarAppearsTransparent = true
        window.isMovableByWindowBackground = false
        window.tabbingMode = .disallowed
        WindowPolicyCoordinator.shared.track(window: window)
    }

    private func configureSettingsWindow(_ window: NSWindow) {
        window.standardWindowButton(.miniaturizeButton)?.isEnabled = false
        window.standardWindowButton(.zoomButton)?.isEnabled = false
        window.styleMask.remove(.resizable)
        WindowPolicyCoordinator.shared.track(window: window)
    }

    private func configureOnboardingWindow(_ window: NSWindow) {
        window.titleVisibility = .hidden
        window.titlebarAppearsTransparent = true
        window.standardWindowButton(.miniaturizeButton)?.isEnabled = false
        window.standardWindowButton(.zoomButton)?.isEnabled = false
        window.styleMask.remove(.resizable)
        window.isMovableByWindowBackground = true
        WindowPolicyCoordinator.shared.track(window: window)
    }
}

// MARK: - AppDelegate & Menu Bar Agent Activation Policy

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    var onReopenMainWindow: (() -> Void)?

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Start as menu bar agent; switch to .regular whenever a standard window opens.
        if NSApp.activationPolicy() != .accessory {
            NSApp.setActivationPolicy(.accessory)
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag {
            onReopenMainWindow?()
        } else {
            NSApp.activate(ignoringOtherApps: true)
        }
        return true
    }
}

@MainActor
final class WindowPolicyCoordinator {
    static let shared = WindowPolicyCoordinator()

    private var trackedWindowNumbers: Set<Int> = []
    private var observedWindowNumbers: Set<Int> = []

    func track(window: NSWindow) {
        let num = window.windowNumber
        trackedWindowNumbers.insert(num)
        if !observedWindowNumbers.contains(num) {
            observedWindowNumbers.insert(num)
            NotificationCenter.default.addObserver(
                forName: NSWindow.willCloseNotification,
                object: window,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.trackedWindowNumbers.remove(num)
                    self?.observedWindowNumbers.remove(num)
                    DispatchQueue.main.async {
                        self?.reevaluateActivationPolicy()
                    }
                }
            }
        }
        markWindowVisible()
    }

    func markWindowVisible() {
        if NSApp.activationPolicy() != .regular {
            NSApp.setActivationPolicy(.regular)
        }
    }

    func reevaluateActivationPolicy() {
        let hasVisibleAppWindow = NSApp.windows.contains { win in
            guard win.isVisible, !win.isMiniaturized else { return false }
            if win is NSPanel { return false }
            let className = NSStringFromClass(type(of: win))
            if className.contains("StatusBar") || className.contains("MenuBarExtra") || className.contains("Popover") {
                return false
            }
            return trackedWindowNumbers.contains(win.windowNumber) || win.canBecomeMain
        }

        if hasVisibleAppWindow {
            if NSApp.activationPolicy() != .regular {
                NSApp.setActivationPolicy(.regular)
            }
        } else {
            if NSApp.activationPolicy() != .accessory {
                NSApp.setActivationPolicy(.accessory)
            }
        }
    }
}

/// Lightweight helper to access the hosting `NSWindow` for macOS window chrome tuning.
private struct WindowAccessor: NSViewRepresentable {
    let configure: (NSWindow) -> Void

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        DispatchQueue.main.async {
            if let window = view.window {
                configure(window)
            }
        }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        DispatchQueue.main.async {
            if let window = nsView.window {
                configure(window)
            }
        }
    }
}
