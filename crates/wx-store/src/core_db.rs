use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wx_core::{
    parse_message_rich, strip_group_sender_prefix, ContactSnapshotEnvelope, EvidenceEventKind,
    RawMessageEnvelope, PAY_PARSER_VERSION,
};

use crate::error::StoreError;
use crate::evidence::{configure_native_sqlite, now_unix, EvidenceStore};
use crate::layout::set_file_mode_0600;
use crate::migrations::CORE_SCHEMA_V1;

/// Summary returned after projecting a batch of events from `evidence.db` into `core.db`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProjectionSummary {
    pub events_processed: usize,
    pub messages_inserted: usize,
    pub messages_revised: usize,
    pub contacts_upserted: usize,
    pub last_evidence_seq: i64,
}

/// Diagnostic snapshot returned by `wx-db doctor`.
#[derive(Debug, Clone)]
pub struct CoreDoctorReport {
    pub integrity_ok: bool,
    pub db_epoch: String,
    pub account_wxid: String,
    pub last_evidence_seq: i64,
    pub message_count: i64,
    pub session_count: i64,
    pub change_log_latest_seq: i64,
    pub pending_dlq_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredForwardedItem {
    pub item_id: i64,
    pub parent_item_id: Option<i64>,
    pub seq_in_parent: i64,
    pub original_sender: Option<String>,
    pub original_time_text: Option<String>,
    pub item_type: i32,
    pub display_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: i64,
    pub talker: String,
    pub server_id: i64,
    pub sort_seq: i64,
    pub create_time: i64,
    pub sender: String,
    pub direction: String,
    pub msg_type: u32,
    pub sub_type: u32,
    pub display_text: String,
    pub rich_payload: Option<String>,
    pub reply_to_server_id: Option<i64>,
    pub reply_to_message_id: Option<i64>,
    pub revoked_at: Option<i64>,
    pub revision_count: i64,
    pub is_hidden_privacy: bool,
    pub forwarded_items: Vec<StoredForwardedItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextWindow {
    pub talker: String,
    pub anchor_message_id: i64,
    pub anchor_index: usize,
    pub messages: Vec<StoredMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub talker: String,
    pub last_message_id: Option<i64>,
    pub last_message_at: i64,
    pub message_count: i64,
    pub is_pinned: bool,
    pub privacy_level: String,
}

/// Normalized document emitted to `wx-search` for Tantivy indexing.
#[derive(Debug, Clone)]
pub struct IndexableDocument {
    pub doc_id: String,
    pub message_id: i64,
    pub hit_kind: &'static str, // "message" | "forwarded"
    pub target_ref: i64,        // 0 for message, item_id for forwarded
    pub talker: String,
    pub sender: String,
    pub create_time: i64,
    pub msg_type: u32,
    pub is_hidden: bool,
    pub searchable_text: String,
    pub snippet_source: String,
}

/// Native SQLite handle for `core.db` (warm canonical state).
pub struct CoreStore {
    conn: Connection,
}

impl CoreStore {
    pub fn open(path: &Path, account_wxid: &str) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        configure_native_sqlite(&conn)?;
        conn.execute_batch(CORE_SCHEMA_V1)?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![now_unix()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO projection_state
             (singleton, db_epoch, account_wxid, parser_version, last_evidence_seq)
             VALUES (1, ?1, ?2, ?3, 0)",
            params![Uuid::new_v4().to_string(), account_wxid, PAY_PARSER_VERSION],
        )?;
        set_file_mode_0600(path)?;
        Ok(Self { conn })
    }

    pub fn db_epoch(&self) -> Result<String, StoreError> {
        Ok(self.conn.query_row(
            "SELECT db_epoch FROM projection_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn last_evidence_seq(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT last_evidence_seq FROM projection_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn latest_change_seq(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM change_log",
            [],
            |r| r.get(0),
        )?)
    }

    /// Project all pending events from `evidence.db` in batches until caught up.
    pub fn project_all_from_evidence(
        &mut self,
        evidence: &EvidenceStore,
        batch_limit: usize,
    ) -> Result<ProjectionSummary, StoreError> {
        let mut total = ProjectionSummary {
            last_evidence_seq: self.last_evidence_seq()?,
            ..Default::default()
        };
        loop {
            let batch = self.project_from_evidence(evidence, batch_limit)?;
            total.events_processed += batch.events_processed;
            total.messages_inserted += batch.messages_inserted;
            total.messages_revised += batch.messages_revised;
            total.contacts_upserted += batch.contacts_upserted;
            total.last_evidence_seq = batch.last_evidence_seq;
            if batch.events_processed < batch_limit {
                break;
            }
        }
        Ok(total)
    }

    /// Unidirectional, single-DB-atomic projection from `evidence.db` into `core.db`.
    pub fn project_from_evidence(
        &mut self,
        evidence: &EvidenceStore,
        batch_limit: usize,
    ) -> Result<ProjectionSummary, StoreError> {
        let start_seq = self.last_evidence_seq()?;
        let records = evidence.read_events_after(start_seq, batch_limit)?;
        if records.is_empty() {
            return Ok(ProjectionSummary {
                last_evidence_seq: start_seq,
                ..Default::default()
            });
        }

        let tx = self.conn.transaction()?;
        let mut summary = ProjectionSummary {
            last_evidence_seq: start_seq,
            ..Default::default()
        };

        for rec in &records {
            match rec.event_kind {
                EvidenceEventKind::WxMsg => {
                    let env: RawMessageEnvelope = serde_json::from_slice(&rec.payload)?;
                    let (inserted, revised) =
                        project_wx_message(&tx, rec.seq, rec.observed_at, &env)?;
                    if inserted {
                        summary.messages_inserted += 1;
                    }
                    if revised {
                        summary.messages_revised += 1;
                    }
                }
                EvidenceEventKind::ContactSnapshot => {
                    let snap: ContactSnapshotEnvelope = serde_json::from_slice(&rec.payload)?;
                    summary.contacts_upserted +=
                        project_contact_snapshot(&tx, rec.observed_at, &snap)?;
                }
                EvidenceEventKind::CsvRow
                | EvidenceEventKind::UserOverride
                | EvidenceEventKind::MediaEnrichment => {}
            }
            summary.events_processed += 1;
            summary.last_evidence_seq = rec.seq;
        }

        tx.execute(
            "UPDATE projection_state SET last_evidence_seq = ?1 WHERE singleton = 1",
            params![summary.last_evidence_seq],
        )?;
        tx.commit()?;
        Ok(summary)
    }

    /// Batch point lookup for Top-K search results (< 1 ms).
    pub fn fetch_messages_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, StoredMessage>, StoreError> {
        let mut map = HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(map);
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT id, talker, server_id, sort_seq, create_time, sender, direction,
                    msg_type, sub_type, display_text, rich_payload, reply_to_server_id,
                    reply_to_message_id, revoked_at, revision_count, is_hidden_privacy
             FROM messages
             WHERE id = ?1",
        )?;

        for &id in ids {
            if map.contains_key(&id) {
                continue;
            }
            if let Some(mut msg) = stmt.query_row(params![id], map_stored_message).optional()? {
                msg.forwarded_items = self.fetch_forwarded_items(msg.id)?;
                map.insert(id, msg);
            }
        }
        Ok(map)
    }

