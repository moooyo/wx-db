use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use wx_core::{
    msg_table_name, ChatRoomEntry, ChatRoomMemberEntry, ContactEntry, ContactSnapshotEnvelope,
    EvidenceEventKind,
};
use wx_store::{EvidenceStore, IngestCursor, NewEvidenceEvent};

use crate::crypto::{CryptoParams, SaltKeyCache};
use crate::error::CollectorError;
use crate::snapshot::clone_and_decrypt_db;
use crate::wechat_reader::{
    count_table_rows, list_msg_tables, read_chatrooms, read_contacts, read_name2id_usernames,
    read_sessions, read_table_hot_window, read_table_messages_after_local_id, DbCategory,
    DiscoveredAccount,
};

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub device_id: String,
    pub batch_size: usize,
    pub hot_window_rows: usize,
    pub blocked_talkers: HashSet<String>,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            device_id: "local-mac".to_string(),
            batch_size: 500,
            hot_window_rows: 200,
            blocked_talkers: HashSet::new(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub shards_scanned: usize,
    pub tables_scanned: usize,
    pub new_message_events: usize,
    pub hot_window_mutations: usize,
    pub contact_snapshots_written: usize,
    pub storage_shrink_warnings: usize,
    pub latest_evidence_seq: i64,
}

