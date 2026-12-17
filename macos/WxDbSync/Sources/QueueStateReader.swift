import Foundation

/// Reads local disk spool queues (`outbox/`, `staged/`) and mtime/size-cached collector state
/// (`state.json`, `pending_upgrades.json`) off the main thread.
actor QueueStateReader {
    private var cachedSpoolPath: String = ""
    private var cachedStateMtime: Date?
    private var cachedStateSize: Int64 = -1
    private var cachedUpgradesMtime: Date?
    private var cachedUpgradesSize: Int64 = -1
    private var cachedShardStampCount: Int = 0
    private var cachedCursorCount: Int = 0
    private var cachedPendingUpgrades: [PendingUpgradeItem] = []

    func readSnapshot(spoolPath: String) -> SpoolQueueSnapshot {
        if cachedSpoolPath != spoolPath {
            cachedSpoolPath = spoolPath
            cachedStateMtime = nil
            cachedStateSize = -1
            cachedUpgradesMtime = nil
            cachedUpgradesSize = -1
            cachedShardStampCount = 0
            cachedCursorCount = 0
            cachedPendingUpgrades = []
        }

        let fm = FileManager.default
        let spool = URL(fileURLWithPath: spoolPath, isDirectory: true)
        var snap = SpoolQueueSnapshot()

        let outboxDir = spool.appendingPathComponent("outbox", isDirectory: true)
        if let files = try? fm.contentsOfDirectory(
            at: outboxDir,
            includingPropertiesForKeys: [.fileSizeKey, .contentModificationDateKey]
        ) {
            snap.outboxBatches = files
                .filter { ["jsonl", "ndjson", "zst"].contains($0.pathExtension.lowercased()) }
                .sorted { $0.lastPathComponent < $1.lastPathComponent }
                .map { url in
                    let vals = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
                    return OutboxBatchFile(
                        id: url.lastPathComponent,
                        name: url.lastPathComponent,
                        bytes: Int64(vals?.fileSize ?? 0),
                        modified: vals?.contentModificationDate ?? .distantPast
                    )
                }
        }

        let stagedDir = spool.appendingPathComponent("staged", isDirectory: true)
        if let enumerator = fm.enumerator(
            at: stagedDir,
            includingPropertiesForKeys: [.isRegularFileKey, .fileSizeKey]
        ) {
            for case let fileURL as URL in enumerator {
                let vals = try? fileURL.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
                if vals?.isRegularFile == true {
                    snap.stagedFileCount += 1
                    snap.stagedTotalBytes += Int64(vals?.fileSize ?? 0)
                }
            }
        }

        let upgradesURL = spool.appendingPathComponent("pending_upgrades.json")
        let hasSplitUpgrades = fm.fileExists(atPath: upgradesURL.path)

        let stateURL = spool.appendingPathComponent("state.json")
        if let vals = try? stateURL.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey]) {
            let mtime = vals.contentModificationDate
            let size = Int64(vals.fileSize ?? 0)
            if mtime != cachedStateMtime || size != cachedStateSize {
                if let data = try? Data(contentsOf: stateURL),
                   let state = try? JSONDecoder().decode(CollectorStateFile.self, from: data)
                {
                    cachedStateMtime = mtime
                    cachedStateSize = size
                    cachedShardStampCount = state.shard_stamps?.count ?? 0
                    cachedCursorCount = state.cursors?.count ?? 0
                    if !hasSplitUpgrades {
                        cachedPendingUpgrades = state.pending_upgrades ?? []
                    }
                }
            }
        }

        if hasSplitUpgrades,
           let vals = try? upgradesURL.resourceValues(forKeys: [.contentModificationDateKey, .fileSizeKey])
        {
            let mtime = vals.contentModificationDate
            let size = Int64(vals.fileSize ?? 0)
            if mtime != cachedUpgradesMtime || size != cachedUpgradesSize {
                if let data = try? Data(contentsOf: upgradesURL),
                   let list = try? JSONDecoder().decode([PendingUpgradeItem].self, from: data)
                {
                    cachedUpgradesMtime = mtime
                    cachedUpgradesSize = size
                    cachedPendingUpgrades = list
                }
            }
        }

        snap.shardStampCount = cachedShardStampCount
        snap.cursorCount = cachedCursorCount
        snap.pendingUpgrades = cachedPendingUpgrades
        return snap
    }
}
