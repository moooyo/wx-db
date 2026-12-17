import SwiftUI

struct DiagnosticsPage: View {
    enum LogFilter: Hashable {
        case all, errorsOnly
    }

    let manager: SyncManager
    @State private var logFilter: LogFilter = .all
    @State private var copiedFeedback = false

    private var errorLogCount: Int {
        manager.logEntries.filter { $0.level == .error }.count
    }

    private var displayedLogs: [LogEntry] {
        switch logFilter {
        case .all: manager.logEntries
        case .errorsOnly: manager.logEntries.filter { $0.level == .error }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            HStack(alignment: .top, spacing: DS.cardGap) {
                doctorCard
                serverConnectionCard
            }
            .fixedSize(horizontal: false, vertical: true)

            logsCard
        }
    }

    private var doctorCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 10) {
                    Text("微信只读自检")
                        .font(.headline)
                        .foregroundStyle(.primary)

                    if let dt = manager.lastDoctorDate {
                        let dur = manager.lastDoctorDuration.map { " · \(Format.durationSeconds($0))" } ?? ""
                        Text("上次运行 \(Format.hms(dt))\(dur)")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }

                    Spacer()

                    Button {
                        manager.runDoctor()
                    } label: {
                        HStack(spacing: 6) {
                            if manager.isRunningDoctor {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Image(systemName: "play.fill")
                                    .font(.caption2)
                                    .foregroundStyle(DS.accent)
                            }
                            Text(manager.isRunningDoctor ? "自检中…" : "运行自检")
                                .font(.callout.weight(.medium))
                        }
                        .padding(.horizontal, 4)
                    }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
                    .disabled(manager.isRunningDoctor)
                }
                .padding(.bottom, 8)

                doctorRowSQLCipher
                Divider()
                doctorRowV2Key
                Divider()
                doctorRowXorTail
                Divider()
                doctorRowDiskAccess
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var doctorRowSQLCipher: some View {
        let doc = manager.doctorReport
        let hasFailure = manager.doctorError != nil || (doc != nil && (doc!.shards_decrypted < doc!.shards_found || !doc!.errors.isEmpty))
        let statusText: String = {
            if let doc {
                return "\(doc.shards_decrypted) / \(doc.shards_found) 通过"
            }
            if manager.doctorError != nil {
                return "失败"
            }
            return "未运行"
        }()

        return HStack(alignment: .top, spacing: 12) {
            if doc != nil || manager.doctorError != nil {
                ResultCircleBadge(success: !hasFailure, size: 18)
                    .padding(.top, 1)
            } else {
                Circle()
                    .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                    .frame(width: 18, height: 18)
                    .padding(.top, 1)
            }

            VStack(alignment: .leading, spacing: 3) {
                HStack {
                    Text("SQLCipher 数据库解密")
                        .font(.body.weight(.medium))
                        .foregroundStyle(.primary)
                    Spacer()
                    Text(statusText)
                        .font(hasFailure ? .body.weight(.semibold) : .body)
                        .foregroundStyle(hasFailure ? DS.redText : .secondary)
                        .monospacedDigit()
                }
                if let err = manager.doctorError, !err.isEmpty {
                    Text(err)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                } else if let errors = doc?.errors, !errors.isEmpty {
                    ForEach(errors.prefix(3), id: \.self) { err in
                        Text(err)
                            .font(.callout.monospaced())
                            .foregroundStyle(.secondary)
                            .textSelection(.enabled)
                    }
                }
            }
        }
        .padding(.vertical, 10)
    }

    private var doctorRowV2Key: some View {
        let doc = manager.doctorReport
        let ok = doc?.v2_key_detected == true
        let text = doc == nil ? "未运行" : (ok ? "已发现" : "未找到")

        return HStack(spacing: 12) {
            if doc != nil {
                ResultCircleBadge(success: ok, size: 18)
            } else {
                Circle().strokeBorder(DS.tertiaryLabel, lineWidth: 1.5).frame(width: 18, height: 18)
            }
            Text("图片 V2 AES 密钥")
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(text)
                .font((!ok && doc != nil) ? .body.weight(.semibold) : .body)
                .foregroundStyle((!ok && doc != nil) ? DS.redText : .secondary)
        }
        .frame(height: 40)
    }

    private var doctorRowXorTail: some View {
        let doc = manager.doctorReport
        let text: String = {
            guard let doc else { return "未运行" }
            if let key = doc.xor_tail_key {
                return String(format: "通过 (0x%02X)", key)
            }
            return "通过"
        }()

        return HStack(spacing: 12) {
            if doc != nil {
                ResultCircleBadge(success: true, size: 18)
            } else {
                Circle().strokeBorder(DS.tertiaryLabel, lineWidth: 1.5).frame(width: 18, height: 18)
            }
            Text("XOR 尾字节检测")
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(text)
                .font(.body)
                .foregroundStyle(.secondary)
                .monospacedDigit()
        }
        .frame(height: 40)
    }

    private var doctorRowDiskAccess: some View {
        let title = manager.wechatVersion.map { "完全磁盘访问权限 · 微信 \($0)" } ?? "完全磁盘访问权限"
        return HStack(spacing: 12) {
            ResultCircleBadge(success: manager.hasFullDiskAccess, size: 18)
            Text(title)
                .font(.body.weight(.medium))
                .foregroundStyle(.primary)
            Spacer()
            Text(manager.hasFullDiskAccess ? "已授权" : "未授权")
                .font(manager.hasFullDiskAccess ? .body : .body.weight(.semibold))
                .foregroundStyle(manager.hasFullDiskAccess ? Color.secondary : DS.redText)
        }
        .frame(height: 40)
    }

    private var serverConnectionCard: some View {
        ContentCard(paddingV: 16, paddingH: 18, fillHeight: true) {
            VStack(alignment: .leading, spacing: 0) {
                Text("服务端连接")
                    .font(.headline)
                    .foregroundStyle(.primary)
                    .padding(.bottom, 6)

                kvRow(key: "服务器") {
                    Text(manager.config.serverHostDisplay)
                        .font(.body)
                        .foregroundStyle(.primary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }

                Divider()

                kvRow(key: "上次成功推送") {
                    Text(manager.lastSuccessfulPushDate.map { Format.relativeDayTime($0) } ?? "尚未推送")
                        .font(.body)
                        .foregroundStyle(.primary)
                        .monospacedDigit()
                }

                Divider()

                kvRow(key: "Sync Token") {
                    HStack(spacing: 8) {
                        Text(manager.maskedTokenDisplay)
                            .font(.callout.monospaced())
                            .foregroundStyle(.primary)
                        if !manager.apiToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            Text("存于钥匙串")
                                .font(.callout)
                                .foregroundStyle(.secondary)
                        }
                    }
                }

                if let guidance = serverErrorGuidance {
                    Spacer(minLength: 14)
                    Text(guidance)
                        .font(.callout)
                        .lineSpacing(3)
                        .foregroundStyle(.primary)
                        .padding(.horizontal, 12)
                        .padding(.vertical, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(
                            DS.redTint,
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                }
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    private var serverErrorGuidance: String? {
        switch manager.appHealth {
        case .authError(let code, _, _):
            if code == 503 {
                return "请在服务端环境变量中设置 WX_DB_SYNC_TOKEN 并重启服务，再到「设置 › 服务器」测试连接。"
            }
            return "请在服务端重新生成仅含同步权限的 Token，再到「设置 › 服务器」更新。"
        case .offline(_, let reason):
            return "当前无法连接归档服务器（\(reason)）。请检查网络或服务端状态，恢复后会自动补传。"
        default:
            return nil
        }
    }

    private func kvRow<V: View>(key: String, @ViewBuilder value: () -> V) -> some View {
        HStack(spacing: 0) {
            Text(key)
                .font(.body)
                .foregroundStyle(.secondary)
                .frame(width: 104, alignment: .leading)
            value()
            Spacer(minLength: 0)
        }
        .frame(height: 34)
    }

    private var logsCard: some View {
        ContentCard(paddingV: 14, paddingH: 18) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 16) {
                    Text("运行日志")
                        .font(.headline)
                        .foregroundStyle(.primary)

                    Picker("日志筛选", selection: $logFilter) {
                        Text("全部").tag(LogFilter.all)
                        Text("仅错误 \(errorLogCount)").tag(LogFilter.errorsOnly)
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .controlSize(.small)
                    .fixedSize()

                    Spacer()

                    HStack(spacing: 16) {
                        Button {
                            manager.copyLogsToPasteboard(onlyErrors: logFilter == .errorsOnly)
                            copiedFeedback = true
                            Task {
                                try? await Task.sleep(for: .seconds(1.5))
                                copiedFeedback = false
                            }
                        } label: {
                            Label(copiedFeedback ? "已拷贝" : "拷贝", systemImage: copiedFeedback ? "checkmark" : "doc.on.doc")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(copiedFeedback ? DS.greenText : .primary)
                        }
                        .buttonStyle(.plain)

                        Button {
                            manager.clearLogs()
                        } label: {
                            Label("清空", systemImage: "trash")
                                .font(.callout.weight(.medium))
                                .foregroundStyle(.primary)
                        }
                        .buttonStyle(.plain)
                    }
                }

                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 0) {
                        if displayedLogs.isEmpty {
                            Text("暂无日志")
                                .font(.callout.monospaced())
                                .foregroundStyle(.secondary)
                                .padding(.vertical, 12)
                                .padding(.horizontal, 12)
                        } else {
                            ForEach(displayedLogs) { entry in
                                HStack(alignment: .top, spacing: 14) {
                                    Text(Format.hmsMillis(entry.timestamp))
                                        .foregroundStyle(.secondary)
                                        .frame(width: 92, alignment: .leading)

                                    Text(entry.level.rawValue)
                                        .fontWeight(entry.level == .info ? .regular : .bold)
                                        .foregroundStyle(levelColor(entry.level))
                                        .frame(width: 44, alignment: .leading)

                                    Text(entry.module)
                                        .foregroundStyle(.secondary)
                                        .frame(width: 52, alignment: .leading)

                                    Text(entry.message)
                                        .foregroundStyle(.primary)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                }
                                .font(.callout.monospaced())
                                .lineSpacing(4)
                                .padding(.horizontal, 12)
                                .padding(.vertical, 3)
                                .background(entry.level == .error ? DS.redTint : .clear)
                            }
                        }
                    }
                    .padding(.vertical, 6)
                    .textSelection(.enabled)
                }
                .frame(minHeight: 230, maxHeight: 340)
                .background(
                    DS.sunken,
                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                )
            }
        }
    }

    private func levelColor(_ level: LogLevel) -> Color {
        switch level {
        case .info: .secondary
        case .warn: DS.orangeText
        case .error: DS.redText
        }
    }
}