/// Execute a full three-phase lock-free sync from a discovered WeChat 4.x account directory
/// into `evidence.db`:
///
/// - Contact & chatroom metadata snapshot (`contact.db`, `session.db`)
/// - Phase A: Primary append scan (`local_id > last_local_id`) across `message_*.db` and `biz_message_*.db`
/// - Phase B: Hot-window mutation scan (detects recalls and `server_id` 0 -> real_id backfills)
/// - Phase C: Row-count integrity check (never deletes archived history if WeChat cleared storage)
pub fn sync_account_to_evidence(
    account: &DiscoveredAccount,
    raw_key: &[u8; 32],
    key_cache: &SaltKeyCache,
    evidence: &mut EvidenceStore,
    opts: &SyncOptions,
) -> Result<SyncReport, CollectorError> {
    let mut report = SyncReport::default();
    let mut table_to_talker: HashMap<String, String> = HashMap::new();
    let params = &CryptoParams::MACOS_4_X;
    let now = now_unix();

    // 1. Snapshot contact.db and persist ContactSnapshot (idempotent by payload hash).
    if let Some(contact_db) = account.dbs.iter().find(|d| d.category == DbCategory::Contact) {
        let snap = clone_and_decrypt_db(&contact_db.path, raw_key, key_cache, params)?;
        let conn = snap.open_readonly()?;
        let contacts = read_contacts(&conn).unwrap_or_default();
        let chatrooms = read_chatrooms(&conn).unwrap_or_default();

        for c in &contacts {
            table_to_talker.insert(msg_table_name(&c.username), c.username.clone());
        }
        for r in &chatrooms {
            table_to_talker.insert(msg_table_name(&r.username), r.username.clone());
        }

        let envelope = ContactSnapshotEnvelope {
            account_wxid: account.account_wxid.clone(),
            contacts: contacts
                .into_iter()
                .map(|c| ContactEntry {
                    wxid: c.username,
                    alias: c.alias,
                    remark: c.remark,
                    nick_name: c.nick_name,
                })
                .collect(),
            chatrooms: chatrooms
                .into_iter()
                .map(|r| ChatRoomEntry {
                    chatroom_id: r.username,
                    members: r
                        .members
                        .into_iter()
                        .map(|m| ChatRoomMemberEntry {
                            wxid: m.user_name,
                            display_name: m.display_name,
                        })
                        .collect(),
                })
                .collect(),
        };

        let payload = serde_json::to_vec(&envelope)
            .map_err(|e| CollectorError::Snapshot(format!("serialize contact snapshot: {e}")))?;
        let natural_key = envelope.evidence_natural_key(&payload);
        let ev = NewEvidenceEvent {
            event_kind: EvidenceEventKind::ContactSnapshot,
            natural_key,
            source_device: Some(opts.device_id.clone()),
            observed_at: now,
            raw_payload: payload,
        };
        let (inserted, latest) = evidence
            .append_events(&[ev])
            .map_err(|e| CollectorError::Snapshot(e.to_string()))?;
        report.contact_snapshots_written += inserted;
        report.latest_evidence_seq = latest;
    }

    // 2. Snapshot session.db to enrich Msg_<md5> -> talker lookup (e.g. notifymessage, official accounts).
    if let Some(session_db) = account.dbs.iter().find(|d| d.category == DbCategory::Session) {
        if let Ok(snap) = clone_and_decrypt_db(&session_db.path, raw_key, key_cache, params) {
            if let Ok(conn) = snap.open_readonly() {
                if let Ok(sessions) = read_sessions(&conn) {
                    for s in sessions {
                        table_to_talker.insert(msg_table_name(&s.username), s.username);
                    }
                }
            }
        }
    }

    // 3. Scan every message_*.db and biz_message_*.db shard.
    let message_shards: Vec<_> = account
        .dbs
        .iter()
        .filter(|d| {
            matches!(
                d.category,
                DbCategory::MessageShard(_) | DbCategory::BizMessageShard(_)
            )
        })
        .collect();

    for shard in message_shards {
        let snap = clone_and_decrypt_db(&shard.path, raw_key, key_cache, params)?;
        let conn = snap.open_readonly()?;
        report.shards_scanned += 1;

        for uname in read_name2id_usernames(&conn).unwrap_or_default() {
            table_to_talker.insert(msg_table_name(&uname), uname);
        }

        let tables = list_msg_tables(&conn)?;
        for table in tables {
            let talker = table_to_talker
                .get(&table)
                .cloned()
                .unwrap_or_else(|| format!("unknown_md5:{}", table.trim_start_matches("Msg_")));

            if opts.blocked_talkers.contains(&talker) {
                continue;
            }
            report.tables_scanned += 1;

            let mut cursor = evidence
                .get_cursor(&opts.device_id, &shard.rel_path, &talker)
                .map_err(|e| CollectorError::Snapshot(e.to_string()))?
                .unwrap_or(IngestCursor {
                    device_id: opts.device_id.clone(),
                    source_shard: shard.rel_path.clone(),
                    talker: talker.clone(),
                    last_local_id: 0,
                    hot_window_checked: 0,
                    known_row_count: 0,
                });

            let prev_watermark = cursor.last_local_id;

            // Phase A: Strict serial append scan (local_id > last_local_id).
            loop {
                let batch = read_table_messages_after_local_id(
                    &conn,
                    &account.account_wxid,
                    &opts.device_id,
                    &shard.rel_path,
                    &table,
                    &talker,
                    cursor.last_local_id,
                    opts.batch_size,
                )?;
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                let max_lid = batch.last().map(|m| m.source_local_id).unwrap_or(cursor.last_local_id);

                let events = encode_message_events(&batch, &opts.device_id, now)?;
                let (inserted, latest) = evidence
                    .append_events(&events)
                    .map_err(|e| CollectorError::Snapshot(e.to_string()))?;
                report.new_message_events += inserted;
                report.latest_evidence_seq = latest;

                cursor.last_local_id = max_lid;
                evidence
                    .upsert_cursor(&cursor)
                    .map_err(|e| CollectorError::Snapshot(e.to_string()))?;

                if batch_len < opts.batch_size {
                    break;
                }
            }

            // Phase B: Hot-window mutation scan on previously seen rows (recalls & server_id backfill).
            if prev_watermark > 0 && opts.hot_window_rows > 0 {
                let hot_rows = read_table_hot_window(
                    &conn,
                    &account.account_wxid,
                    &opts.device_id,
                    &shard.rel_path,
                    &table,
                    &talker,
                    prev_watermark,
                    opts.hot_window_rows,
                )?;
                if !hot_rows.is_empty() {
                    let events = encode_message_events(&hot_rows, &opts.device_id, now)?;
                    let (mutated, latest) = evidence
                        .append_events(&events)
                        .map_err(|e| CollectorError::Snapshot(e.to_string()))?;
                    report.hot_window_mutations += mutated;
                    report.latest_evidence_seq = latest;
                }
                cursor.hot_window_checked = now;
            }

            // Phase C: Row-count integrity sweep (never deletes archive rows on upstream shrink).
            let current_rows = count_table_rows(&conn, &table)?;
            if cursor.known_row_count > 0 && current_rows < cursor.known_row_count {
                report.storage_shrink_warnings += 1;
            }
            cursor.known_row_count = current_rows;
            evidence
                .upsert_cursor(&cursor)
                .map_err(|e| CollectorError::Snapshot(e.to_string()))?;
        }
    }

    report.latest_evidence_seq = evidence
        .latest_seq()
        .map_err(|e| CollectorError::Snapshot(e.to_string()))?;
    Ok(report)
}

