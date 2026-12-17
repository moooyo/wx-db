import Foundation
#if canImport(wx_collector_ffiFFI)
import wx_collector_ffiFFI
#endif

/// Configuration passed into the embedded Rust `wx-collector` engine.
struct CollectorRunConfig: Equatable, Sendable {
    let wechatDir: String
    let wxid: String
    let account: String
    let keyHex: String?
    let serverURL: String
    let syncToken: String
    let spoolDir: String
    let maxMemoryMiB: Int
    let spillAfterSeconds: Int
    let flushSeconds: Int
    let catchupIntervalSeconds: Int
    let pollMs: Int
    let idlePollMs: Int

    init(
        from config: AppConfig,
        syncToken: String,
        catchupIntervalSeconds: Int,
        keyHex: String? = nil,
        pollMs: Int = 250,
        idlePollMs: Int = 5_000
    ) {
        self.wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        self.wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        self.account = config.account.trimmingCharacters(in: .whitespacesAndNewlines)
        self.keyHex = keyHex
        self.serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        self.syncToken = syncToken.trimmingCharacters(in: .whitespacesAndNewlines)
        self.spoolDir = config.spoolDir
        self.maxMemoryMiB = max(4, config.maxMemorySpoolMiB)
        self.spillAfterSeconds = max(5, config.spillAfterSeconds)
        self.flushSeconds = max(1, config.flushIntervalSeconds)
        self.catchupIntervalSeconds = max(0, catchupIntervalSeconds)
        self.pollMs = max(50, pollMs)
        self.idlePollMs = max(50, idlePollMs)
    }
}

/// Callbacks delivered from the background Rust watcher runtime.
struct CollectorWatchCallbacks: Sendable {
    let onLog: @Sendable (LogLevel, String, String) -> Void
    let onStatus: @Sendable (WatchStatusLine) -> Void
    let onExited: @Sendable (String?) -> Void
}

/// Errors surfaced by the in-process collector bridge.
enum CollectorBridgeError: LocalizedError, Sendable {
    case backendUnavailable
    case decodeFailed(String)
    case collectorFailed(String)

    var errorDescription: String? {
        switch self {
        case .backendUnavailable:
            return "嵌入式采集引擎未链接（请通过 build.sh 构建完整应用）"
        case .decodeFailed(let detail):
            return "解析采集引擎结果失败：\(detail)"
        case .collectorFailed(let message):
            return message
        }
    }
}

/// Handle to a running in-process real-time WeChat WAL watcher.
protocol CollectorWatcherHandle: AnyObject, Sendable {
    func status() async throws -> WatchStatusLine
    func syncNow() async throws -> SyncReport
    func doctor() async throws -> DoctorReport
    func flush() async throws -> WatchFlushOutcome
    func stop(waitForExit: Bool)
}

/// Abstraction over the embedded Rust `wx-collector-ffi` library so `SyncManager` can be tested
/// deterministically without spawning child processes or touching live WeChat databases.
protocol CollectorBackend: Sendable {
    func runDoctor(
        wechatDir: String,
        wxid: String,
        account: String,
        keyHex: String?
    ) async throws -> DoctorReport

    func runSyncOnce(
        config: CollectorRunConfig,
        onLog: (@Sendable (LogLevel, String, String) -> Void)?
    ) async throws -> SyncReport

    func startWatcher(
        config: CollectorRunConfig,
        callbacks: CollectorWatchCallbacks
    ) async throws -> any CollectorWatcherHandle
}

func makeDefaultCollectorBackend() -> any CollectorBackend {
    #if canImport(wx_collector_ffiFFI)
    return UniFFICollectorBackend()
    #else
    return UnavailableCollectorBackend()
    #endif
}

private struct UnavailableCollectorBackend: CollectorBackend {
    func runDoctor(
        wechatDir: String,
        wxid: String,
        account: String,
        keyHex: String?
    ) async throws -> DoctorReport {
        throw CollectorBridgeError.backendUnavailable
    }

    func runSyncOnce(
        config: CollectorRunConfig,
        onLog: (@Sendable (LogLevel, String, String) -> Void)?
    ) async throws -> SyncReport {
        throw CollectorBridgeError.backendUnavailable
    }

    func startWatcher(
        config: CollectorRunConfig,
        callbacks: CollectorWatchCallbacks
    ) async throws -> any CollectorWatcherHandle {
        throw CollectorBridgeError.backendUnavailable
    }
}

#if canImport(wx_collector_ffiFFI)
private func decodeCollectorJSON<T: Decodable>(_ raw: String, as type: T.Type) throws -> T {
    guard let data = raw.data(using: .utf8) else {
        throw CollectorBridgeError.decodeFailed("non-UTF-8 JSON payload")
    }
    do {
        return try JSONDecoder().decode(type, from: data)
    } catch {
        throw CollectorBridgeError.decodeFailed(error.localizedDescription)
    }
}

private func parseCollectorLogLevel(_ raw: String) -> LogLevel {
    switch raw.uppercased() {
    case "ERROR": return .error
    case "WARN", "WARNING": return .warn
    default: return .info
    }
}

private func makeFFIError(_ error: Error) -> CollectorBridgeError {
    if let bridgeErr = error as? CollectorBridgeError {
        return bridgeErr
    }
    if let ffiErr = error as? CollectorFfiError {
        return .collectorFailed(ffiErr.localizedDescription)
    }
    return .collectorFailed(error.localizedDescription)
}

