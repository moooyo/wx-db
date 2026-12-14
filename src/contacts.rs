//! Lightweight in-memory pinyin and historical alias contact lookup (~100 lines).
use std::collections::HashMap;

use anyhow::Result;
use pinyin::ToPinyin;
use rusqlite::Connection;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ContactHit {
    pub handle: String,
    pub kind: String,
    pub display_name: String,
    pub matched_name: String,
    pub is_historical: bool,
    pub room_id: String,
    pub match_tier: u8,
}

#[derive(Debug, Clone)]
struct IndexedAlias {
    handle: String,
    kind: String,
    display_name: String,
    room_id: String,
    name: String,
    literal_lower: String,
    full_pinyin: String,
    initials: String,
    is_historical: bool,
}

/// In-memory contact index over `contacts` and `contact_aliases`.
#[derive(Debug, Default)]
pub struct ContactIndex {
    aliases: Vec<IndexedAlias>,
    max_updated_ms: i64,
}

impl ContactIndex {
    /// Load all contacts and historical aliases from `archive.db`.
    pub fn load(conn: &Connection) -> Result<Self> {
        let max_updated_ms: i64 = conn.query_row(
            "SELECT COALESCE(MAX(updated_ms), 0) FROM contacts",
            [],
            |r| r.get(0),
        )?;
        let mut profiles: HashMap<String, (String, String)> = HashMap::new();
        let mut aliases = Vec::new();

        {
            let mut stmt = conn.prepare(
                "SELECT handle, kind, alias_id, nickname, remark FROM contacts ORDER BY handle",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let handle: String = row.get(0)?;
                let kind: String = row.get(1)?;
                let alias_id: Option<String> = row.get(2)?;
                let nickname: Option<String> = row.get(3)?;
                let remark: Option<String> = row.get(4)?;
                let display = remark
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| nickname.as_deref().filter(|s| !s.is_empty()))
                    .or_else(|| alias_id.as_deref().filter(|s| !s.is_empty()))
                    .unwrap_or(&handle)
                    .to_string();
                profiles.insert(handle.clone(), (kind.clone(), display.clone()));

                for cand in [remark, nickname, alias_id].into_iter().flatten() {
                    if !cand.trim().is_empty() {
                        aliases.push(build_alias(&handle, &kind, &display, "", &cand, false));
                    }
                }
            }
        }

        {
            let mut stmt = conn.prepare(
                "SELECT handle, room_id, name FROM contact_aliases ORDER BY handle, room_id, name",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let handle: String = row.get(0)?;
                let room_id: String = row.get(1)?;
                let name: String = row.get(2)?;
                if name.trim().is_empty() {
                    continue;
                }
                let (kind, display) = profiles
                    .get(&handle)
                    .cloned()
                    .unwrap_or_else(|| ("person".to_string(), name.clone()));
                aliases.push(build_alias(&handle, &kind, &display, &room_id, &name, true));
            }
        }

        Ok(Self {
            aliases,
            max_updated_ms,
        })
    }

    pub fn max_updated_ms(&self) -> i64 {
        self.max_updated_ms
    }

    /// Search contacts by literal substring, full pinyin, or pinyin initials.
    ///
    /// Deterministic ranking: current profile before historical alias, then literal exact (0)
    /// < literal substring (1) < full pinyin (2) < initials (3), collapsing to best alias per handle.
    pub fn search(&self, query: &str, room_filter: Option<&str>, limit: usize) -> Vec<ContactHit> {
        let raw = query.trim();
        if raw.is_empty() || limit == 0 {
            return Vec::new();
        }
        let lit_q = raw.to_lowercase();
        let py_q = normalize_pinyin_query(raw);
        let allow_phonetic = py_q.len() >= 2 && py_q.chars().all(|c| c.is_ascii_alphanumeric());

        let mut best: HashMap<String, ContactHit> = HashMap::new();
        for a in &self.aliases {
            if let Some(room) = room_filter {
                if !a.room_id.is_empty() && a.room_id != room {
                    continue;
                }
            } else if !a.room_id.is_empty() {
                // Global search excludes room-only nicknames unless a room filter is provided.
                continue;
            }

            let tier = if a.literal_lower == lit_q || a.handle.eq_ignore_ascii_case(raw) {
                Some(0u8)
            } else if a.literal_lower.contains(&lit_q) {
                Some(1u8)
            } else if allow_phonetic && a.full_pinyin.contains(&py_q) {
                Some(2u8)
            } else if allow_phonetic && a.initials.contains(&py_q) {
                Some(3u8)
            } else {
                None
            };

            let Some(match_tier) = tier else {
                continue;
            };
            let cand = ContactHit {
                handle: a.handle.clone(),
                kind: a.kind.clone(),
                display_name: a.display_name.clone(),
                matched_name: a.name.clone(),
                is_historical: a.is_historical,
                room_id: a.room_id.clone(),
                match_tier,
            };
            match best.get(&a.handle) {
                Some(prev) if rank_key(prev) <= rank_key(&cand) => {}
                _ => {
                    best.insert(a.handle.clone(), cand);
                }
            }
        }

        let mut out: Vec<ContactHit> = best.into_values().collect();
        out.sort_by(|a, b| rank_key(a).cmp(&rank_key(b)));
        out.truncate(limit);
        out
    }
}

