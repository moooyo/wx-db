//! Read-only and domain query methods on [`ArchiveDb`], organized by domain.
use super::*;

mod blobs;
mod domains;
mod messages;
mod rooms;

const SQL_IN_CHUNK_SIZE: usize = 450;

/// Shared SQL expression for inferring a room's kind when `contacts.kind` is NULL.
/// Must stay in sync with [`known_system_contact`] and [`is_group_room_id`].
const ROOM_KIND_SQL: &str = "COALESCE(c.kind,
    CASE
      WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
      WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
      WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage', 'moments') THEN 'service'
      ELSE 'person'
    END)";

pub(super) fn read_message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        msg_key: r.get(1)?,
        room_id: r.get(2)?,
        sender: r.get(3)?,
        server_id: r.get(4)?,
        msg_type: r.get(5)?,
        sub_type: r.get(6)?,
        sent_ts: r.get(7)?,
        sort_seq: r.get(8)?,
        outgoing: r.get::<_, i64>(9)? != 0,
        recalled: r.get::<_, i64>(10)? != 0,
        text: r.get(11)?,
        reply_to_key: r.get(12)?,
        forwarded_json: r.get(13)?,
        note: r.get(14)?,
        tags_json: r.get(15)?,
        meta_json: r.get(16)?,
        attachments: Vec::new(),
    })
}

pub(super) fn load_message_attachments(
    conn: &Connection,
    message_ids: &[i64],
) -> Result<HashMap<i64, Vec<AttachmentRow>>> {
    let mut by_msg: HashMap<i64, Vec<AttachmentRow>> = HashMap::new();
    if message_ids.is_empty() {
        return Ok(by_msg);
    }
    for chunk in message_ids.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT ma.message_id, ma.slot, ma.role, ma.quality, ma.blob_sha256, ma.thumb_sha256,
                    ma.filename, ma.duration_ms, ma.width, ma.height,
                    b.status, b.mime, b.bytes, b.enrich_model, b.ocr_text, b.transcript_text,
                    b.transcript_segments_json
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id IN ({placeholders})
             ORDER BY ma.message_id, ma.slot"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let mid: i64 = r.get(0)?;
            by_msg.entry(mid).or_default().push(AttachmentRow {
                slot: r.get(1)?,
                role: r.get(2)?,
                quality: r.get(3)?,
                blob_sha256: r.get(4)?,
                thumb_sha256: r.get(5)?,
                filename: r.get(6)?,
                duration_ms: r.get(7)?,
                width: r.get(8)?,
                height: r.get(9)?,
                blob_status: r.get(10)?,
                mime: r.get(11)?,
                bytes: r.get(12)?,
                enrich_model: r.get(13)?,
                ocr_text: r.get(14)?,
                transcript_text: r.get(15)?,
                transcript_segments_json: r.get(16)?,
            });
        }
    }
    Ok(by_msg)
}