private func toFFIConfig(_ cfg: CollectorRunConfig) -> CollectorConfig {
    CollectorConfig(
        wechatDir: cfg.wechatDir,
        wxid: cfg.wxid,
        account: cfg.account,
        keyHex: cfg.keyHex,
        serverUrl: cfg.serverURL,
        syncToken: cfg.syncToken,
        spoolDir: cfg.spoolDir,
        spoolMaxRamMb: UInt32(max(4, cfg.maxMemoryMiB)),
        spillAfterSecs: UInt64(max(5, cfg.spillAfterSeconds)),
        flushSecs: UInt64(max(1, cfg.flushSeconds)),
        catchupIntervalSecs: UInt64(max(0, cfg.catchupIntervalSeconds)),
        pollMs: UInt64(max(50, cfg.pollMs)),
        idlePollMs: UInt64(max(50, cfg.idlePollMs))
    )
}

private final class UniFFICallbackAdapter: CollectorCallback, @unchecked Sendable {
    private let callbacks: CollectorWatchCallbacks

    init(callbacks: CollectorWatchCallbacks) {
        self.callbacks = callbacks
    }

    func onLog(level: String, module: String, message: String) {
        callbacks.onLog(parseCollectorLogLevel(level), module, message)
    }

    func onWatchStatus(statusJson: String) {
        if let status = try? decodeCollectorJSON(statusJson, as: WatchStatusLine.self) {
            callbacks.onStatus(status)
        }
    }

    func onWatchExited(errorMessage: String?) {
        callbacks.onExited(errorMessage)
    }
}

private final class UniFFISyncLogAdapter: CollectorCallback, @unchecked Sendable {
    private let onLogHandler: @Sendable (LogLevel, String, String) -> Void

    init(onLog: @escaping @Sendable (LogLevel, String, String) -> Void) {
        self.onLogHandler = onLog
    }

    func onLog(level: String, module: String, message: String) {
        onLogHandler(parseCollectorLogLevel(level), module, message)
    }

    func onWatchStatus(statusJson: String) {}
    func onWatchExited(errorMessage: String?) {}
}

private final class UniFFIWatcherHandle: CollectorWatcherHandle, @unchecked Sendable {
    private let inner: CollectorWatcher

    init(inner: CollectorWatcher) {
        self.inner = inner
    }

    func status() async throws -> WatchStatusLine {
        let watcher = inner
        return try await runOffMain {
            let json = try watcher.statusJson()
            return try decodeCollectorJSON(json, as: WatchStatusLine.self)
        }
    }

    func syncNow() async throws -> SyncReport {
        let watcher = inner
        return try await runOffMain {
            let json = try watcher.syncNowJson()
            return try decodeCollectorJSON(json, as: SyncReport.self)
        }
    }

    func doctor() async throws -> DoctorReport {
        let watcher = inner
        return try await runOffMain {
            let json = try watcher.doctorJson()
            return try decodeCollectorJSON(json, as: DoctorReport.self)
        }
    }

    func flush() async throws -> WatchFlushOutcome {
        let watcher = inner
        return try await runOffMain {
            let json = try watcher.flushJson()
            return try decodeCollectorJSON(json, as: WatchFlushOutcome.self)
        }
    }

    func stop(waitForExit: Bool) {
        inner.stop(waitTimeoutMs: waitForExit ? 4_000 : 0)
    }
}

/// Production `CollectorBackend` invoking `libwx_collector_ffi.a` directly in-process via UniFFI.
struct UniFFICollectorBackend: CollectorBackend {
    func runDoctor(
        wechatDir: String,
        wxid: String,
        account: String,
        keyHex: String?
    ) async throws -> DoctorReport {
        try await runOffMain {
            let json = try runDoctorJson(
                wechatDir: wechatDir,
                wxid: wxid,
                account: account,
                keyHex: keyHex
            )
            return try decodeCollectorJSON(json, as: DoctorReport.self)
        }
    }

    func runSyncOnce(
        config: CollectorRunConfig,
        onLog: (@Sendable (LogLevel, String, String) -> Void)?
    ) async throws -> SyncReport {
        let ffiConfig = toFFIConfig(config)
        let cb: CollectorCallback? = onLog.map { UniFFISyncLogAdapter(onLog: $0) }
        return try await runOffMain {
            let json = try runSyncOnceJson(config: ffiConfig, callback: cb)
            return try decodeCollectorJSON(json, as: SyncReport.self)
        }
    }

    func startWatcher(
        config: CollectorRunConfig,
        callbacks: CollectorWatchCallbacks
    ) async throws -> any CollectorWatcherHandle {
        let ffiConfig = toFFIConfig(config)
        let adapter = UniFFICallbackAdapter(callbacks: callbacks)
        return try await runOffMain {
            let watcher = try CollectorWatcher.start(config: ffiConfig, callback: adapter)
            return UniFFIWatcherHandle(inner: watcher)
        }
    }
}

private func runOffMain<T: Sendable>(
    _ work: @escaping @Sendable () throws -> T
) async throws -> T {
    try await withCheckedThrowingContinuation { continuation in
        DispatchQueue.global(qos: .userInitiated).async {
            do {
                continuation.resume(returning: try work())
            } catch {
                continuation.resume(throwing: makeFFIError(error))
            }
        }
    }
}
#endif
