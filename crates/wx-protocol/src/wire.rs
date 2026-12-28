//! Shared ingest wire types, SHA-256 helpers, and timestamps.
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::rich::RichPayload;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn validate_sha256(sha: &str) -> Result<()> {
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        bail!("invalid sha256 hex digest: {sha:?}");
    }
    Ok(())
}

// ============================================================================
// Input & Wire Types
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IngestRecord {
    Blob(BlobInput),
    Contact(ContactInput),
    Message(MessageInput),
    Recall {
        room_id: String,
        target_server_id: i64,
    },
    Article(ArticleInput),
    Statement(StatementInput),
    Moment(MomentInput),
    Transfer(TransferInput),
    RoomMembers(RoomMembersInput),
    SessionMeta(SessionMetaInput),
    FriendRequest(FriendRequestInput),
    MomentNotification(MomentNotificationInput),
    Solitaire(SolitaireInput),
    EmoticonPackage(EmoticonPackageInput),
    Emoticon(EmoticonInput),
}

#[derive(Debug, Clone, Default)]
pub struct BlobHint {
    pub bytes: Option<u64>,
    pub mime: Option<String>,
    pub media_kind: Option<String>,
}

impl IngestRecord {
    pub fn collect_blob_hints(&self, map: &mut BTreeMap<String, BlobHint>) {
        let mut add = |sha: &str, bytes: Option<u64>, mime: Option<&str>, mk: Option<&str>| {
            let e = map.entry(sha.to_string()).or_default();
            if e.bytes.is_none() {
                e.bytes = bytes;
            }
            if e.mime.is_none() {
                e.mime = mime.map(str::to_string);
            }
            if e.media_kind.is_none() {
                e.media_kind = mk.map(str::to_string);
            }
        };
        match self {
            IngestRecord::Blob(b) => {
                add(
                    &b.sha256,
                    b.bytes,
                    b.mime.as_deref(),
                    b.media_kind.as_deref(),
                );
            }
            IngestRecord::Contact(c) => {
                if let Some(av) = &c.avatar_sha256 {
                    add(av, None, None, Some("image"));
                }
            }
            IngestRecord::Message(m) => {
                for a in &m.attachments {
                    if let Some(s) = &a.blob_sha256 {
                        add(s, a.bytes, a.mime.as_deref(), Some(&a.role));
                    }
                    if let Some(t) = &a.thumb_sha256 {
                        add(t, None, None, Some("image"));
                    }
                }
            }
            IngestRecord::Article(a) => {
                if let Some(h) = &a.html_sha256 {
                    add(h, None, None, Some("html"));
                }
                for sha in a.assets.values() {
                    add(sha, None, None, Some("image"));
                }
            }
            IngestRecord::Statement(s) => {
                add(&s.blob_sha256, s.bytes, Some("text/csv"), Some("csv"));
            }
            IngestRecord::Moment(m) => {
                if let Some(mj) = &m.media_json {
                    if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(mj) {
                        for it in items {
                            if let Some(sha) = it.get("blob_sha256").and_then(|v| v.as_str()) {
                                let mk = it.get("kind").and_then(|v| v.as_str());
                                add(sha, None, None, mk);
                            }
                        }
                    }
                }
            }
            IngestRecord::Emoticon(em) => {
                if let Some(sha) = &em.blob_sha256 {
                    add(sha, None, None, Some("image"));
                }
            }
            IngestRecord::Recall { .. }
            | IngestRecord::Transfer(_)
            | IngestRecord::RoomMembers(_)
            | IngestRecord::SessionMeta(_)
            | IngestRecord::FriendRequest(_)
            | IngestRecord::MomentNotification(_)
            | IngestRecord::Solitaire(_)
            | IngestRecord::EmoticonPackage(_) => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobInput {
    pub sha256: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub media_kind: Option<String>,
    #[serde(default)]
    pub ocr_text: Option<String>,
    #[serde(default)]
    pub transcript_text: Option<String>,
    #[serde(default)]
    pub transcript_segments_json: Option<String>,
    #[serde(default)]
    pub enrich_model: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContactInput {
    pub handle: String,
    #[serde(rename = "contact_kind", default = "default_person_kind")]
    pub kind: String,
    #[serde(default)]
    pub alias_id: Option<String>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub avatar_sha256: Option<String>,
    #[serde(default)]
    pub announcement: Option<String>,
    #[serde(default)]
    pub announcement_editor: Option<String>,
    #[serde(default)]
    pub announcement_ts: Option<i64>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub labels_json: Option<String>,
    #[serde(default)]
    pub extra_json: Option<String>,
    #[serde(default)]
    pub room_nicknames: Vec<(String, String)>,
    #[serde(default)]
    pub raw_json: Option<String>,
}

fn default_person_kind() -> String {
    "person".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentInput {
    pub slot: String,
    pub role: String,
    #[serde(default = "default_none_quality")]
    pub quality: String,
    #[serde(default)]
    pub blob_sha256: Option<String>,
    #[serde(default)]
    pub thumb_sha256: Option<String>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub width: Option<i64>,
    #[serde(default)]
    pub height: Option<i64>,
}

fn default_none_quality() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageInput {
    pub msg_key: String,
    #[serde(default)]
    pub source_key: Option<String>,
    pub room_id: String,
    pub sender: String,
    #[serde(default)]
    pub server_id: Option<i64>,
    pub msg_type: i64,
    #[serde(default)]
    pub sub_type: i64,
    pub sent_ts: i64,
    pub sort_seq: i64,
    #[serde(default)]
    pub outgoing: bool,
    #[serde(default)]
    pub recalled: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reply_to_key: Option<String>,
    #[serde(default)]
    pub forwarded_json: Option<String>,
    #[serde(default)]
    pub recall_target_server_id: Option<i64>,
    #[serde(default = "default_raw_json")]
    pub raw_json: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

fn default_raw_json() -> String {
    "{}".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArticleInput {
    pub canonical_key: String,
    pub publisher_id: String,
    #[serde(default)]
    pub publisher_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub published_ts: Option<i64>,
    pub canonical_url: String,
    #[serde(default = "default_pending_state")]
    pub capture_state: String,
    #[serde(default)]
    pub html_sha256: Option<String>,
    #[serde(default)]
    pub body_text: String,
    #[serde(default)]
    pub assets: BTreeMap<String, String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub ref_msg_key: Option<String>,
    #[serde(default)]
    pub ref_item_index: i64,
}

fn default_pending_state() -> String {
    "pending".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatementInput {
    pub blob_sha256: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    pub source: String,
    #[serde(default)]
    pub period_start: Option<i64>,
    #[serde(default)]
    pub period_end: Option<i64>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentInput {
    pub tid: String,
    pub author: String,
    pub posted_ts: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub link_title: Option<String>,
    #[serde(default)]
    pub link_url: Option<String>,
    #[serde(default)]
    pub media_json: Option<String>,
    #[serde(default)]
    pub likes_json: Option<String>,
    #[serde(default)]
    pub comments_json: Option<String>,
    #[serde(default)]
    pub raw_xml: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInput {
    pub transfer_id: String,
    #[serde(rename = "transfer_kind", default = "default_transfer_kind")]
    pub kind: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub payer: Option<String>,
    #[serde(default)]
    pub receiver: Option<String>,
    #[serde(default)]
    pub server_id: Option<i64>,
    #[serde(default)]
    pub status_code: Option<i64>,
    #[serde(default)]
    pub begin_ts: Option<i64>,
    #[serde(default)]
    pub modified_ts: Option<i64>,
    #[serde(default)]
    pub raw_json: Option<String>,
}

fn default_transfer_kind() -> String {
    "transfer".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMembersInput {
    pub room_id: String,
    /// `(member_handle, optional_room_display_name)`
    pub members: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetaInput {
    pub room_id: String,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub draft: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FriendRequestInput {
    pub username: String,
    #[serde(default)]
    pub req_type: Option<i64>,
    pub ts: i64,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub is_sender: bool,
    #[serde(default)]
    pub scene: Option<i64>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub labels_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentNotificationInput {
    pub local_id: i64,
    #[serde(default)]
    pub feed_id: Option<String>,
    #[serde(default)]
    pub notif_type: Option<i64>,
    pub ts: i64,
    #[serde(default)]
    pub from_user: Option<String>,
    #[serde(default)]
    pub from_nick: Option<String>,
    #[serde(default)]
    pub to_user: Option<String>,
    #[serde(default)]
    pub to_nick: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SolitaireInput {
    pub sid: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub footer: Option<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub active_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmoticonPackageInput {
    pub package_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub introduction: Option<String>,
    #[serde(default)]
    pub copyright: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub panel_url: Option<String>,
    #[serde(default)]
    pub install_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmoticonInput {
    pub md5: String,
    #[serde(default)]
    pub package_id: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub emoticon_type: Option<i64>,
    #[serde(default)]
    pub blob_sha256: Option<String>,
    #[serde(default)]
    pub cdn_url: Option<String>,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub encrypt_url: Option<String>,
    #[serde(default)]
    pub aes_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestStats {
    pub blobs_installed: usize,
    pub contacts_upserted: usize,
    pub messages_upserted: usize,
    pub recalls_applied: usize,
    pub articles_upserted: usize,
    pub statements_upserted: usize,
    pub moments_upserted: usize,
    pub transfers_upserted: usize,
    pub room_members_upserted: usize,
    pub sessions_upserted: usize,
    pub friend_requests_upserted: usize,
    pub moment_notifications_upserted: usize,
    pub solitaires_upserted: usize,
    pub emoticon_packages_upserted: usize,
    pub emoticons_upserted: usize,
    pub skipped_blocklisted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbUpgradeQuery {
    pub thumb_sha256: String,
    pub role: String,
    /// Optional decoded-size lower bound (set for newly downloaded HD `_h.dat` images) allowing
    /// the server to also match `quality = 'original'` image attachments whose stored blob is
    /// smaller than this candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbUpgradeMatch {
    pub thumb_sha256: String,
    pub role: String,
    pub slot: String,
    pub msg_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    pub room_id: String,
    pub msg_type: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_bytes: Option<u64>,
}
