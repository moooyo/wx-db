use std::fs;
use std::path::{Path, PathBuf};

use prost::Message as ProstMessage;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use wx_core::{MessageDirection, RawMessageEnvelope};

use crate::error::CollectorError;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbCategory {
    MessageShard(u32),
    BizMessageShard(u32),
    MediaShard(u32),
    MessageResource,
    Contact,
    Session,
    HeadImage,
    Hardlink,
    Emoticon,
    Fts,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredDb {
    pub path: PathBuf,
    pub rel_path: String,
    pub category: DbCategory,
    pub size_bytes: u64,
    pub wal_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredAccount {
    pub dir_name: String,
    pub account_wxid: String,
    pub root_dir: PathBuf,
    pub db_storage_dir: PathBuf,
    pub dbs: Vec<DiscoveredDb>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatContact {
    pub username: String,
    pub alias: String,
    pub remark: String,
    pub nick_name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatChatRoomMember {
    pub user_name: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatChatRoom {
    pub username: String,
    pub owner: String,
    pub members: Vec<WechatChatRoomMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatSession {
    pub username: String,
    pub sort_timestamp: i64,
    pub summary: String,
    pub last_msg_type: Option<u32>,
    pub last_msg_sender: Option<String>,
}

#[derive(ProstMessage)]
struct RoomDataProto {
    #[prost(message, repeated, tag = "1")]
    users: Vec<RoomDataUserProto>,
}

#[derive(ProstMessage)]
struct RoomDataUserProto {
    #[prost(string, tag = "1")]
    user_name: String,
    #[prost(string, optional, tag = "2")]
    display_name: Option<String>,
}

/// Default macOS WeChat 4.x `xwechat_files` root directory.
pub fn default_macos_xwechat_root() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join("Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files")
    })
}

/// Discover WeChat 4.x account directories and classify every `.db` under `db_storage/`.
pub fn discover_wechat_accounts(xwechat_root: &Path) -> Result<Vec<DiscoveredAccount>, CollectorError> {
    let mut accounts = Vec::new();
    if !xwechat_root.is_dir() {
        return Ok(accounts);
    }

    for entry in fs::read_dir(xwechat_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let db_storage_dir = entry.path().join("db_storage");
        if !db_storage_dir.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let account_wxid = canonical_account_wxid(&dir_name);
        let dbs = discover_wechat_dbs(&db_storage_dir)?;
        accounts.push(DiscoveredAccount {
            dir_name,
            account_wxid,
            root_dir: entry.path(),
            db_storage_dir,
            dbs,
        });
    }

    accounts.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(accounts)
}

/// Recursively discover and categorize all `.db` files under `db_storage/`.
pub fn discover_wechat_dbs(db_storage_dir: &Path) -> Result<Vec<DiscoveredDb>, CollectorError> {
    let mut out = Vec::new();
    collect_dbs(db_storage_dir, db_storage_dir, &mut out)?;
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn collect_dbs(
    base: &Path,
    dir: &Path,
    out: &mut Vec<DiscoveredDb>,
) -> Result<(), CollectorError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_dbs(base, &entry.path(), out)?;
        } else if ft.is_file() && entry.path().extension().is_some_and(|e| e == "db") {
            let path = entry.path();
            let rel_path = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let category = categorize_db(&path);
            let size_bytes = entry.metadata()?.len();
            let wal_path = path.with_file_name(format!(
                "{}-wal",
                path.file_name().unwrap().to_string_lossy()
            ));
            let wal_size_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
            out.push(DiscoveredDb {
                path,
                rel_path,
                category,
                size_bytes,
                wal_size_bytes,
            });
        }
    }
    Ok(())
}

/// Classify a WeChat 4.2.1 `.db` file by stem, explicitly covering `biz_message_*.db` and `media_*.db`.
pub fn categorize_db(path: &Path) -> DbCategory {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return DbCategory::Other;
    };
    match stem {
        "contact" => DbCategory::Contact,
        "session" => DbCategory::Session,
        "head_image" => DbCategory::HeadImage,
        "hardlink" => DbCategory::Hardlink,
        "emoticon" => DbCategory::Emoticon,
        "message_resource" => DbCategory::MessageResource,
        "message_fts" | "contact_fts" | "favorite_fts" => DbCategory::Fts,
        _ => {
            if let Some(id) = stem.strip_prefix("message_").and_then(|s| s.parse::<u32>().ok()) {
                DbCategory::MessageShard(id)
            } else if let Some(id) = stem
                .strip_prefix("biz_message_")
                .and_then(|s| s.parse::<u32>().ok())
            {
                DbCategory::BizMessageShard(id)
            } else if let Some(id) = stem.strip_prefix("media_").and_then(|s| s.parse::<u32>().ok())
            {
                DbCategory::MediaShard(id)
            } else {
                DbCategory::Other
            }
        }
    }
}

