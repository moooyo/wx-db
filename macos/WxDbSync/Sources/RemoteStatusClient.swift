import Foundation

/// Non-destructive HTTPS client for probing `GET /api/sync/status` on the remote `wx-db` server.
enum RemoteStatusClient {
    private static func formatTime(_ date: Date) -> String {
        let fmt = DateFormatter()
        fmt.dateFormat = "HH:mm:ss"
        return fmt.string(from: date)
    }

    static func testConnection(baseURL: String, token: String) async -> ConnectionTestResult {
        let testedAt = Date()
        let timeStr = formatTime(testedAt)
        let base = baseURL
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard !base.isEmpty, let url = URL(string: "\(base)/api/sync/status") else {
            return ConnectionTestResult(
                succeeded: false,
                httpStatus: nil,
                latencyMs: nil,
                title: "无效的服务器地址",
                subtitle: "请填写完整的 http:// 或 https:// 地址 · \(timeStr)",
                testedAt: testedAt,
                remoteStatus: nil
            )
        }

        var req = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 10)
        let tok = token.trimmingCharacters(in: .whitespacesAndNewlines)
        if !tok.isEmpty {
            req.setValue("Bearer \(tok)", forHTTPHeaderField: "Authorization")
        }

        let start = Date()
        do {
            let (data, resp) = try await URLSession.shared.data(for: req)
            let elapsed = Int(Date().timeIntervalSince(start) * 1000)
            guard let http = resp as? HTTPURLResponse else {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: nil,
                    latencyMs: elapsed,
                    title: "非 HTTP 响应",
                    subtitle: "请检查服务器地址是否指向 wx-db 归档服务 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            if http.statusCode == 503 {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 503,
                    latencyMs: elapsed,
                    title: "503 · 服务端未开启同步接口",
                    subtitle: "请在服务端环境变量中配置 WX_DB_SYNC_TOKEN 后重试 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            if http.statusCode == 401 {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: 401,
                    latencyMs: elapsed,
                    title: "401 · Token 无效或已吊销",
                    subtitle: "服务端拒绝了这个 Token，请在服务端重新生成后粘贴 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            guard (200 ..< 300).contains(http.statusCode) else {
                return ConnectionTestResult(
                    succeeded: false,
                    httpStatus: http.statusCode,
                    latencyMs: elapsed,
                    title: "HTTP \(http.statusCode) · 服务异常",
                    subtitle: "请检查归档服务端日志并稍后重试 · \(timeStr)",
                    testedAt: testedAt,
                    remoteStatus: nil
                )
            }
            let decoded = try JSONDecoder().decode(RemoteStatus.self, from: data)
            return ConnectionTestResult(
                succeeded: true,
                httpStatus: http.statusCode,
                latencyMs: elapsed,
                title: "连接成功 · \(elapsed) ms",
                subtitle: "服务端同步接口已开启 · \(timeStr) 测试",
                testedAt: testedAt,
                remoteStatus: decoded
            )
        } catch {
            let nsErr = error as NSError
            let isTimeout = nsErr.code == NSURLErrorTimedOut
            return ConnectionTestResult(
                succeeded: false,
                httpStatus: nil,
                latencyMs: nil,
                title: isTimeout ? "网络超时" : "连接失败",
                subtitle: isTimeout
                    ? "10 秒内未收到服务端响应，请检查网络或服务器地址 · \(timeStr)"
                    : "\(error.localizedDescription) · \(timeStr)",
                testedAt: testedAt,
                remoteStatus: nil
            )
        }
    }
}
