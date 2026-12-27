import SwiftUI

/// Diagnostics page implementing HANDOFF §4.7:
/// - Does NOT scroll as a whole page; top 2 equal-width checklists + bottom log box filling remaining height
/// - Progressive row-by-row running states ("检查中" / "等待")
/// - Log viewer with segmented filter (`全部` / `错误 N`), copy-filtered feedback ("已拷贝" 1.5s), and selectable monospace rows
struct DiagnosticsPage: View {
    @Bindable var manager: SyncManager
    @State private var copiedFeedback = false
    @Environment(\.colorSchemeContrast) private var contrast

    struct CheckRowModel: Identifiable, Equatable {
        let id: String
        let name: String
        let value: String
        let state: CheckIconState
        let note: String?
        let monospacedNote: Bool
    }

    private var errorLogCount: Int {
        manager.logEntries.filter { $0.level == .error }.count
    }

    private var displayedLogs: [LogEntry] {
        switch manager.diagnosticsLogFilter {
        case .all:
            manager.logEntries
        case .errorsOnly:
            manager.logEntries.filter { $0.level == .error }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .top, spacing: DS.columnGap) {
                doctorSection
                serverSection
            }
            .fixedSize(horizontal: false, vertical: true)

            logsSection
                .padding(.top, 26)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        }
    }

    // MARK: - Left Checklist: Read-only WeChat Self-Check

    private var doctorSection: some View {
        let rows = doctorRows
        return VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                Text("微信只读自检")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)
                if !manager.isRunningDoctor, let dt = manager.lastDoctorDate {
                    Text(Format.hms(dt))
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                }
                Spacer()
                Button("运行自检") {
                    manager.runDoctor()
                }
                .buttonStyle(WxCapsuleButtonStyle(prominent: false, small: true))
                .disabled(manager.isRunningDoctor)
            }
            .frame(minHeight: 26)
            .padding(.bottom, 8)

            WxGroupBox {
                VStack(spacing: 0) {
                    ForEach(Array(rows.enumerated()), id: \.element.id) { idx, row in
                        if idx > 0 {
                            WxDivider()
                        }
                        checkRowView(row)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)
            }
            .frame(maxHeight: .infinity, alignment: .top)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var doctorRows: [CheckRowModel] {
        Self.makeDoctorRows(for: manager)
    }

    @MainActor
    static func makeDoctorRows(for manager: SyncManager) -> [CheckRowModel] {
        if manager.doctorRunningStep != nil {
            return [
                CheckRowModel(id: "sql", name: "SQLCipher 数据库解密", value: "检查中", state: .running, note: nil, monospacedNote: true),
                CheckRowModel(id: "v2", name: "图片 V2 AES 密钥", value: "等待", state: .skipped, note: nil, monospacedNote: false),
                CheckRowModel(id: "xor", name: "XOR 尾字节", value: "等待", state: .skipped, note: nil, monospacedNote: false),
                CheckRowModel(id: "fda", name: "完全磁盘访问", value: "等待", state: .skipped, note: nil, monospacedNote: false),
            ]
        }

        let doc = manager.doctorReport
        let sqlFailed = manager.doctorError != nil
            || (doc != nil && (doc!.shards_decrypted < doc!.shards_found || !doc!.errors.isEmpty))
        let sqlVal: String = {
            if let doc { return "\(doc.shards_decrypted) / \(doc.shards_found)" }
            if manager.doctorError != nil { return "失败" }
            return "未检查"
        }()
        let sqlNote: String? = {
            if let err = manager.doctorError, !err.isEmpty { return err }
            guard let doc else { return nil }
            let nonEmpty = doc.errors
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
            if nonEmpty.isEmpty {
                return doc.shards_decrypted < doc.shards_found
                    ? "有 \(doc.shards_found - doc.shards_decrypted) 个分片未能解密，请检查钥匙串密钥"
                    : nil
            }
            if nonEmpty.count == 1 {
                return nonEmpty[0]
            }
            if nonEmpty.count == 2 {
                return nonEmpty.joined(separator: "\n")
            }
            return "\(nonEmpty[0])\n\(nonEmpty[1])（另有 \(nonEmpty.count - 2) 项错误，详见日志）"
        }()
        let sqlState: CheckIconState = (doc == nil && manager.doctorError == nil) ? .skipped : (sqlFailed ? .bad : .ok)

        let v2Val: String = doc == nil ? "未检查" : (doc!.v2_key_detected ? "已发现" : "未找到")
        let v2State: CheckIconState = doc == nil ? .skipped : (doc!.v2_key_detected ? .ok : .bad)
        let v2Note: String? = (doc != nil && !doc!.v2_key_detected)
            ? "未能提取图片 V2 AES 密钥，部分新版图片可能无法解密"
            : nil

        let xorOK = doc?.hasValidXorTailKey ?? false
        let xorVal: String = doc == nil ? "未检查" : (xorOK ? "正常" : "未找到")
        let xorState: CheckIconState = doc == nil ? .skipped : (xorOK ? .ok : .bad)
        let xorNote: String? = (doc != nil && !xorOK)
            ? "未检测到图片 XOR 尾字节，部分非 JPEG 图片可能无法解码"
            : nil

        let fdaVal = manager.hasFullDiskAccess ? "已授权" : "未授权"
        let fdaState: CheckIconState = manager.hasFullDiskAccess ? .ok : .bad
        let fdaNote: String? = manager.hasFullDiskAccess
            ? nil
            : "前往「系统设置 › 隐私与安全性 › 完全磁盘访问权限」允许 WxDbSync"

        return [
            CheckRowModel(id: "sql", name: "SQLCipher 数据库解密", value: sqlVal, state: sqlState, note: sqlFailed ? sqlNote : nil, monospacedNote: true),
            CheckRowModel(id: "v2", name: "图片 V2 AES 密钥", value: v2Val, state: v2State, note: v2Note, monospacedNote: false),
            CheckRowModel(id: "xor", name: "XOR 尾字节", value: xorVal, state: xorState, note: xorNote, monospacedNote: false),
            CheckRowModel(id: "fda", name: "完全磁盘访问", value: fdaVal, state: fdaState, note: fdaNote, monospacedNote: false),
        ]
    }

    // MARK: - Right Checklist: Server Connection

    private var serverSection: some View {
        let rows = connectionRows
        return VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                Text("服务器连接")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)
                if !manager.isCheckingConnection, let dt = manager.lastConnectionCheckDate ?? manager.lastRemoteRefreshDate {
                    Text(Format.hms(dt))
                        .font(.system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .monospacedDigit()
                }
                Spacer()
                Button("测试连接") {
                    manager.runDiagnosticsConnectionCheck()
                }
                .buttonStyle(WxCapsuleButtonStyle(prominent: false, small: true))
                .disabled(manager.isCheckingConnection || manager.isTestingAPI)
            }
            .frame(minHeight: 26)
            .padding(.bottom, 8)

            WxGroupBox {
                VStack(spacing: 0) {
                    ForEach(Array(rows.enumerated()), id: \.element.id) { idx, row in
                        if idx > 0 {
                            WxDivider()
                        }
                        checkRowView(row)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)
            }
            .frame(maxHeight: .infinity, alignment: .top)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var connectionRows: [CheckRowModel] {
        Self.makeConnectionRows(for: manager)
    }

    @MainActor
    static func makeConnectionRows(for manager: SyncManager) -> [CheckRowModel] {
        // Derive directly from underlying connectivity/auth signals so syncing/setup never masks errors.
        let offlineReason = manager.detectedOfflineReason
        let authCode = manager.detectedAuthErrorCode
        let isOffline = offlineReason != nil
        let isAuth401 = !isOffline && authCode == 401
        let is503 = !isOffline && authCode == 503
        let isReachable = !isOffline && (manager.remoteLatencyMs != nil || manager.remoteStatus != nil || isAuth401 || is503)

        let hostVal: String = isOffline
            ? (offlineReason ?? "连接超时")
            : (manager.remoteLatencyMs.map { "\($0) ms" } ?? (isReachable ? "可达" : "未检查"))
        let hostState: CheckIconState = isOffline
            ? .bad
            : (isReachable ? .ok : .skipped)
        let hostNote: String? = isOffline ? "检查网络，或确认服务器正在运行" : nil

        // When HTTP 503 (sync disabled) is returned, token auth is skipped on the server.
        let tokenVal: String = {
            if isOffline || is503 { return "未检查" }
            if isAuth401 { return "401 无效" }
            if manager.remoteStatus != nil { return "有效" }
            return "未检查"
        }()
        let tokenState: CheckIconState = {
            if isOffline || is503 { return .skipped }
            if isAuth401 { return .bad }
            if manager.remoteStatus != nil { return .ok }
            return .skipped
        }()
        let tokenNote: String? = isAuth401 ? "已在服务器吊销，或输入有误" : nil

        let apiVal: String = {
            if isOffline || isAuth401 { return "未检查" }
            if is503 { return "503 未开启" }
            if manager.remoteStatus != nil { return "已开启" }
            return "未检查"
        }()
        let apiState: CheckIconState = {
            if isOffline || isAuth401 { return .skipped }
            if is503 { return .bad }
            if manager.remoteStatus != nil { return .ok }
            return .skipped
        }()
        let apiNote: String? = is503 ? "在服务器配置 WX_DB_SYNC_TOKEN 后重启" : nil

        let baseRows = [
            CheckRowModel(id: "host", name: manager.config.serverHostDisplay, value: hostVal, state: hostState, note: hostNote, monospacedNote: false),
            CheckRowModel(id: "token", name: "Sync Token", value: tokenVal, state: tokenState, note: tokenNote, monospacedNote: false),
            CheckRowModel(id: "api", name: "同步接口", value: apiVal, state: apiState, note: apiNote, monospacedNote: false),
        ]

        let resolvedCheckRows: [CheckRowModel]
        if let running = manager.connectionRunningStep {
            let clampedRunning = max(0, min(running, baseRows.count - 1))
            let earlierFailed = baseRows.prefix(clampedRunning).contains { $0.state == .bad }
            if earlierFailed {
                resolvedCheckRows = baseRows
            } else {
                resolvedCheckRows = baseRows.enumerated().map { idx, row in
                    if idx > clampedRunning {
                        return CheckRowModel(id: row.id, name: row.name, value: "等待", state: .skipped, note: nil, monospacedNote: false)
                    }
                    if idx == clampedRunning {
                        return CheckRowModel(id: row.id, name: row.name, value: "检查中", state: .running, note: nil, monospacedNote: false)
                    }
                    return row
                }
            }
        } else {
            resolvedCheckRows = baseRows
        }

        let lastPushDate = manager.lastSuccessfulPushDate
        let pushVal = lastPushDate.map { Format.hms($0) } ?? "尚未推送"
        let pushState: CheckIconState = lastPushDate != nil ? .ok : .skipped
        let lastPushRow = CheckRowModel(id: "last-push", name: "上次成功推送", value: pushVal, state: pushState, note: nil, monospacedNote: false)

        return resolvedCheckRows + [lastPushRow]
    }

    private func checkRowView(_ row: CheckRowModel) -> some View {
        HStack(alignment: .top, spacing: 12) {
            WxCheckDot(state: row.state, size: 18)

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 12) {
                    Text(row.name)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 8)
                    Text(row.value)
                        .font(.system(size: 13, weight: row.state == .bad ? .semibold : .regular))
                        .foregroundStyle(row.state == .bad ? DS.redText : DS.secondaryLabel)
                        .monospacedDigit()
                        .lineLimit(1)
                }

                if let note = row.note, !note.isEmpty {
                    Text(note)
                        .font(row.monospacedNote ? .system(size: 12, design: .monospaced) : .system(size: 12))
                        .foregroundStyle(DS.secondaryLabel)
                        .lineLimit(3)
                        .textSelection(.enabled)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.vertical, 11)
    }

    // MARK: - Bottom Running Logs (Fills Remaining Window Height)

    private var logsSection: some View {
        let shape = RoundedRectangle(cornerRadius: DS.groupRadius, style: .continuous)

        return VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                Text("运行日志")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.primary)

                WxSegmentedPicker(
                    options: [
                        WxSegmentOption(value: DiagnosticsLogFilter.all, label: "全部"),
                        WxSegmentOption(value: DiagnosticsLogFilter.errorsOnly, label: "错误 \(errorLogCount)"),
                    ],
                    selection: $manager.diagnosticsLogFilter,
                    accessibilityLabelText: "筛选日志"
                )

                Spacer()

                HStack(spacing: 12) {
                    Button {
                        manager.copyLogsToPasteboard(onlyErrors: manager.diagnosticsLogFilter == .errorsOnly)
                        copiedFeedback = true
                        Task {
                            try? await Task.sleep(for: .seconds(1.5))
                            copiedFeedback = false
                        }
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: copiedFeedback ? "checkmark" : "doc.on.doc")
                                .font(.system(size: 11, weight: .medium))
                                .frame(width: 12)
                            ZStack {
                                Text("已拷贝").opacity(0)
                                Text(copiedFeedback ? "已拷贝" : "拷贝")
                            }
                        }
                    }
                    .buttonStyle(WxCapsuleButtonStyle(prominent: false, small: true))
                    .disabled(displayedLogs.isEmpty)

                    Button {
                        manager.clearLogs()
                    } label: {
                        HStack(spacing: 6) {
                            Image(systemName: "trash")
                                .font(.system(size: 11, weight: .medium))
                            Text("清空")
                        }
                    }
                    .buttonStyle(WxCapsuleButtonStyle(prominent: false, small: true))
                    .disabled(manager.logEntries.isEmpty)
                }
            }
            .frame(minHeight: 26)
            .padding(.bottom, 8)

            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if displayedLogs.isEmpty {
                        Text("没有日志")
                            .font(.system(size: 12, design: .monospaced))
                            .foregroundStyle(DS.secondaryLabel)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 2)
                    } else {
                        ForEach(displayedLogs) { entry in
                            HStack(alignment: .top, spacing: 14) {
                                Text(Format.hmsMillis(entry.timestamp))
                                    .foregroundStyle(DS.secondaryLabel)
                                    .frame(width: 94, alignment: .leading)

                                Text(entry.level.rawValue)
                                    .fontWeight(entry.level == .info ? .regular : .bold)
                                    .foregroundStyle(levelColor(entry.level))
                                    .frame(width: 42, alignment: .leading)

                                Text(entry.module)
                                    .foregroundStyle(DS.secondaryLabel)
                                    .frame(width: 48, alignment: .leading)

                                Text(entry.message)
                                    .foregroundStyle(.primary)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                            .font(.system(size: 12, design: .monospaced))
                            .lineSpacing(4)
                            .padding(.horizontal, 16)
                            .padding(.vertical, 2)
                            .background(entry.level == .error ? DS.redTint : Color.clear, in: Rectangle())
                        }
                    }
                }
                .padding(.vertical, 10)
                .textSelection(.enabled)
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(DS.groupFill, in: shape)
            .clipShape(shape)
            .overlay {
                if contrast == .increased {
                    shape.strokeBorder(DS.highContrastBorder, lineWidth: 1)
                }
            }
            .accessibilityLabel("日志内容")
        }
    }

    private func levelColor(_ level: LogLevel) -> Color {
        switch level {
        case .info: DS.secondaryLabel
        case .warn: DS.orangeText
        case .error: DS.redText
        }
    }
}