    /// Fetch ±N surrounding context messages around `anchor_msg_id` using two range scans
    /// over covering index `idx_messages_context (talker, sort_seq, create_time, id)`.
    pub fn fetch_context_window(
        &self,
        anchor_msg_id: i64,
        before_n: usize,
        after_n: usize,
    ) -> Result<Option<ContextWindow>, StoreError> {
        let anchor: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT talker, sort_seq, create_time FROM messages WHERE id = ?1",
                params![anchor_msg_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let Some((talker, sort_seq, create_time)) = anchor else {
            return Ok(None);
        };

        let mut stmt = self.conn.prepare_cached(
            "WITH
             before_ctx AS (
                 SELECT id, talker, server_id, sort_seq, create_time, sender, direction,
                        msg_type, sub_type, display_text, rich_payload, reply_to_server_id,
                        reply_to_message_id, revoked_at, revision_count, is_hidden_privacy
                 FROM messages
                 WHERE talker = ?1
                   AND (sort_seq, create_time, id) < (?2, ?3, ?4)
                 ORDER BY sort_seq DESC, create_time DESC, id DESC
                 LIMIT ?5
             ),
             after_ctx AS (
                 SELECT id, talker, server_id, sort_seq, create_time, sender, direction,
                        msg_type, sub_type, display_text, rich_payload, reply_to_server_id,
                        reply_to_message_id, revoked_at, revision_count, is_hidden_privacy
                 FROM messages
                 WHERE talker = ?1
                   AND (sort_seq, create_time, id) >= (?2, ?3, ?4)
                 ORDER BY sort_seq ASC, create_time ASC, id ASC
                 LIMIT ?6
             )
             SELECT * FROM (
                 SELECT * FROM before_ctx
                 UNION ALL
                 SELECT * FROM after_ctx
             )
             ORDER BY sort_seq ASC, create_time ASC, id ASC",
        )?;

        let rows = stmt.query_map(
            params![
                talker,
                sort_seq,
                create_time,
                anchor_msg_id,
                before_n as i64,
                (after_n + 1) as i64,
            ],
            map_stored_message,
        )?;

        let mut messages = Vec::new();
        for r in rows {
            let mut msg = r?;
            if msg.msg_type == 49 && msg.sub_type == 19 {
                msg.forwarded_items = self.fetch_forwarded_items(msg.id)?;
            }
            messages.push(msg);
        }

        let anchor_index = messages
            .iter()
            .position(|m| m.id == anchor_msg_id)
            .unwrap_or(0);

        Ok(Some(ContextWindow {
            talker,
            anchor_message_id: anchor_msg_id,
            anchor_index,
            messages,
        }))
    }

    pub fn list_sessions(
        &self,
        limit: usize,
        include_hidden: bool,
    ) -> Result<Vec<SessionSummary>, StoreError> {
        let sql = if include_hidden {
            "SELECT talker, last_message_id, last_message_at, message_count, is_pinned, privacy_level
             FROM sessions
             ORDER BY is_pinned DESC, last_message_at DESC
             LIMIT ?1"
        } else {
            "SELECT talker, last_message_id, last_message_at, message_count, is_pinned, privacy_level
             FROM sessions
             WHERE privacy_level != 'hidden'
             ORDER BY is_pinned DESC, last_message_at DESC
             LIMIT ?1"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(SessionSummary {
                talker: r.get(0)?,
                last_message_id: r.get(1)?,
                last_message_at: r.get(2)?,
                message_count: r.get(3)?,
                is_pinned: r.get::<_, i64>(4)? != 0,
                privacy_level: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Read coalesced message updates after `after_change_seq` for incremental Tantivy indexing.
    ///
    /// Returns `(docs, next_change_seq, has_more)`.
    pub fn read_indexable_docs_after_change_seq(
        &self,
        after_change_seq: i64,
        limit: usize,
    ) -> Result<(Vec<IndexableDocument>, i64, bool), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, entity_type, entity_id
             FROM change_log
             WHERE seq > ?1
             ORDER BY seq ASC
             LIMIT ?2",
        )?;

        let rows: Vec<(i64, String, String)> = stmt
            .query_map(params![after_change_seq, (limit + 1) as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<_, _>>()?;

        let has_more = rows.len() > limit;
        let slice = if has_more { &rows[..limit] } else { &rows[..] };
        let Some(&(next_seq, _, _)) = slice.last() else {
            return Ok((Vec::new(), after_change_seq, false));
        };

        let mut seen = HashSet::new();
        let mut msg_ids = Vec::new();
        for (_, etype, eid) in slice {
            if etype == "message" {
                if let Ok(id) = eid.parse::<i64>() {
                    if seen.insert(id) {
                        msg_ids.push(id);
                    }
                }
            }
        }

        let docs = self.build_indexable_docs_for_ids(&msg_ids)?;
        Ok((docs, next_seq, has_more))
    }

    /// Page through all messages ordered by primary key `id` for out-of-band `search.next/` rebuilds.
    pub fn read_all_indexable_docs_after_id(
        &self,
        after_msg_id: i64,
        limit: usize,
    ) -> Result<(Vec<IndexableDocument>, i64), StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM messages WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![after_msg_id, limit as i64], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let last_id = ids.last().copied().unwrap_or(after_msg_id);
        let docs = self.build_indexable_docs_for_ids(&ids)?;
        Ok((docs, last_id))
    }

    fn build_indexable_docs_for_ids(
        &self,
        msg_ids: &[i64],
    ) -> Result<Vec<IndexableDocument>, StoreError> {
        let msgs = self.fetch_messages_by_ids(msg_ids)?;
        let mut docs = Vec::with_capacity(msg_ids.len());

        for &id in msg_ids {
            let Some(msg) = msgs.get(&id) else {
                continue;
            };
            let mut searchable = msg.display_text.clone();
            if let Some(ref rich) = msg.rich_payload {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(rich) {
                    for key in ["title", "desc", "source_name", "quoted_content", "poi_name", "label", "file_name"] {
                        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                            if !s.is_empty() && !searchable.contains(s) {
                                searchable.push('\u{001E}');
                                searchable.push_str(s);
                            }
                        }
                    }
                }
            }

            docs.push(IndexableDocument {
                doc_id: format!("msg:{id}"),
                message_id: id,
                hit_kind: "message",
                target_ref: 0,
                talker: msg.talker.clone(),
                sender: msg.sender.clone(),
                create_time: msg.create_time,
                msg_type: msg.msg_type,
                is_hidden: msg.is_hidden_privacy,
                searchable_text: searchable,
                snippet_source: msg.display_text.clone(),
            });

            // Index each nested forwarded sub-item with its own target_ref for exact landing.
            for item in &msg.forwarded_items {
                if item.display_text.is_empty() {
                    continue;
                }
                let mut text = item.display_text.clone();
                if let Some(ref orig_sender) = item.original_sender {
                    text.push('\u{001E}');
                    text.push_str(orig_sender);
                }
                docs.push(IndexableDocument {
                    doc_id: format!("fwd:{id}:{}", item.item_id),
                    message_id: id,
                    hit_kind: "forwarded",
                    target_ref: item.item_id,
                    talker: msg.talker.clone(),
                    sender: msg.sender.clone(),
                    create_time: msg.create_time,
                    msg_type: msg.msg_type,
                    is_hidden: msg.is_hidden_privacy,
                    searchable_text: text,
                    snippet_source: item.display_text.clone(),
                });
            }
        }
        Ok(docs)
    }

    fn fetch_forwarded_items(&self, root_msg_id: i64) -> Result<Vec<StoredForwardedItem>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT item_id, parent_item_id, seq_in_parent, original_sender,
                    original_time_text, item_type, display_text
             FROM forwarded_items
             WHERE root_message_id = ?1
             ORDER BY item_id ASC",
        )?;
        let rows = stmt.query_map(params![root_msg_id], |r| {
            Ok(StoredForwardedItem {
                item_id: r.get(0)?,
                parent_item_id: r.get(1)?,
                seq_in_parent: r.get(2)?,
                original_sender: r.get(3)?,
                original_time_text: r.get(4)?,
                item_type: r.get(5)?,
                display_text: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn doctor_report(&self) -> Result<CoreDoctorReport, StoreError> {
        let integrity: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        let (db_epoch, account_wxid, last_evidence_seq): (String, String, i64) = self
            .conn
            .query_row(
                "SELECT db_epoch, account_wxid, last_evidence_seq FROM projection_state WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let message_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        let session_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        let change_log_latest_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM change_log",
            [],
            |r| r.get(0),
        )?;
        let pending_dlq_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM unparsed_notifications WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;

        Ok(CoreDoctorReport {
            integrity_ok: integrity.eq_ignore_ascii_case("ok"),
            db_epoch,
            account_wxid,
            last_evidence_seq,
            message_count,
            session_count,
            change_log_latest_seq,
            pending_dlq_count,
        })
    }
}

fn map_stored_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        id: r.get(0)?,
        talker: r.get(1)?,
        server_id: r.get(2)?,
        sort_seq: r.get(3)?,
        create_time: r.get(4)?,
        sender: r.get(5)?,
        direction: r.get(6)?,
        msg_type: r.get::<_, i64>(7)? as u32,
        sub_type: r.get::<_, i64>(8)? as u32,
        display_text: r.get(9)?,
        rich_payload: r.get(10)?,
        reply_to_server_id: r.get(11)?,
        reply_to_message_id: r.get(12)?,
        revoked_at: r.get(13)?,
        revision_count: r.get(14)?,
        is_hidden_privacy: r.get::<_, i64>(15)? != 0,
        forwarded_items: Vec::new(),
    })
}

fn project_contact_snapshot(
    tx: &rusqlite::Transaction<'_>,
    observed_at: i64,
    snap: &ContactSnapshotEnvelope,
) -> Result<usize, StoreError> {
    let mut count = 0usize;
    for c in &snap.contacts {
        tx.execute(
            "INSERT INTO contacts (wxid, alias, remark, nick_name)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (wxid) DO UPDATE SET
               alias = excluded.alias,
               remark = excluded.remark,
               nick_name = excluded.nick_name",
            params![c.wxid, c.alias, c.remark, c.nick_name],
        )?;
        record_alias(tx, &c.wxid, "", "nick", &c.nick_name, observed_at)?;
        record_alias(tx, &c.wxid, "", "remark", &c.remark, observed_at)?;
        count += 1;
    }

    for room in &snap.chatrooms {
        for m in &room.members {
            tx.execute(
                "INSERT INTO chatroom_members (chatroom_id, member_wxid, room_display_name, first_seen_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT (chatroom_id, member_wxid) DO UPDATE SET
                   room_display_name = COALESCE(excluded.room_display_name, chatroom_members.room_display_name),
                   last_seen_at = MAX(chatroom_members.last_seen_at, excluded.last_seen_at)",
                params![room.chatroom_id, m.wxid, m.display_name, observed_at],
            )?;
            if let Some(ref dn) = m.display_name {
                record_alias(tx, &m.wxid, &room.chatroom_id, "room_nick", dn, observed_at)?;
            }
        }
    }
    Ok(count)
}

fn record_alias(
    tx: &rusqlite::Transaction<'_>,
    wxid: &str,
    scope_talker: &str,
    name_kind: &str,
    name_value: &str,
    ts: i64,
) -> Result<(), StoreError> {
    if name_value.trim().is_empty() {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO contact_alias_history (wxid, scope_talker, name_kind, name_value, first_seen_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)
         ON CONFLICT (wxid, scope_talker, name_kind, name_value) DO UPDATE SET
           last_seen_at = MAX(contact_alias_history.last_seen_at, excluded.last_seen_at)",
        params![wxid, scope_talker, name_kind, name_value, ts],
    )?;
    Ok(())
}

fn project_wx_message(
    tx: &rusqlite::Transaction<'_>,
    evidence_seq: i64,
    observed_at: i64,
    env: &RawMessageEnvelope,
) -> Result<(bool, bool), StoreError> {
    let canonical_key = env.canonical_key();
    let content_hash = env.content_hash();
    let (msg_type, sub_type) = env.split_type();
    let parsed = parse_message_rich(&env.talker, msg_type, sub_type, &env.raw_content);
    let rich_json = parsed
        .rich_payload
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;

    // Resolve group sender prefix if upstream sender was empty or equal to chatroom id.
    let (prefix_sender, _) = strip_group_sender_prefix(&env.talker, &env.raw_content);
    let effective_sender = if env.sender == env.talker {
        prefix_sender.unwrap_or(&env.sender).to_string()
    } else {
        env.sender.clone()
    };

    // If this is a standalone 10002 revoke notice targeting an earlier server_id, mark that
    // original message revoked while preserving its original display_text.
    if let Some(target_srv) = parsed.revoked_target_server_id {
        if target_srv > 0 && target_srv != env.server_id {
            if let Some(target_id) = tx
                .query_row(
                    "SELECT id FROM messages WHERE talker = ?1 AND server_id = ?2",
                    params![env.talker, target_srv],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                let cseq =
                    append_change(tx, "message", &target_id.to_string(), "upsert", observed_at)?;
                tx.execute(
                    "UPDATE messages
                     SET revoked_at = COALESCE(revoked_at, ?1),
                         revision_count = revision_count + 1,
                         change_seq = ?2
                     WHERE id = ?3",
                    params![observed_at, cseq, target_id],
                )?;
                tx.execute(
                    "INSERT INTO message_revisions (message_id, evidence_seq, revision_kind, snapshot_text, observed_at)
                     VALUES (?1, ?2, 'revoked', ?3, ?4)",
                    params![target_id, evidence_seq, parsed.display_text, observed_at],
                )?;
            }
        }
    }

    // Check existing by canonical_key first; if server_id > 0, also check for a pending
    // server_id = 0 row at the same (talker, sort_seq) to handle server_id backfill cleanly.
    let existing: Option<(i64, String, Option<i64>, i64)> = tx
        .query_row(
            "SELECT id, content_hash, revoked_at, server_id FROM messages WHERE canonical_key = ?1",
            params![canonical_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .or_else(|| {
            if env.server_id > 0 {
                tx.query_row(
                    "SELECT id, content_hash, revoked_at, server_id
                     FROM messages
                     WHERE talker = ?1 AND sort_seq = ?2 AND server_id = 0
                     LIMIT 1",
                    params![env.talker, env.sort_seq],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .ok()
                .flatten()
            } else {
                None
            }
        });

    if let Some((msg_id, old_hash, old_revoked, old_server_id)) = existing {
        let is_backfill = old_server_id == 0 && env.server_id > 0;
        if old_hash == content_hash && !is_backfill {
            return Ok((false, false));
        }

        let revision_kind = if parsed.is_recall_notice {
            "revoked"
        } else if is_backfill {
            "server_id_backfill"
        } else {
            "edited"
        };
        let change_seq = append_change(tx, "message", &msg_id.to_string(), "upsert", observed_at)?;

        if parsed.is_recall_notice {
            let revoked_ts = old_revoked.unwrap_or(observed_at);
            tx.execute(
                "UPDATE messages
                 SET revoked_at = ?1,
                     revision_count = revision_count + 1,
                     latest_evidence_seq = ?2,
                     content_hash = ?3,
                     change_seq = ?4
                 WHERE id = ?5",
                params![revoked_ts, evidence_seq, content_hash, change_seq, msg_id],
            )?;
        } else {
            tx.execute(
                "UPDATE messages
                 SET canonical_key = ?1,
                     server_id = ?2,
                     display_text = ?3,
                     rich_payload = ?4,
                     revision_count = revision_count + 1,
                     latest_evidence_seq = ?5,
                     content_hash = ?6,
                     change_seq = ?7
                 WHERE id = ?8",
                params![
                    canonical_key,
                    env.server_id,
                    parsed.display_text,
                    rich_json,
                    evidence_seq,
                    content_hash,
                    change_seq,
                    msg_id,
                ],
            )?;
        }

        tx.execute(
            "INSERT INTO message_revisions (message_id, evidence_seq, revision_kind, snapshot_text, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![msg_id, evidence_seq, revision_kind, parsed.display_text, observed_at],
        )?;
        return Ok((false, true));
    }

    let reply_to_message_id: Option<i64> = match parsed.reply_to_server_id {
        Some(svrid) if svrid > 0 => tx
            .query_row(
                "SELECT id FROM messages WHERE talker = ?1 AND server_id = ?2",
                params![env.talker, svrid],
                |r| r.get(0),
            )
            .optional()?,
        _ => None,
    };

    let is_hidden_privacy: i64 = tx
        .query_row(
            "SELECT CASE WHEN privacy_level = 'hidden' THEN 1 ELSE 0 END FROM contacts WHERE wxid = ?1",
            params![env.talker],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);

    let change_seq = append_change(tx, "message", &canonical_key, "upsert", observed_at)?;
    tx.execute(
        "INSERT INTO messages (
            talker, canonical_key, server_id, sort_seq, create_time,
            sender, direction, msg_type, sub_type, display_text,
            rich_payload, reply_to_server_id, reply_to_message_id,
            latest_evidence_seq, content_hash, revoked_at, is_hidden_privacy, change_seq
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            env.talker,
            canonical_key,
            env.server_id,
            env.sort_seq,
            env.create_time,
            effective_sender,
            env.direction.as_str(),
            msg_type as i64,
            sub_type as i64,
            parsed.display_text,
            rich_json,
            parsed.reply_to_server_id,
            reply_to_message_id,
            evidence_seq,
            content_hash,
            parsed.is_recall_notice.then_some(observed_at),
            is_hidden_privacy,
            change_seq,
        ],
    )?;
    let msg_id = tx.last_insert_rowid();

    tx.execute(
        "UPDATE change_log SET entity_id = ?1 WHERE seq = ?2",
        params![msg_id.to_string(), change_seq],
    )?;

    tx.execute(
        "INSERT INTO message_revisions (message_id, evidence_seq, revision_kind, snapshot_text, observed_at)
         VALUES (?1, ?2, 'initial', ?3, ?4)",
        params![msg_id, evidence_seq, parsed.display_text, observed_at],
    )?;

    // Persist recursive forwarded items preserving parent_item_id links.
    if !parsed.forwarded_items.is_empty() {
        let mut inserted_ids = Vec::<i64>::with_capacity(parsed.forwarded_items.len());
        for item in &parsed.forwarded_items {
            let parent_db_id = item.parent_idx.and_then(|idx| inserted_ids.get(idx).copied());
            tx.execute(
                "INSERT INTO forwarded_items
                 (root_message_id, parent_item_id, seq_in_parent, original_sender, original_time_text, original_time_ts, item_type, display_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    msg_id,
                    parent_db_id,
                    item.seq_in_parent,
                    item.original_sender,
                    item.original_time_text,
                    item.original_time_ts,
                    item.item_type,
                    item.display_text,
                ],
            )?;
            inserted_ids.push(tx.last_insert_rowid());
        }
    }

    for link in &parsed.links {
        tx.execute(
            "INSERT INTO message_links (message_id, url, domain, title) VALUES (?1, ?2, ?3, ?4)",
            params![msg_id, link.url, link.domain, link.title],
        )?;
    }

    tx.execute(
        "INSERT INTO sessions (talker, last_message_id, last_message_at, message_count)
         VALUES (?1, ?2, ?3, 1)
         ON CONFLICT (talker) DO UPDATE SET
           message_count = sessions.message_count + 1,
           last_message_id = CASE WHEN excluded.last_message_at >= sessions.last_message_at THEN excluded.last_message_id ELSE sessions.last_message_id END,
           last_message_at = MAX(sessions.last_message_at, excluded.last_message_at)",
        params![env.talker, msg_id, env.create_time],
    )?;

    Ok((true, false))
}

fn append_change(
    tx: &rusqlite::Transaction<'_>,
    entity_type: &str,
    entity_id: &str,
    op: &str,
    created_at: i64,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO change_log (entity_type, entity_id, op, batch_id, created_at)
         VALUES (?1, ?2, ?3, NULL, ?4)",
        params![entity_type, entity_id, op, created_at],
    )?;
    Ok(tx.last_insert_rowid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::NewEvidenceEvent;
    use wx_core::MessageDirection;

    fn sample_msg(
        local_id: i64,
        server_id: i64,
        sort_seq: i64,
        create_time: i64,
        local_type: i64,
        text: &str,
    ) -> RawMessageEnvelope {
        RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: local_id,
            talker: "wxid_friend".into(),
            server_id,
            sort_seq,
            create_time,
            local_type,
            sender: "wxid_friend".into(),
            direction: MessageDirection::In,
            status: 3,
            raw_content: text.into(),
            packed_info_hex: None,
        }
    }

    #[test]
    fn unidirectional_projection_preserves_recall_and_backfills_server_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        // 1. Message inserted before server receipt (server_id = 0)
        let pending = sample_msg(1, 0, 1700000000_000, 1700000000, 1, "meeting moved to 3pm");
        // 2. Server receipt arrives (server_id = 9001, same sort_seq)
        let acked = sample_msg(1, 9001, 1700000000_000, 1700000000, 1, "meeting moved to 3pm");
        // 3. Standalone revoke notice targeting server_id 9001
        let revoke = sample_msg(
            2,
            9002,
            1700000050_000,
            1700000050,
            10002,
            "<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>9001</newmsgid><replacemsg>recalled</replacemsg></revokemsg></sysmsg>",
        );

        let batch: Vec<_> = [pending, acked, revoke]
            .into_iter()
            .enumerate()
            .map(|(i, m)| NewEvidenceEvent {
                event_kind: EvidenceEventKind::WxMsg,
                natural_key: m.evidence_natural_key(),
                source_device: Some("mac-1".into()),
                observed_at: 1700000001 + i as i64 * 10,
                raw_payload: serde_json::to_vec(&m).unwrap(),
            })
            .collect();

        ev_store.append_events(&batch).unwrap();
        let sum = core_store.project_all_from_evidence(&ev_store, 50).unwrap();
        assert_eq!(sum.messages_inserted, 2, "backfill must not duplicate the message");
        assert_eq!(sum.messages_revised, 1);

        let (display_text, revoked_at): (String, Option<i64>) = core_store
            .conn
            .query_row(
                "SELECT display_text, revoked_at FROM messages WHERE server_id = 9001",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(display_text, "meeting moved to 3pm");
        assert!(revoked_at.is_some());
    }

    #[test]
    fn context_window_returns_exact_surrounding_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        let events: Vec<_> = (1..=10)
            .map(|i| {
                let m = sample_msg(i, 1000 + i, i * 100, 1700000000 + i, 1, &format!("msg-{i}"));
                NewEvidenceEvent {
                    event_kind: EvidenceEventKind::WxMsg,
                    natural_key: m.evidence_natural_key(),
                    source_device: Some("mac-1".into()),
                    observed_at: 1700000000 + i,
                    raw_payload: serde_json::to_vec(&m).unwrap(),
                }
            })
            .collect();
        ev_store.append_events(&events).unwrap();
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        let anchor_id: i64 = core_store
            .conn
            .query_row("SELECT id FROM messages WHERE server_id = 1005", [], |r| r.get(0))
            .unwrap();
        let ctx = core_store.fetch_context_window(anchor_id, 2, 2).unwrap().unwrap();
        assert_eq!(ctx.messages.len(), 5);
        assert_eq!(ctx.anchor_index, 2);
        assert_eq!(ctx.messages[0].display_text, "msg-3");
        assert_eq!(ctx.messages[2].display_text, "msg-5");
        assert_eq!(ctx.messages[4].display_text, "msg-7");
    }
}