fn rank_key(h: &ContactHit) -> (bool, u8, &str) {
    (h.is_historical, h.match_tier, &h.handle)
}

fn build_alias(
    handle: &str,
    kind: &str,
    display_name: &str,
    room_id: &str,
    name: &str,
    is_historical: bool,
) -> IndexedAlias {
    let mut full_pinyin = String::new();
    let mut initials = String::new();
    for ch in name.chars() {
        if let Some(py) = ch.to_pinyin() {
            let plain = strip_tones_to_ascii(py.with_tone());
            if let Some(first) = plain.chars().next() {
                initials.push(first);
            }
            full_pinyin.push_str(&plain);
        } else if ch.is_ascii_alphanumeric() {
            let lc = ch.to_ascii_lowercase();
            full_pinyin.push(lc);
            initials.push(lc);
        }
    }
    IndexedAlias {
        handle: handle.to_string(),
        kind: kind.to_string(),
        display_name: display_name.to_string(),
        room_id: room_id.to_string(),
        name: name.to_string(),
        literal_lower: name.to_lowercase(),
        full_pinyin,
        initials,
        is_historical,
    }
}

fn strip_tones_to_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            'ā' | 'á' | 'ǎ' | 'à' => 'a',
            'ē' | 'é' | 'ě' | 'è' => 'e',
            'ī' | 'í' | 'ǐ' | 'ì' => 'i',
            'ō' | 'ó' | 'ǒ' | 'ò' => 'o',
            'ū' | 'ú' | 'ǔ' | 'ù' => 'u',
            'ü' | 'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' => 'v',
            'ń' | 'ň' | 'ǹ' => 'n',
            'ḿ' => 'm',
            other => other.to_ascii_lowercase(),
        };
        out.push(mapped);
    }
    out
}

fn normalize_pinyin_query(q: &str) -> String {
    strip_tones_to_ascii(&q.to_lowercase().replace("u:", "v"))
        .chars()
        .filter(|c| !matches!(c, ' ' | '\'' | '’' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinyin_initials_and_u_umlaut_lookup() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE contacts(handle TEXT PRIMARY KEY, kind TEXT NOT NULL, alias_id TEXT, nickname TEXT, remark TEXT, avatar_sha256 TEXT, raw_json TEXT, updated_ms INTEGER NOT NULL) STRICT;
             CREATE TABLE contact_aliases(handle TEXT NOT NULL, room_id TEXT NOT NULL DEFAULT '', name TEXT NOT NULL, first_seen_ms INTEGER NOT NULL, last_seen_ms INTEGER NOT NULL, PRIMARY KEY(handle, room_id, name)) STRICT, WITHOUT ROWID;
             INSERT INTO contacts VALUES('wxid_zm','person','zm_id','张明','老张',NULL,NULL,10);
             INSERT INTO contacts VALUES('wxid_lj','person',NULL,'吕静',NULL,NULL,NULL,10);
             INSERT INTO contact_aliases VALUES('wxid_zm','','明哥',1,5);
             INSERT INTO contact_aliases VALUES('wxid_zm','room_1','群里阿明',2,6);",
        )?;
        let idx = ContactIndex::load(&conn)?;
        assert_eq!(idx.search("zhangming", None, 10)[0].handle, "wxid_zm");
        assert_eq!(idx.search("zm", None, 10)[0].handle, "wxid_zm");
        assert_eq!(idx.search("lvjing", None, 10)[0].handle, "wxid_lj");
        assert_eq!(idx.search("lüjing", None, 10)[0].handle, "wxid_lj");
        assert_eq!(idx.search("lu:jing", None, 10)[0].handle, "wxid_lj");
        assert_eq!(idx.search("明哥", None, 10)[0].handle, "wxid_zm");
        assert!(idx.search("群里阿明", None, 10).is_empty());
        assert_eq!(
            idx.search("群里阿明", Some("room_1"), 10)[0].handle,
            "wxid_zm"
        );
        Ok(())
    }
}
