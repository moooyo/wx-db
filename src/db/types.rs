use super::*;

// ============================================================================
// Input & Output Types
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
pub(super) struct BlobHint {
    pub(super) bytes: Option<u64>,
    pub(super) mime: Option<String>,
    pub(super) media_kind: Option<String>,
}

impl IngestRecord {
    pub(super) fn collect_blob_hints(&self, map: &mut BTreeMap<String, BlobHint>) {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseScope {
    All,
    OnlyForwards,
    OnlySystem,
    OnlyMalformed,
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

#[derive(Debug, Clone)]
pub struct BlobEnrichBatchItem {
    pub sha256: String,
    pub ocr_text: Option<String>,
    pub transcript_text: Option<String>,
    pub transcript_segments_json: Option<String>,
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

#[derive(Debug, Clone, Serialize)]
pub struct StatementImportReport {
    pub sha256: String,
    pub bytes: u64,
    pub inserted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotReport {
    pub dest: String,
    pub bytes: u64,
    pub corrupt_excluded: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeBlobReport {
    pub sha256: String,
    pub restic_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeRecordReport {
    pub entity_kind: String,
    pub id: i64,
    pub deleted_blobs: Vec<String>,
    pub blocklisted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentRow {
    pub slot: String,
    pub role: String,
    pub quality: String,
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub blob_status: Option<String>,
    pub mime: Option<String>,
    pub bytes: Option<i64>,
    pub enrich_model: Option<String>,
    pub ocr_text: Option<String>,
    pub transcript_text: Option<String>,
    pub transcript_segments_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplyPreview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<i64>,
    pub sender_name: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageArticleRef {
    pub article_id: i64,
    pub item_index: i64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher_name: Option<String>,
    pub canonical_url: String,
    pub capture_state: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageRow {
    pub id: i64,
    pub msg_key: String,
    pub room_id: String,
    pub sender: String,
    pub server_id: Option<i64>,
    pub msg_type: i64,
    pub sub_type: i64,
    pub sent_ts: i64,
    pub sort_seq: i64,
    pub outgoing: bool,
    pub recalled: bool,
    pub text: String,
    pub reply_to_key: Option<String>,
    pub forwarded_json: Option<String>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
    pub attachments: Vec<AttachmentRow>,
}

#[derive(Debug, Clone)]
pub struct RoomSearchCandidate {
    pub room_id: String,
    pub title: String,
    pub kind: String,
    pub pinned_ts: Option<i64>,
    pub last_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub title: String,
    pub kind: String,
    pub avatar_sha256: Option<String>,
    pub announcement: Option<String>,
    pub announcement_editor: Option<String>,
    pub announcement_ts: Option<i64>,
    pub owner: Option<String>,
    pub signature: Option<String>,
    pub region: Option<String>,
    pub labels_json: Option<String>,
    pub pinned_ts: Option<i64>,
    pub is_hidden: bool,
    pub draft: Option<String>,
    pub member_count: i64,
    pub message_count: i64,
    pub first_ts: Option<i64>,
    pub last_ts: i64,
    pub last_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<RoomLastMessage>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub match_info: Option<RoomMatchInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomLastMessage {
    pub sender_name: String,
    pub preview: String,
    pub msg_type: i64,
    pub sent_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMatchInfo {
    pub field: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaItem {
    pub message_id: i64,
    pub sent_ts: i64,
    pub sender: String,
    pub outgoing: bool,
    pub sender_name: String,
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: Option<i64>,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub link_title: Option<String>,
    pub link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbUpgradeQuery {
    pub thumb_sha256: String,
    pub role: String,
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
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaSender {
    pub handle: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_nickname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_sha256: Option<String>,
    pub is_self: bool,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaSendersPage {
    pub total: usize,
    pub senders: Vec<RoomMediaSender>,
}

impl RoomMediaSendersPage {
    pub fn filtered_total(&self, sender: Option<&str>) -> usize {
        match sender.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("all") => self.total,
            Some("self") | Some("me") => self
                .senders
                .iter()
                .filter(|s| s.is_self)
                .map(|s| s.count)
                .sum(),
            Some("other") => self
                .senders
                .iter()
                .filter(|s| !s.is_self)
                .map(|s| s.count)
                .sum(),
            Some(h) => self
                .senders
                .iter()
                .filter(|s| s.handle == h)
                .map(|s| s.count)
                .sum(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    pub items: Vec<RoomMediaItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlobRefItem {
    pub kind: String,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_title: Option<String>,
    pub sender_name: String,
    pub ts: i64,
    pub role: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TagCountRow {
    pub tag: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SavedSearchRow {
    pub id: i64,
    pub name: String,
    pub q: String,
    pub filters_json: String,
    pub last_seen_ts: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentNotificationPage {
    pub total: usize,
    pub items: Vec<MomentNotificationRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMemberRow {
    pub member_id: String,
    pub display_name: String,
    pub room_nickname: Option<String>,
    pub avatar_sha256: Option<String>,
    pub is_owner: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactProfile {
    pub handle: String,
    pub kind: String,
    pub alias_id: Option<String>,
    pub nickname: Option<String>,
    pub remark: Option<String>,
    pub avatar_sha256: Option<String>,
    pub signature: Option<String>,
    pub region: Option<String>,
    pub labels_json: Option<String>,
    pub extra_json: Option<String>,
    pub dm_room_id: Option<String>,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub shared_rooms: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmoticonPackageRow {
    pub package_id: String,
    pub name: Option<String>,
    pub author: Option<String>,
    pub introduction: Option<String>,
    pub copyright: Option<String>,
    pub icon_url: Option<String>,
    pub install_ts: Option<i64>,
    pub item_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmoticonRow {
    pub md5: String,
    pub package_id: Option<String>,
    pub caption: Option<String>,
    pub emoticon_type: Option<i64>,
    pub blob_sha256: Option<String>,
    pub cdn_url: Option<String>,
    pub thumb_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SolitaireRow {
    pub sid: String,
    pub room_id: Option<String>,
    pub room_title: Option<String>,
    pub title: Option<String>,
    pub header: Option<String>,
    pub footer: Option<String>,
    pub content: String,
    pub active_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendRequestRow {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub avatar_sha256: Option<String>,
    pub req_type: Option<i64>,
    pub ts: i64,
    pub content: Option<String>,
    pub is_sender: bool,
    pub scene: Option<i64>,
    pub remark: Option<String>,
    pub labels_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentNotificationRow {
    pub id: i64,
    pub local_id: i64,
    pub feed_id: Option<String>,
    pub notif_type: Option<i64>,
    pub ts: i64,
    pub from_user: Option<String>,
    pub from_nick: Option<String>,
    pub to_user: Option<String>,
    pub to_nick: Option<String>,
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentRow {
    pub id: i64,
    pub tid: String,
    pub author: String,
    pub author_name: String,
    pub author_avatar: Option<String>,
    pub posted_ts: i64,
    pub text: String,
    pub location: Option<String>,
    pub link_title: Option<String>,
    pub link_url: Option<String>,
    pub media_json: Option<String>,
    pub likes_json: Option<String>,
    pub comments_json: Option<String>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MessageTransferInfo {
    pub kind: String,
    pub status_code: Option<i64>,
    pub payer: Option<String>,
    pub receiver: Option<String>,
    pub pay_subtype: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferRow {
    pub transfer_id: String,
    pub kind: String,
    pub room_id: Option<String>,
    pub payer: Option<String>,
    pub receiver: Option<String>,
    pub server_id: Option<i64>,
    pub status_code: Option<i64>,
    pub begin_ts: Option<i64>,
    pub modified_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    #[serde(default)]
    pub is_group_split: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatementRow {
    pub id: i64,
    pub blob_sha256: String,
    pub source: String,
    pub period_start: Option<i64>,
    pub period_end: Option<i64>,
    pub filename: Option<String>,
    pub imported_ms: i64,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusSummary {
    pub archive_uid: String,
    pub account: String,
    pub messages: i64,
    pub contacts: i64,
    pub blobs_present: i64,
    pub blobs_missing: i64,
    pub blobs_purged: i64,
    pub articles_total: i64,
    pub articles_pending: i64,
    pub moments: i64,
    pub emoticons: i64,
    pub statements: i64,
    pub index_dirty: i64,
    pub last_message_ts: Option<i64>,
    pub last_ingest_ms: Option<i64>,
    pub last_verify_ms: Option<i64>,
    pub last_backup_ms: Option<i64>,
    pub corrupt_blobs: usize,
    pub ocr_done: i64,
    pub ocr_total: i64,
    pub voice_done: i64,
    pub voice_total: i64,
}

