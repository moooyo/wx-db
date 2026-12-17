import SwiftUI

struct HistoryPage: View {
    enum Filter: Hashable {
        case all, succeeded, failed
    }

    let manager: SyncManager
    @State private var filter: Filter = .all

    private var succeededCount: Int {
        manager.history.filter(\.success).count
    }

    private var failedCount: Int {
        manager.history.filter { !$0.success }.count
    }

    private var filteredEntries: [SyncHistoryEntry] {
        switch filter {
        case .all: manager.history
        case .succeeded: manager.history.filter(\.success)
        case .failed: manager.history.filter { !$0.success }
        }
    }

    private var averageDurationText: String {
        guard !manager.history.isEmpty else { return "平均耗时 —" }
        let avg = manager.history.reduce(0.0) { $0 + $1.durationSeconds } / Double(manager.history.count)
        return "平均耗时 \(Format.durationSeconds(avg))"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: DS.cardGap) {
            if case .syncing(let progress) = manager.appHealth {
                currentSyncCard(progress: progress)
            }

            ContentCard(paddingV: 14, paddingH: 18) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 16) {
                        Text("同步历史")
                            .font(.headline)
                            .foregroundStyle(.primary)

                        Picker("筛选同步记录", selection: $filter) {
                            Text("全部 \(manager.history.count)").tag(Filter.all)
                            Text("成功 \(succeededCount)").tag(Filter.succeeded)
                            Text("失败 \(failedCount)").tag(Filter.failed)
                        }
                        .pickerStyle(.segmented)
                        .labelsHidden()
                        .controlSize(.small)
                        .fixedSize()

                        Spacer()

                        Text(averageDurationText)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }

                    SyncHistoryTable(
                        entries: Array(filteredEntries.prefix(30)),
                        includeDayPrefix: true
                    )
                }
            }
        }
    }

    private func currentSyncCard(progress: SyncProgress) -> some View {
        ContentCard(paddingV: 16, paddingH: 18) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    if let stepIdx = progress.currentStepIndex, let steps = progress.steps {
                        Text("当前同步 · 第 \(stepIdx) 步，共 \(steps.count) 步")
                            .font(.headline)
                            .foregroundStyle(.primary)
                    } else {
                        Text("当前同步")
                            .font(.headline)
                            .foregroundStyle(.primary)
                    }

                    Spacer()

                    if let fraction = progress.fraction {
                        Text("\(Int((fraction * 100).rounded()))%")
                            .font(.headline)
                            .foregroundStyle(DS.accentText)
                            .monospacedDigit()
                    }
                }

                ProgressTrackBar(fraction: progress.fraction, tint: DS.accent, height: 6, accessibilityLabelText: "当前同步进度")

                if let steps = progress.steps, !steps.isEmpty {
                    HStack(alignment: .top, spacing: 16) {
                        ForEach(steps) { step in
                            HStack(alignment: .top, spacing: 10) {
                                stepCircle(for: step.status)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(step.title)
                                        .font(.headline)
                                        .foregroundStyle(step.status == .pending ? .secondary : .primary)
                                    Text(step.detail)
                                        .font(.callout)
                                        .foregroundStyle(.secondary)
                                        .monospacedDigit()
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(.top, 4)
                }
            }
        }
    }

    @ViewBuilder
    private func stepCircle(for status: SyncStep.Status) -> some View {
        switch status {
        case .completed:
            ResultCircleBadge(success: true, size: 22)
        case .active:
            ZStack {
                Circle()
                    .fill(DS.accentTint)
                    .frame(width: 22, height: 22)
                ProgressView()
                    .controlSize(.mini)
                    .tint(DS.accent)
            }
        case .pending:
            Circle()
                .strokeBorder(DS.tertiaryLabel, lineWidth: 1.5)
                .frame(width: 22, height: 22)
        }
    }
}

struct SyncHistoryTable: View {
    let entries: [SyncHistoryEntry]
    let includeDayPrefix: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Color.clear.frame(width: 22, height: 1)
                Text("时间")
                    .frame(width: includeDayPrefix ? 124 : 84, alignment: .leading)
                Text("触发")
                    .frame(width: 68, alignment: .leading)
                Text("摘要")
                    .frame(maxWidth: .infinity, alignment: .leading)
                Text("耗时")
                    .frame(width: 68, alignment: .trailing)
            }
            .font(.callout.weight(.medium))
            .foregroundStyle(.secondary)
            .padding(.vertical, 6)

            if entries.isEmpty {
                Divider()
                Text("暂无同步记录")
                    .font(.body)
                    .foregroundStyle(.secondary)
                    .padding(.vertical, 14)
            } else {
                ForEach(entries) { item in
                    Divider()
                    HStack(spacing: 12) {
                        ResultCircleBadge(success: item.success, size: 18)
                            .frame(width: 22, alignment: .leading)

                        Text(includeDayPrefix ? Format.relativeDayTime(item.timestamp) : Format.hms(item.timestamp))
                            .font(.body)
                            .foregroundStyle(.primary)
                            .monospacedDigit()
                            .frame(width: includeDayPrefix ? 124 : 84, alignment: .leading)

                        TriggerTag(trigger: item.trigger)
                            .frame(width: 68, alignment: .leading)

                        Text(item.summary)
                            .font(.body)
                            .foregroundStyle(
                                !item.success
                                    ? DS.redText
                                    : (item.isNoChange ? Color.secondary : Color.primary)
                            )
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text(Format.durationSeconds(item.durationSeconds))
                            .font(.body)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                            .frame(width: 68, alignment: .trailing)
                    }
                    .padding(.vertical, 9)
                }
            }
        }
    }
}