/// Strip the trailing 4-hex account suffix from directory names like `wxid_abc123_ed45`.
pub fn canonical_account_wxid(dir_name: &str) -> String {
    if let Some((prefix, suffix)) = dir_name.rsplit_once('_') {
        if suffix.len() == 4
            && suffix.chars().all(|c| c.is_ascii_hexdigit())
            && prefix.contains('_')
        {
            return prefix.to_string();
        }
    }
    dir_name.to_string()
}

/// Decode WeChat 4.x `message_content` or `SessionTable.summary`, decompressing Zstd when
/// `WCDB_CT_message_content == 4` or the payload begins with Zstd magic `28 B5 2F FD`.
pub fn decode_wechat_content(raw: &[u8], wcdb_ct: Option<i64>) -> Result<String, CollectorError> {
    let is_zstd = wcdb_ct == Some(4) || (raw.len() >= 4 && raw[..4] == ZSTD_MAGIC);
    if is_zstd {
        let plain = zstd::decode_all(raw).map_err(|e| CollectorError::Zstd(e.to_string()))?;
        Ok(String::from_utf8_lossy(&plain).into_owned())
    } else {
        Ok(String::from_utf8_lossy(raw).into_owned())
    }
}

/// Read contacts from a decrypted `contact.db` snapshot.
pub fn read_contacts(conn: &Connection) -> Result<Vec<WechatContact>, CollectorError> {
    let mut stmt = conn.prepare(
        "SELECT username, COALESCE(alias, ''), COALESCE(remark, ''), COALESCE(nick_name, ''), description
         FROM contact",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(WechatContact {
            username: row.get(0)?,
            alias: row.get(1)?,
            remark: row.get(2)?,
            nick_name: row.get(3)?,
            description: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Read chatrooms and protobuf-decoded group display names from a decrypted `contact.db`.
pub fn read_chatrooms(conn: &Connection) -> Result<Vec<WechatChatRoom>, CollectorError> {
    let mut stmt =
        conn.prepare("SELECT username, COALESCE(owner, ''), ext_buffer FROM chat_room")?;
    let rows = stmt.query_map([], |row| {
        let username: String = row.get(0)?;
        let owner: String = row.get(1)?;
        let ext: Vec<u8> = row.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default();
        Ok((username, owner, ext))
    })?;

    let mut out = Vec::new();
    for r in rows {
        let (username, owner, ext) = r?;
        let members = if ext.is_empty() {
            Vec::new()
        } else {
            RoomDataProto::decode(ext.as_slice())
                .map(|p| {
                    p.users
                        .into_iter()
                        .map(|u| WechatChatRoomMember {
                            user_name: u.user_name,
                            display_name: u.display_name.filter(|s| !s.is_empty()),
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        out.push(WechatChatRoom {
            username,
            owner,
            members,
        });
    }
    Ok(out)
}

/// Read recent sessions from a decrypted `session.db` (`SessionTable`).
pub fn read_sessions(conn: &Connection) -> Result<Vec<WechatSession>, CollectorError> {
    let mut stmt = conn.prepare(
        "SELECT username, sort_timestamp, summary, last_msg_type, last_msg_sender
         FROM SessionTable
         ORDER BY sort_timestamp DESC",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();

    while let Some(row) = rows.next()? {
        let username: String = row.get(0)?;
        let sort_timestamp: i64 = row.get(1)?;
        let summary = match row.get_ref(2)? {
            ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            ValueRef::Blob(b) => decode_wechat_content(b, None).unwrap_or_default(),
            _ => String::new(),
        };
        let last_msg_type = row.get::<_, Option<i64>>(3)?.map(|v| v as u32);
        let last_msg_sender: Option<String> = row.get(4)?;
        out.push(WechatSession {
            username,
            sort_timestamp,
            summary,
            last_msg_type,
            last_msg_sender,
        });
    }
    Ok(out)
}

/// List all `Msg_<md5>` tables present in a message shard.
pub fn list_msg_tables(conn: &Connection) -> Result<Vec<String>, CollectorError> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Msg_%' ORDER BY name ASC",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Read all known `user_name` strings from a shard's `Name2Id` table (if present).
pub fn read_name2id_usernames(conn: &Connection) -> Result<Vec<String>, CollectorError> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='Name2Id'",
        [],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT user_name FROM Name2Id WHERE user_name IS NOT NULL")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Count total rows in a specific `Msg_<md5>` table.
pub fn count_table_rows(conn: &Connection, table: &str) -> Result<i64, CollectorError> {
    let sql = format!("SELECT COUNT(*) FROM [{table}]");
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

/// Read the latest `window` rows (`local_id <= max_local_id`) for Phase B hot-window mutation detection.
#[allow(clippy::too_many_arguments)]
pub fn read_table_hot_window(
    conn: &Connection,
    account_wxid: &str,
    device_id: &str,
    source_shard: &str,
    table: &str,
    talker: &str,
    max_local_id: i64,
    window: usize,
) -> Result<Vec<RawMessageEnvelope>, CollectorError> {
    if max_local_id <= 0 || window == 0 {
        return Ok(Vec::new());
    }
    read_table_messages_internal(
        conn,
        account_wxid,
        device_id,
        source_shard,
        table,
        talker,
        "WHERE m.local_id <= ?1 ORDER BY m.local_id DESC LIMIT ?2",
        max_local_id,
        window,
    )
}

/// Read incremental messages (`local_id > after_local_id`) directly by table name.
#[allow(clippy::too_many_arguments)]
pub fn read_table_messages_after_local_id(
    conn: &Connection,
    account_wxid: &str,
    device_id: &str,
    source_shard: &str,
    table: &str,
    talker: &str,
    after_local_id: i64,
    limit: usize,
) -> Result<Vec<RawMessageEnvelope>, CollectorError> {
    read_table_messages_internal(
        conn,
        account_wxid,
        device_id,
        source_shard,
        table,
        talker,
        "WHERE m.local_id > ?1 ORDER BY m.local_id ASC LIMIT ?2",
        after_local_id,
        limit,
    )
}

/// Read incremental messages (`local_id > after_local_id`) for a single talker table
/// (`Msg_<md5(talker)>`) from a decrypted `message_*.db` or `biz_message_*.db` snapshot.
#[allow(clippy::too_many_arguments)]
pub fn read_talker_messages_after_local_id(
    conn: &Connection,
    account_wxid: &str,
    device_id: &str,
    source_shard: &str,
    talker: &str,
    after_local_id: i64,
    limit: usize,
) -> Result<Vec<RawMessageEnvelope>, CollectorError> {
    let table = wx_core::msg_table_name(talker);
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [&table],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(Vec::new());
    }
    read_table_messages_after_local_id(
        conn,
        account_wxid,
        device_id,
        source_shard,
        &table,
        talker,
        after_local_id,
        limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_table_messages_internal(
    conn: &Connection,
    account_wxid: &str,
    device_id: &str,
    source_shard: &str,
    table: &str,
    talker: &str,
    where_order_limit: &str,
    bound_local_id: i64,
    limit: usize,
) -> Result<Vec<RawMessageEnvelope>, CollectorError> {
    let has_ct = column_exists(conn, table, "WCDB_CT_message_content")?;
    let has_name2id: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='Name2Id'",
        [],
        |r| r.get(0),
    )?;

    let ct_expr = if has_ct {
        "m.WCDB_CT_message_content"
    } else {
        "NULL"
    };
    let (sender_expr, join_clause) =
        if has_name2id > 0 && column_exists(conn, table, "real_sender_id")? {
            (
                "COALESCE(n.user_name, '')",
                "LEFT JOIN Name2Id n ON n.rowid = m.real_sender_id",
            )
        } else {
            ("''", "")
        };

    let sql = format!(
        "SELECT m.local_id, m.sort_seq, m.server_id, m.local_type, {sender_expr},
                m.create_time, m.message_content, m.packed_info_data, COALESCE(m.status, 0), {ct_expr}
         FROM [{table}] m
         {join_clause}
         {where_order_limit}"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params![bound_local_id, limit as i64])?;
    let mut out = Vec::new();

    while let Some(row) = rows.next()? {
        let local_id: i64 = row.get(0)?;
        let sort_seq: i64 = row.get(1)?;
        let server_id: i64 = row.get(2)?;
        let local_type: i64 = row.get(3)?;
        let sender_raw: String = row.get(4)?;
        let create_time: i64 = row.get(5)?;
        let status: i64 = row.get(8)?;
        let wcdb_ct: Option<i64> = row.get(9)?;

        let raw_content = match row.get_ref(6)? {
            ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            ValueRef::Blob(b) => decode_wechat_content(b, wcdb_ct)?,
            _ => String::new(),
        };

        let packed_info_hex = match row.get_ref(7)? {
            ValueRef::Blob(b) if !b.is_empty() => Some(hex::encode(b)),
            _ => None,
        };

        let (msg_type, _) = wx_core::split_local_type(local_type);
        let direction = if msg_type == 10000 || msg_type == 10002 {
            MessageDirection::System
        } else if sender_raw == account_wxid {
            MessageDirection::Out
        } else {
            MessageDirection::In
        };

        let sender = if sender_raw.is_empty() {
            talker.to_string()
        } else {
            sender_raw
        };

        out.push(RawMessageEnvelope {
            account_wxid: account_wxid.to_string(),
            source_device: device_id.to_string(),
            source_shard: source_shard.to_string(),
            source_local_id: local_id,
            talker: talker.to_string(),
            server_id,
            sort_seq,
            create_time,
            local_type,
            sender,
            direction,
            status,
            raw_content,
            packed_info_hex,
        });
    }

    Ok(out)
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool, CollectorError> {
    let sql = format!("PRAGMA table_info([{table}])");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == col {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorize_covers_wechat_421_shards() {
        assert_eq!(
            categorize_db(Path::new("message/message_0.db")),
            DbCategory::MessageShard(0)
        );
        assert_eq!(
            categorize_db(Path::new("message/biz_message_0.db")),
            DbCategory::BizMessageShard(0)
        );
        assert_eq!(
            categorize_db(Path::new("message/media_0.db")),
            DbCategory::MediaShard(0)
        );
        assert_eq!(
            categorize_db(Path::new("hardlink/hardlink.db")),
            DbCategory::Hardlink
        );
        assert_eq!(
            categorize_db(Path::new("head_image/head_image.db")),
            DbCategory::HeadImage
        );
    }

    #[test]
    fn canonical_account_wxid_strips_4hex_suffix() {
        assert_eq!(canonical_account_wxid("wxid_abc123_ed45"), "wxid_abc123");
        assert_eq!(canonical_account_wxid("wxid_abc123"), "wxid_abc123");
    }

    #[test]
    fn reader_extracts_zstd_messages_by_local_id_watermark() {
        let conn = Connection::open_in_memory().unwrap();
        let talker = "gh_3dfda90e39d6";
        let table = wx_core::msg_table_name(talker);
        conn.execute_batch(&format!(
            "CREATE TABLE Name2Id (rowid INTEGER PRIMARY KEY, user_name TEXT);
             INSERT INTO Name2Id VALUES (1, '{talker}');
             CREATE TABLE [{table}] (
                local_id INTEGER PRIMARY KEY,
                sort_seq INTEGER,
                server_id INTEGER,
                local_type INTEGER,
                real_sender_id INTEGER,
                create_time INTEGER,
                message_content BLOB,
                packed_info_data BLOB,
                status INTEGER,
                WCDB_CT_message_content INTEGER
             );"
        ))
        .unwrap();

        let zstd_xml = zstd::encode_all(&b"<msg><appmsg><title>voucher</title></appmsg></msg>"[..], 3)
            .unwrap();
        conn.execute(
            &format!(
                "INSERT INTO [{table}] VALUES (10, 1700000010, 5001, 49, 1, 1700000010, ?1, NULL, 3, 4)"
            ),
            [&zstd_xml],
        )
        .unwrap();

        let msgs = read_talker_messages_after_local_id(
            &conn,
            "wxid_owner",
            "mac-1",
            "biz_message_0.db",
            talker,
            0,
            50,
        )
        .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].source_local_id, 10);
        assert_eq!(msgs[0].server_id, 5001);
        assert!(msgs[0].raw_content.contains("voucher"));
    }
}