fn encode_message_events(
    batch: &[wx_core::RawMessageEnvelope],
    device_id: &str,
    observed_at: i64,
) -> Result<Vec<NewEvidenceEvent>, CollectorError> {
    let mut events = Vec::with_capacity(batch.len());
    for env in batch {
        let payload = serde_json::to_vec(env)
            .map_err(|e| CollectorError::Snapshot(format!("serialize wx_msg: {e}")))?;
        events.push(NewEvidenceEvent {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: env.evidence_natural_key(),
            source_device: Some(device_id.to_string()),
            observed_at,
            raw_payload: payload,
        });
    }
    Ok(events)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wechat_reader::discover_wechat_accounts;
    use rusqlite::Connection;
    use std::fs;
    use wx_store::CoreStore;

    #[test]
    fn three_phase_sync_captures_new_rows_recalls_and_survives_upstream_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let xwechat_root = dir.path().join("xwechat_files");
        let db_storage = xwechat_root.join("wxid_owner_ab12/db_storage");
        fs::create_dir_all(db_storage.join("contact")).unwrap();
        fs::create_dir_all(db_storage.join("session")).unwrap();
        fs::create_dir_all(db_storage.join("message")).unwrap();

        // Build plaintext test SQLite DBs (snapshot reader smoothly handles AlreadyDecrypted).
        let contact_conn = Connection::open(db_storage.join("contact/contact.db")).unwrap();
        contact_conn
            .execute_batch(
                "CREATE TABLE contact (username TEXT, alias TEXT, remark TEXT, nick_name TEXT, description TEXT);
                 INSERT INTO contact VALUES ('wxid_alice', 'alice', 'AliceWork', 'Alice', NULL);
                 CREATE TABLE chat_room (username TEXT, owner TEXT, ext_buffer BLOB);",
            )
            .unwrap();
        drop(contact_conn);

        let talker = "wxid_alice";
        let tbl = msg_table_name(talker);
        let msg_path = db_storage.join("message/message_0.db");
        let msg_conn = Connection::open(&msg_path).unwrap();
        msg_conn
            .execute_batch(&format!(
                "CREATE TABLE Name2Id (rowid INTEGER PRIMARY KEY, user_name TEXT);
                 INSERT INTO Name2Id VALUES (1, '{talker}');
                 CREATE TABLE [{tbl}] (
                    local_id INTEGER PRIMARY KEY,
                    sort_seq INTEGER,
                    server_id INTEGER,
                    local_type INTEGER,
                    real_sender_id INTEGER,
                    create_time INTEGER,
                    message_content TEXT,
                    packed_info_data BLOB,
                    status INTEGER
                 );
                 INSERT INTO [{tbl}] VALUES (1, 1000, 5001, 1, 1, 1700000001, 'secret plan', NULL, 3);
                 INSERT INTO [{tbl}] VALUES (2, 2000, 5002, 1, 1, 1700000002, 'second msg', NULL, 3);"
            ))
            .unwrap();
        drop(msg_conn);

        let accounts = discover_wechat_accounts(&xwechat_root).unwrap();
        assert_eq!(accounts.len(), 1);

        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();
        let cache = SaltKeyCache::new();
        let dummy_key = [0u8; 32];
        let opts = SyncOptions::default();

        // Sync #1: initial full ingest.
        let r1 = sync_account_to_evidence(&accounts[0], &dummy_key, &cache, &mut ev_store, &opts)
            .unwrap();
        assert_eq!(r1.new_message_events, 2);
        assert_eq!(r1.contact_snapshots_written, 1);
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        // Sync #2: idempotent no-op.
        let r2 = sync_account_to_evidence(&accounts[0], &dummy_key, &cache, &mut ev_store, &opts)
            .unwrap();
        assert_eq!(r2.new_message_events, 0);
        assert_eq!(r2.hot_window_mutations, 0);
        assert_eq!(r2.contact_snapshots_written, 0);

        // Simulate in-place recall of local_id=1 + user deleting local_id=2 from WeChat storage.
        let msg_conn = Connection::open(&msg_path).unwrap();
        msg_conn
            .execute(
                &format!(
                    "UPDATE [{tbl}] SET local_type = 10002, message_content = '<sysmsg type=\"revokemsg\"><revokemsg><replacemsg>recalled</replacemsg></revokemsg></sysmsg>' WHERE local_id = 1"
                ),
                [],
            )
            .unwrap();
        msg_conn
            .execute(&format!("DELETE FROM [{tbl}] WHERE local_id = 2"), [])
            .unwrap();
        drop(msg_conn);

        // Sync #3: Phase B captures recall, Phase C warns on shrink, archive keeps both messages!
        let r3 = sync_account_to_evidence(&accounts[0], &dummy_key, &cache, &mut ev_store, &opts)
            .unwrap();
        assert_eq!(r3.hot_window_mutations, 1);
        assert_eq!(r3.storage_shrink_warnings, 1);

        core_store.project_all_from_evidence(&ev_store, 100).unwrap();
        let rep = core_store.doctor_report().unwrap();
        assert_eq!(rep.message_count, 2, "archive must never delete cleared upstream rows");
    }
}
