use super::*;

pub use wx_protocol::wire::{
    ArticleInput, AttachmentInput, BlobHint, BlobInput, ContactInput, EmoticonInput,
    EmoticonPackageInput, FriendRequestInput, IngestRecord, IngestStats, MessageInput, MomentInput,
    MomentNotificationInput, RoomMembersInput, SessionMetaInput, SolitaireInput, StatementInput,
    ThumbUpgradeMatch, ThumbUpgradeQuery, TransferInput,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseScope {
    All,
    OnlyForwards,
    OnlySystem,
    OnlyMalformed,
}

#[derive(Debug, Clone)]
pub struct BlobEnrichBatchItem {
    pub sha256: String,
    pub ocr_text: Option<String>,
    pub transcript_text: Option<String>,
    pub transcript_segments_json: Option<String>,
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ReplyPreview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<i64>,
    pub sender_name: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    #[serde(skip_serializing)]
    #[cfg_attr(feature = "ts", ts(skip))]
    pub meta_json: Option<String>,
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomLastMessage {
    pub sender_name: String,
    pub preview: String,
    pub msg_type: i64,
    pub sent_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomMatchInfo {
    pub field: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomMediaItem {
    pub message_id: i64,
    pub sent_ts: i64,
    pub sender: String,
    pub outgoing: bool,
    pub sender_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_avatar: Option<String>,
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_video_sha256: Option<String>,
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

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomMediaPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    pub items: Vec<RoomMediaItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TagCountRow {
    pub tag: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MomentNotificationPage {
    pub total: usize,
    pub items: Vec<MomentNotificationRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomCalendarResponse {
    pub years: Vec<i32>,
    pub months: BTreeMap<String, usize>,
    pub days: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MomentAuthorStat {
    pub handle: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_sha256: Option<String>,
    pub count: usize,
    pub is_self: bool,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MomentStatsResponse {
    pub years: Vec<i32>,
    pub months: BTreeMap<String, usize>,
    pub authors: Vec<MomentAuthorStat>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RoomMemberRow {
    pub member_id: String,
    pub display_name: String,
    pub room_nickname: Option<String>,
    pub avatar_sha256: Option<String>,
    pub is_owner: bool,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SolitaireRow {
    pub sid: String,
    pub room_id: Option<String>,
    pub room_title: Option<String>,
    pub title: Option<String>,
    pub header: Option<String>,
    pub footer: Option<String>,
    pub content: String,
    pub active_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArticleBlobKind {
    Html,
    Asset,
}

#[derive(Debug, Clone)]
pub struct ArticleBlobReplacement {
    pub kind: ArticleBlobKind,
    pub old_sha: String,
    pub new_sha: String,
    pub new_bytes: u64,
    pub new_mime: Option<String>,
    pub new_media_kind: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ArticleBlobReplaceOutcome {
    pub replaced: usize,
    pub blobs_removed: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageReuseReport {
    pub thumbs_upgraded: usize,
    pub hd_upgraded: usize,
    pub messages_dirtied: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOrphanBlobsOptions {
    /// Minimum blob age in seconds (`first_seen_ms` and physical file `mtime`) before pruning
    /// (default 86,400 = 24 hours) so in-flight uploads are never touched.
    pub min_age_secs: u64,
    /// Maximum orphan blobs to prune in one pass (`0` = unlimited).
    pub limit: usize,
    /// When `true`, report eligible orphan blobs and reclaimable bytes without deleting anything.
    pub dry_run: bool,
}

impl Default for PruneOrphanBlobsOptions {
    fn default() -> Self {
        Self {
            min_age_secs: 86_400,
            limit: 0,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneOrphanBlobsReport {
    pub candidates: usize,
    pub candidate_bytes: u64,
    pub removed_blobs: usize,
    pub removed_files: usize,
    pub bytes_reclaimed: u64,
    pub skipped_recent: usize,
    pub dry_run: bool,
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
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moment_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moment_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moment_thumb_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_sha256: Option<String>,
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
    pub friend_requests: i64,
    pub solitaires: i64,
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

#[derive(Debug, Clone, Serialize)]
pub struct MaintenanceJobRow {
    pub name: String,
    pub last_started_ms: Option<i64>,
    pub last_finished_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_code: Option<String>,
    pub run_count: i64,
}

