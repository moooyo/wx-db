import Foundation
import ServiceManagement

/// Manages macOS login item registration via `SMAppService`.
enum LoginItemService {
    static func isInstalled() -> Bool {
        let status = SMAppService.mainApp.status
        return status == .enabled || status == .requiresApproval
    }

    struct ToggleOutcome: Sendable {
        let enabled: Bool
        let logLevel: LogLevel
        let logMessage: String
    }

    static func setEnabled(_ enabled: Bool) -> ToggleOutcome {
        let service = SMAppService.mainApp

        do {
            if enabled {
                try service.register()
                let installed = service.status == .enabled || service.status == .requiresApproval
                return ToggleOutcome(
                    enabled: installed,
                    logLevel: .info,
                    logMessage: "已通过 macOS 系统登录项启用开机自启"
                )
            } else {
                if service.status == .enabled || service.status == .requiresApproval {
                    try service.unregister()
                }
                return ToggleOutcome(
                    enabled: false,
                    logLevel: .info,
                    logMessage: "已关闭 WxDbSync 开机自启"
                )
            }
        } catch {
            return ToggleOutcome(
                enabled: isInstalled(),
                logLevel: .warn,
                logMessage: "切换开机自启失败：\(error.localizedDescription)"
            )
        }
    }

    static func detectWeChatVersion() -> String? {
        let candidates = [
            "/Applications/WeChat.app/Contents/Info.plist",
            "\(FileManager.default.homeDirectoryForCurrentUser.path)/Applications/WeChat.app/Contents/Info.plist",
        ]
        for path in candidates {
            if let dict = NSDictionary(contentsOfFile: path),
               let version = dict["CFBundleShortVersionString"] as? String,
               !version.isEmpty
            {
                return version
            }
        }
        return nil
    }
}
