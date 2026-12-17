import AppKit
import SwiftUI

@main
struct WxDbSyncApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var manager = SyncManager()
    @State private var checkedInitialSetup = false
    @Environment(\.openWindow) private var openWindow
    @Environment(\.dismissWindow) private var dismissWindow
    @Environment(\.openSettings) private var openSettings

    var body: some Scene {
        Window("WxDbSync", id: "main") {
            MainWindowView(
                manager: manager,
                openSettingsServer: {
                    manager.selectedSettingsTab = .server
                    openSettings()
                },
                openOnboarding: { openWindow(id: "onboarding") }
            )
            .frame(minWidth: 960, minHeight: 640)
            .background(WindowAccessor { window in
                window.tabbingMode = .disallowed
            })
            .onAppear {
                appDelegate.reopenMainWindow = { [openWindow] in openWindow(id: "main") }
            }
            .task {
                guard !checkedInitialSetup else { return }
                checkedInitialSetup = true
                if manager.shouldPresentOnboardingOnLaunch {
                    openWindow(id: "onboarding")
                }
            }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1280, height: 760)
        .commands {
            CommandGroup(after: .newItem) {
                Button("打开主窗口") {
                    openWindow(id: "main")
                }
                .keyboardShortcut("o", modifiers: .command)

                Button("立即同步") {
                    manager.triggerSyncNow(trigger: .manual)
                }
                .keyboardShortcut("r", modifiers: .command)
                .disabled(manager.isSyncing || manager.appHealth.isSetupRequired)
            }
        }

        Settings {
            SettingsWindowView(manager: manager)
        }

        Window("欢迎使用 WxDbSync", id: "onboarding") {
            OnboardingWindowView(
                manager: manager,
                onDismiss: { dismissWindow(id: "onboarding") }
            )
            .background(WindowAccessor { window in
                window.isMovableByWindowBackground = true
            })
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
        .defaultPosition(.center)
        .defaultLaunchBehavior(.suppressed)
        .restorationBehavior(.disabled)
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    var reopenMainWindow: (() -> Void)?

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows {
            reopenMainWindow?()
        }
        return true
    }
}

private struct WindowAccessor: NSViewRepresentable {
    let configure: (NSWindow) -> Void

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        configureWhenAttached(view)
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        configureWhenAttached(nsView)
    }

    private func configureWhenAttached(_ view: NSView) {
        DispatchQueue.main.async {
            if let window = view.window {
                configure(window)
            }
        }
    }
}
