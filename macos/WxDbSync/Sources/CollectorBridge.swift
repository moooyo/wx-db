import Foundation
import OSLog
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
    var pureMemoryMode: Bool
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
        pureMemoryMode: Bool? = nil,
        keyHex: String? = nil,
        pollMs: Int = 250,
        idlePollMs: Int = 30_000
    ) {
        self.wechatDir = config.wechatDir.trimmingCharacters(in: .whitespacesAndNewlines)
        self.wxid = config.wxid.trimmingCharacters(in: .whitespacesAndNewlines)
        self.account = config.account.trimmingCharacters(in: .whitespacesAndNewlines)
        self.keyHex = keyHex
        self.serverURL = config.apiBaseURL.trimmingCharacters(in: .whitespacesAndNewlines)
        self.syncToken = syncToken.trimmingCharacters(in: .whitespacesAndNewlines)
        self.spoolDir = config.spoolDir
        self.pureMemoryMode = pureMemoryMode ?? config.pureMemoryMode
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
    let onProgress: @Sendable (CollectorProgressUpdate) -> Void
    let onExited: @Sendable (String?) -> Void

    init(
        onLog: @escaping @Sendable (LogLevel, String, String) -> Void,
        onStatus: @escaping @Sendable (WatchStatusLine) -> Void,
        onProgress: @escaping @Sendable (CollectorProgressUpdate) -> Void = { _ in },
        onExited: @escaping @Sendable (String?) -> Void
    ) {
        self.onLog = onLog
        self.onStatus = onStatus
        self.onProgress = onProgress
        self.onExited = onExited
    }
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
    func syncNow() async throws -> SyncReport
    func doctor() async throws -> DoctorReport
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
        onLog: (@Sendable (LogLevel, String, String) -> Void)?,
        onProgress: (@Sendable (CollectorProgressUpdate) -> Void)?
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
        onLog: (@Sendable (LogLevel, String, String) -> Void)?,
        onProgress: (@Sendable (CollectorProgressUpdate) -> Void)?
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
private let collectorBridgeLogger = Logger(subsystem: "com.wx-db.sync", category: "CollectorBridge")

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
        switch ffiErr {
        case .InvalidConfig(let message),
             .KeyError(let message),
             .RuntimeError(let message):
            return .collectorFailed(message)
        }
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
        pureMemoryMode: cfg.pureMemoryMode,
        spoolMaxRamMb: UInt32(max(4, cfg.maxMemoryMiB)),
        spillAfterSecs: UInt64(max(5, cfg.spillAfterSeconds)),
        flushSecs: UInt64(max(1, cfg.flushSeconds)),
        catchupIntervalSecs: UInt64(max(0, cfg.catchupIntervalSeconds)),
        pollMs: UInt64(max(50, cfg.pollMs)),
        idlePollMs: UInt64(max(50, cfg.idlePollMs))
    )
}

private func toProgressUpdate(_ p: CollectorSyncProgress) -> CollectorProgressUpdate {
    let stage: SyncStepStage = switch p.stage {
    case .cursor: .cursor
    case .extract: .extract
    case .media: .media
    case .batches: .batches
    case .ack: .ack
    }
    return CollectorProgressUpdate(
        isBackfill: p.mode == .backfill,
        stage: stage,
        fraction: p.fraction,
        trackedTables: Int(p.trackedTables),
        completedShards: Int(p.completedShards),
        totalShards: Int(p.totalShards),
        extractedRecords: Int(clamping: p.extractedRecords),
        completedMedia: Int(p.completedMedia),
        totalMedia: Int(p.totalMedia),
        uploadedMediaBytes: Int64(clamping: p.uploadedMediaBytes),
        totalMediaBytes: Int64(clamping: p.totalMediaBytes),
        completedBatches: Int(p.completedBatches),
        totalBatches: Int(p.totalBatches)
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
        do {
            let status = try decodeCollectorJSON(statusJson, as: WatchStatusLine.self)
            callbacks.onStatus(status)
        } catch {
            collectorBridgeLogger.error(
                "Failed to decode WatchStatusLine JSON: \(error.localizedDescription, privacy: .public)"
            )
            callbacks.onLog(.warn, "watch", "状态消息解析失败：\(error.localizedDescription)")
        }
    }

    func onSyncProgress(progress: CollectorSyncProgress) {
        callbacks.onProgress(toProgressUpdate(progress))
    }

    func onWatchExited(errorMessage: String?) {
        callbacks.onExited(errorMessage)
    }
}

private final class UniFFISyncCallbackAdapter: CollectorCallback, @unchecked Sendable {
    private let onLogHandler: (@Sendable (LogLevel, String, String) -> Void)?
    private let onProgressHandler: (@Sendable (CollectorProgressUpdate) -> Void)?

    init(
        onLog: (@Sendable (LogLevel, String, String) -> Void)?,
        onProgress: (@Sendable (CollectorProgressUpdate) -> Void)?
    ) {
        self.onLogHandler = onLog
        self.onProgressHandler = onProgress
    }

    func onLog(level: String, module: String, message: String) {
        onLogHandler?(parseCollectorLogLevel(level), module, message)
    }

    func onWatchStatus(statusJson: String) {}

    func onSyncProgress(progress: CollectorSyncProgress) {
        onProgressHandler?(toProgressUpdate(progress))
    }

    func onWatchExited(errorMessage: String?) {}
}

private final class UniFFIWatcherHandle: CollectorWatcherHandle, @unchecked Sendable {
    private let inner: CollectorWatcher

    init(inner: CollectorWatcher) {
        self.inner = inner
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

    func stop(waitForExit: Bool) {
        inner.stop(waitTimeoutMs: waitForExit ? 1_500 : 0)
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
        onLog: (@Sendable (LogLevel, String, String) -> Void)?,
        onProgress: (@Sendable (CollectorProgressUpdate) -> Void)?
    ) async throws -> SyncReport {
        let ffiConfig = toFFIConfig(config)
        let cb: CollectorCallback? = (onLog != nil || onProgress != nil)
            ? UniFFISyncCallbackAdapter(onLog: onLog, onProgress: onProgress)
            : nil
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
