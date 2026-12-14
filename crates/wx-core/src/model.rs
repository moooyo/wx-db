use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};

/// Event kinds stored in the append-only `evidence_events` log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceEventKind {
    WxMsg,
    CsvRow,
    UserOverride,
    MediaEnrichment,
    ContactSnapshot,
}

impl EvidenceEventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WxMsg => "wx_msg",
            Self::CsvRow => "csv_row",
            Self::UserOverride => "user_override",
            Self::MediaEnrichment => "media_enrichment",
            Self::ContactSnapshot => "contact_snapshot",
        }
    }

    pub fn from_str_checked(s: &str) -> Option<Self> {
        match s {
            "wx_msg" => Some(Self::WxMsg),
            "csv_row" => Some(Self::CsvRow),
            "user_override" => Some(Self::UserOverride),
            "media_enrichment" => Some(Self::MediaEnrichment),
            "contact_snapshot" => Some(Self::ContactSnapshot),
            _ => None,
        }
    }
}

/// Direction of a chat message relative to the archive account owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDirection {
    In,
    Out,
    System,
}

impl MessageDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
            Self::System => "system",
        }
    }
}

/// Canonical financial transaction kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxKind {
    Expense,
    Income,
    Refund,
    InternalTransfer,
    Investment,
}

impl TxKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Expense => "expense",
            Self::Income => "income",
            Self::Refund => "refund",
            Self::InternalTransfer => "internal_transfer",
            Self::Investment => "investment",
        }
    }
}

/// Offline multimodal enrichment output (OCR / Whisper ASR / document text) persisted in
/// `evidence.db` and deduplicated globally by physical `blob_sha256`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaEnrichmentEnvelope {
    pub account_wxid: String,
    pub blob_sha256: String,
    pub kind: String, // "ocr" | "asr_whisper" | "doc_text"
    pub model_version: String,
    pub text_content: String,
    pub segments_json: Option<String>,
    pub confidence: Option<f64>,
}

impl MediaEnrichmentEnvelope {
    pub fn evidence_natural_key(&self) -> String {
        format!(
            "enrich:{}:{}:{}",
            self.blob_sha256, self.kind, self.model_version
        )
    }
}

/// Contact and chatroom membership snapshot persisted in `evidence.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSnapshotEnvelope {
    pub account_wxid: String,
    pub contacts: Vec<ContactEntry>,
    pub chatrooms: Vec<ChatRoomEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactEntry {
    pub wxid: String,
    pub alias: String,
    pub remark: String,
    pub nick_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRoomEntry {
    pub chatroom_id: String,
    pub members: Vec<ChatRoomMemberEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRoomMemberEntry {
    pub wxid: String,
    pub display_name: Option<String>,
}

impl ContactSnapshotEnvelope {
    /// Deterministic natural key so unchanged snapshots never append duplicate rows.
    pub fn evidence_natural_key(&self, payload_bytes: &[u8]) -> String {
        let hash = blake3::hash(payload_bytes).to_hex();
        format!("contacts:{}:{}", self.account_wxid, &hash[..24])
    }
}

/// Raw message envelope captured from WeChat's database and stored in `evidence.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMessageEnvelope {
    pub account_wxid: String,
    pub source_device: String,
    pub source_shard: String,
    pub source_local_id: i64,
    pub talker: String,
    pub server_id: i64,
    pub sort_seq: i64,
    pub create_time: i64,
    pub local_type: i64,
    pub sender: String,
    pub direction: MessageDirection,
    pub status: i64,
    pub raw_content: String,
    pub packed_info_hex: Option<String>,
}

impl RawMessageEnvelope {
    /// Deterministic BLAKE3 hash of the raw message payload for mutation/recall detection.
    pub fn content_hash(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.local_type.to_le_bytes());
        hasher.update(self.raw_content.as_bytes());
        if let Some(ref packed) = self.packed_info_hex {
            hasher.update(packed.as_bytes());
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Collector-layer natural key preserving physical coordinates and `server_id` so
    /// same-second local events and `0 -> real_id` server_id backfills are never silently dropped.
    pub fn evidence_natural_key(&self) -> String {
        let hash = &self.content_hash()[..16];
        format!(
            "wx:{}:{}:{}:{}:{}:{}",
            self.source_device,
            self.source_shard,
            self.talker,
            self.source_local_id,
            self.server_id,
            hash
        )
    }

    /// Cross-device stable canonical identity for `core.db`'s `messages` table.
    pub fn canonical_key(&self) -> String {
        let hash = self.content_hash();
        canonical_message_key(
            &self.talker,
            self.server_id,
            self.sort_seq,
            self.create_time,
            self.local_type,
            &self.sender,
            &hash,
        )
    }

    /// Split WeChat 4.x packed 64-bit `local_type` into `(msg_type, sub_type)`.
    pub fn split_type(&self) -> (u32, u32) {
        split_local_type(self.local_type)
    }
}

/// Split WeChat 4.x `local_type` into `(msg_type, sub_type)`.
///
/// Low 32 bits carry the primary message type; high 32 bits carry the sub-type.
pub fn split_local_type(local_type: i64) -> (u32, u32) {
    let raw = local_type as u64;
    let msg_type = (raw & 0xFFFF_FFFF) as u32;
    let sub_type = (raw >> 32) as u32;
    (msg_type, sub_type)
}

/// Compute the deterministic canonical key for `core.db`'s `messages` table.
pub fn canonical_message_key(
    talker: &str,
    server_id: i64,
    sort_seq: i64,
    create_time: i64,
    local_type: i64,
    sender: &str,
    content_hash: &str,
) -> String {
    if server_id > 0 {
        format!("srv:{talker}:{server_id}")
    } else {
        let mut hasher = blake3::Hasher::new();
        hasher.update(talker.as_bytes());
        hasher.update(&sort_seq.to_le_bytes());
        hasher.update(&create_time.to_le_bytes());
        hasher.update(&local_type.to_le_bytes());
        hasher.update(sender.as_bytes());
        hasher.update(content_hash.as_bytes());
        format!("fp:{}", &hasher.finalize().to_hex()[..32])
    }
}

/// Compute WeChat 4.x per-talker table name `Msg_<md5(talker)>`.
pub fn msg_table_name(talker: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(talker.as_bytes());
    format!("Msg_{}", hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_local_type_extracts_low_and_high_words() {
        // msg_type = 49, sub_type = 2000 (P2P transfer)
        let local_type = (2000_i64 << 32) | 49_i64;
        assert_eq!(split_local_type(local_type), (49, 2000));
        assert_eq!(split_local_type(1), (1, 0));
    }

    #[test]
    fn canonical_key_uses_server_id_when_positive_and_fingerprint_otherwise() {
        let k1 = canonical_message_key("wxid_a", 123456, 100, 1700000000, 1, "wxid_a", "abc");
        assert_eq!(k1, "srv:wxid_a:123456");

        let k2 = canonical_message_key("wxid_a", 0, 100, 1700000000, 10000, "sys", "abc");
        let k3 = canonical_message_key("wxid_a", 0, 101, 1700000000, 10000, "sys", "abc");
        assert!(k2.starts_with("fp:"));
        assert_ne!(k2, k3, "same-second local messages with distinct sort_seq must not collide");
    }

    #[test]
    fn msg_table_name_matches_wechat_md5_convention() {
        let name = msg_table_name("gh_3dfda90e39d6");
        assert!(name.starts_with("Msg_"));
        assert_eq!(name.len(), 4 + 32);
    }
}
