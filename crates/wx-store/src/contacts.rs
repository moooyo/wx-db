//! Lightweight in-memory pinyin and historical alias contact lookup (~100 lines).
use std::collections::{HashMap, HashSet};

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

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DirectoryMatch {
    pub field: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_title: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryPerson {
    pub handle: String,
    pub display_name: String,
    pub avatar_sha256: Option<String>,
    pub dm_room_id: Option<String>,
    pub matched: DirectoryMatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryRoom {
    pub room_id: String,
    pub title: String,
    pub kind: String,
    pub avatar_sha256: Option<String>,
    pub member_count: usize,
    pub matched: DirectoryMatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryResponse {
    pub people: Vec<DirectoryPerson>,
    pub rooms: Vec<DirectoryRoom>,
}

#[derive(Debug, Clone)]
struct IndexedAlias {
    handle: String,
    kind: String,
    display_name: String,
    room_id: String,
    field: &'static str,
    name: String,
    literal_lower: String,
    full_pinyin: String,
    initials: String,
    is_historical: bool,
}

#[derive(Debug, Clone)]
struct ProfileMeta {
    kind: String,
    display_name: String,
    avatar_sha256: Option<String>,
}

/// In-memory contact & directory index over `contacts`, `contact_aliases`, and `room_members`.
#[derive(Debug, Default)]
pub struct ContactIndex {
    aliases: Vec<IndexedAlias>,
    /// Inverted index: `handle -> indices into aliases`.
    aliases_by_handle: HashMap<String, Vec<usize>>,
    profiles: HashMap<String, ProfileMeta>,
    /// Prebuilt `handle -> (display_name, avatar_sha256)` map shared with Web handlers.
    display_map: HashMap<String, (String, Option<String>)>,
    /// `member_id -> Vec<(room_id, Option<room_nickname>)>`
    member_rooms: HashMap<String, Vec<(String, Option<String>)>>,
    /// Inverted index: `room_id -> Vec<(member_id, Option<room_nickname>)>`
    room_members_by_room: HashMap<String, Vec<(String, Option<String>)>>,
    /// `room_id -> member_count`
    room_member_counts: HashMap<String, usize>,
    /// Handles that have at least one message as `messages.room_id`
    active_rooms: HashSet<String>,
    max_updated_ms: i64,
}

impl ContactIndex {
    /// Load all contacts, historical aliases, and group memberships from `archive.db`.
    pub fn load(conn: &Connection) -> Result<Self> {
        let max_updated_ms: i64 = conn.query_row(
            "SELECT COALESCE(MAX(updated_ms), 0) FROM contacts",
            [],
            |r| r.get(0),
        )?;
        let mut profiles: HashMap<String, ProfileMeta> = HashMap::new();
        let mut aliases = Vec::new();

        // Check whether optional columns (signature, labels_json) exist (minimal unit-test schemas omit them).
        let has_extended_cols = conn
            .prepare("SELECT signature, labels_json FROM contacts LIMIT 0")
            .is_ok();

        {
            let sql = if has_extended_cols {
                "SELECT handle, kind, alias_id, nickname, remark, avatar_sha256, signature, labels_json FROM contacts ORDER BY handle"
            } else {
                "SELECT handle, kind, alias_id, nickname, remark, avatar_sha256, NULL, NULL FROM contacts ORDER BY handle"
            };
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let handle: String = row.get(0)?;
                let kind: String = row.get(1)?;
                let alias_id: Option<String> = row.get(2)?;
                let nickname: Option<String> = row.get(3)?;
                let remark: Option<String> = row.get(4)?;
                let avatar_sha256: Option<String> = row.get(5)?;
                let signature: Option<String> = row.get(6)?;
                let labels_json: Option<String> = row.get(7)?;
                let display = remark
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| nickname.as_deref().filter(|s| !s.is_empty()))
                    .or_else(|| alias_id.as_deref().filter(|s| !s.is_empty()))
                    .unwrap_or(&handle)
                    .to_string();
                profiles.insert(
                    handle.clone(),
                    ProfileMeta {
                        kind: kind.clone(),
                        display_name: display.clone(),
                        avatar_sha256,
                    },
                );

                let name_field = if kind == "group" || kind == "biz" || kind == "service" {
                    "title"
                } else {
                    "name"
                };
                for (field, cand) in [
                    ("remark", remark),
                    (name_field, nickname),
                    ("alias", alias_id),
                ] {
                    if let Some(c) = cand {
                        if !c.trim().is_empty() {
                            aliases.push(build_alias(
                                &handle, &kind, &display, "", field, &c, false,
                            ));
                        }
                    }
                }
                if let Some(sig) = signature.filter(|s| !s.trim().is_empty()) {
                    aliases.push(build_alias(
                        &handle, &kind, &display, "", "signature", &sig, false,
                    ));
                }
                if let Some(lj) = labels_json {
                    if let Ok(labels) = serde_json::from_str::<Vec<String>>(&lj) {
                        for lab in labels {
                            if !lab.trim().is_empty() {
                                aliases.push(build_alias(
                                    &handle, &kind, &display, "", "label", &lab, false,
                                ));
                            }
                        }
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
                    .map(|p| (p.kind.clone(), p.display_name.clone()))
                    .unwrap_or_else(|| ("person".to_string(), name.clone()));
                let field = if room_id.is_empty() {
                    "name"
                } else {
                    "room_nickname"
                };
                aliases.push(build_alias(
                    &handle, &kind, &display, &room_id, field, &name, true,
                ));
            }
        }

        let mut member_rooms: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
        let mut room_members_by_room: HashMap<String, Vec<(String, Option<String>)>> =
            HashMap::new();
        let mut room_member_counts: HashMap<String, usize> = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT room_id, member_id, display_name FROM room_members ORDER BY room_id, member_id",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let room_id: String = row.get(0)?;
                    let member_id: String = row.get(1)?;
                    let room_nick: Option<String> = row.get(2)?;
                    *room_member_counts.entry(room_id.clone()).or_default() += 1;
                    let clean_nick = room_nick.filter(|s| !s.trim().is_empty());
                    if let Some(nick) = &clean_nick {
                        let (kind, display) = profiles
                            .get(&member_id)
                            .map(|p| (p.kind.clone(), p.display_name.clone()))
                            .unwrap_or_else(|| ("person".to_string(), nick.clone()));
                        aliases.push(build_alias(
                            &member_id,
                            &kind,
                            &display,
                            &room_id,
                            "room_nickname",
                            nick,
                            false,
                        ));
                    } else if !profiles.contains_key(&member_id) {
                        profiles.insert(
                            member_id.clone(),
                            ProfileMeta {
                                kind: "person".to_string(),
                                display_name: member_id.clone(),
                                avatar_sha256: None,
                            },
                        );
                    }
                    room_members_by_room
                        .entry(room_id.clone())
                        .or_default()
                        .push((member_id.clone(), clean_nick.clone()));
                    member_rooms
                        .entry(member_id)
                        .or_default()
                        .push((room_id, clean_nick));
                }
            }
        }

        let mut aliases_by_handle: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, alias) in aliases.iter().enumerate() {
            aliases_by_handle
                .entry(alias.handle.clone())
                .or_default()
                .push(idx);
        }

        let mut active_rooms = HashSet::new();
        let loaded_from_stats = conn
            .prepare("SELECT room_id FROM room_stats WHERE msg_count > 0")
            .and_then(|mut stmt| {
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    if let Ok(rid) = row.get::<_, String>(0) {
                        active_rooms.insert(rid);
                    }
                }
                Ok(())
            })
            .is_ok();
        if !loaded_from_stats {
            if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT room_id FROM messages") {
                if let Ok(mut rows) = stmt.query([]) {
                    while let Ok(Some(row)) = rows.next() {
                        if let Ok(rid) = row.get::<_, String>(0) {
                            active_rooms.insert(rid);
                        }
                    }
                }
            }
        }

        // Ensure the archive owner's own account resolves to "我" when no explicit contact display name exists.
        if let Ok(owner) = conn.query_row(
            "SELECT account FROM meta WHERE singleton = 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            let owner = owner.trim();
            if !owner.is_empty() {
                match profiles.get_mut(owner) {
                    Some(meta) if meta.display_name == owner => {
                        meta.display_name = "我".to_string();
                    }
                    None => {
                        profiles.insert(
                            owner.to_string(),
                            ProfileMeta {
                                kind: "person".to_string(),
                                display_name: "我".to_string(),
                                avatar_sha256: None,
                            },
                        );
                    }
                    _ => {}
                }
            }
        }

        let display_map: HashMap<String, (String, Option<String>)> = profiles
            .iter()
            .map(|(h, p)| (h.clone(), (p.display_name.clone(), p.avatar_sha256.clone())))
            .collect();

        Ok(Self {
            aliases,
            aliases_by_handle,
            profiles,
            display_map,
            member_rooms,
            room_members_by_room,
            room_member_counts,
            active_rooms,
            max_updated_ms,
        })
    }

    pub fn max_updated_ms(&self) -> i64 {
        self.max_updated_ms
    }

    /// Borrow the prebuilt `handle -> (display_name, avatar_sha256)` lookup table.
    pub fn display_map(&self) -> &HashMap<String, (String, Option<String>)> {
        &self.display_map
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
            if matches!(a.field, "label" | "signature") {
                continue;
            }
            if let Some(room) = room_filter {
                if !a.room_id.is_empty() && a.room_id != room {
                    continue;
                }
            } else if !a.room_id.is_empty() {
                // Global search excludes room-only nicknames unless a room filter is provided.
                continue;
            }

            let Some(match_tier) = eval_tier(a, raw, &lit_q, &py_q, allow_phonetic) else {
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

    /// Match active conversations (rooms) by title, remark, pinyin, label, signature, or group member.
    /// Returns `room_id -> (rank_group, field, reason_text)` where `rank_group` 0 = direct title/name/pinyin,
    /// 1 = label/signature, 2 = group member hit.
    pub fn match_rooms(&self, query: &str) -> HashMap<String, (u8, String, String)> {
        let raw = query.trim();
        if raw.is_empty() {
            return HashMap::new();
        }
        let lit_q = raw.to_lowercase();
        let py_q = normalize_pinyin_query(raw);
        let allow_phonetic = py_q.len() >= 2 && py_q.chars().all(|c| c.is_ascii_alphanumeric());

        let mut best: HashMap<String, (u8, u8, String, String)> = HashMap::new();
        let mut record = |room_id: &str, group: u8, tier: u8, field: String, text: String| {
            match best.get(room_id) {
                Some(prev) if (prev.0, prev.1) <= (group, tier) => {}
                _ => {
                    best.insert(room_id.to_string(), (group, tier, field, text));
                }
            }
        };

        // Track matched person handles for group-member propagation.
        let mut matched_people: HashMap<String, (u8, String, Option<String>)> = HashMap::new();

        for a in &self.aliases {
            let Some(tier) = eval_tier(a, raw, &lit_q, &py_q, allow_phonetic) else {
                continue;
            };
            if a.room_id.is_empty() {
                if self.active_rooms.contains(&a.handle) {
                    let (group, field, text) = match a.field {
                        "label" => (1u8, "label".to_string(), format!("标签：{}", a.name)),
                        "signature" => (1u8, "signature".to_string(), format!("简介：{}", a.name)),
                        _ if tier >= 2 => (0u8, "pinyin".to_string(), a.name.clone()),
                        f => (0u8, f.to_string(), a.name.clone()),
                    };
                    record(&a.handle, group, tier, field, text);
                }
                if a.kind == "person" && !matches!(a.field, "signature") {
                    let display = a.display_name.clone();
                    match matched_people.get(&a.handle) {
                        Some(prev) if prev.0 <= tier => {}
                        _ => {
                            matched_people.insert(a.handle.clone(), (tier, display, None));
                        }
                    }
                }
            } else if self.active_rooms.contains(&a.room_id) {
                // Matched a room-specific nickname inside a group!
                let label = if a.name != a.display_name {
                    format!("包含：{}（{}）", a.display_name, a.name)
                } else {
                    format!("包含：{}", a.name)
                };
                record(&a.room_id, 2, tier, "member".to_string(), label);
            }
        }

        // Propagate matched people to every group chat they belong to.
        for (handle, (tier, display, _)) in matched_people {
            if let Some(rooms) = self.member_rooms.get(&handle) {
                for (rid, _) in rooms {
                    if self.active_rooms.contains(rid) {
                        record(rid, 2, tier, "member".to_string(), format!("包含：{display}"));
                    }
                }
            }
        }

        best.into_iter()
            .map(|(rid, (grp, _tier, field, text))| (rid, (grp, field, text)))
            .collect()
    }

    /// Unified directory lookup for chat sidebar ("联系人与群成员") and global search ("直达" / "联系人").
    pub fn search_directory(
        &self,
        query: &str,
        kind_filter: Option<&str>,
        room_filter: Option<&str>,
        limit: usize,
    ) -> DirectoryResponse {
        let raw = query.trim();
        let lim = if limit == 0 { 20 } else { limit.min(200) };
        let lit_q = raw.to_lowercase();
        let py_q = normalize_pinyin_query(raw);
        let allow_phonetic = py_q.len() >= 2 && py_q.chars().all(|c| c.is_ascii_alphanumeric());

        // When restricted to a specific group (`room_filter`), return matching members of that group.
        if let Some(target_room) = room_filter.map(str::trim).filter(|s| !s.is_empty()) {
            let room_title = self
                .profiles
                .get(target_room)
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| target_room.to_string());
            let mut people = Vec::new();
            if let Some(members) = self.room_members_by_room.get(target_room) {
                for (handle, rnick) in members {
                    let prof = self.profiles.get(handle);
                    let display_name = prof
                        .map(|p| p.display_name.clone())
                        .or_else(|| rnick.clone())
                        .unwrap_or_else(|| handle.clone());
                    let avatar_sha256 = prof.and_then(|p| p.avatar_sha256.clone());
                    let dm_room_id = self.active_rooms.contains(handle).then(|| handle.clone());

                    if raw.is_empty() {
                        let matched = match rnick {
                            Some(n) => DirectoryMatch {
                                field: "room_nickname".into(),
                                text: n.clone(),
                                room_id: Some(target_room.to_string()),
                                room_title: Some(room_title.clone()),
                            },
                            None => DirectoryMatch {
                                field: "name".into(),
                                text: display_name.clone(),
                                room_id: Some(target_room.to_string()),
                                room_title: Some(room_title.clone()),
                            },
                        };
                        people.push((
                            0u8,
                            DirectoryPerson {
                                handle: handle.clone(),
                                display_name,
                                avatar_sha256,
                                dm_room_id,
                                matched,
                            },
                        ));
                        continue;
                    }

                    let mut best_hit: Option<(u8, DirectoryMatch)> = None;
                    if let Some(alias_idxs) = self.aliases_by_handle.get(handle) {
                        for &idx in alias_idxs {
                            let a = &self.aliases[idx];
                            if !a.room_id.is_empty() && a.room_id != target_room {
                                continue;
                            }
                            if let Some(tier) = eval_tier(a, raw, &lit_q, &py_q, allow_phonetic) {
                                let field = if tier >= 2
                                    && a.room_id.is_empty()
                                    && !matches!(a.field, "label" | "signature")
                                {
                                    "pinyin".to_string()
                                } else {
                                    a.field.to_string()
                                };
                                let m = DirectoryMatch {
                                    field,
                                    text: a.name.clone(),
                                    room_id: Some(target_room.to_string()),
                                    room_title: Some(room_title.clone()),
                                };
                                if best_hit.as_ref().is_none_or(|b| tier < b.0) {
                                    best_hit = Some((tier, m));
                                }
                            }
                        }
                    }
                    if let Some((tier, matched)) = best_hit {
                        people.push((
                            tier,
                            DirectoryPerson {
                                handle: handle.clone(),
                                display_name,
                                avatar_sha256,
                                dm_room_id,
                                matched,
                            },
                        ));
                    }
                }
            }
            people.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.display_name.cmp(&b.1.display_name))
            });
            people.truncate(lim);
            return DirectoryResponse {
                people: people.into_iter().map(|(_, p)| p).collect(),
                rooms: Vec::new(),
            };
        }

        if raw.is_empty() {
            return DirectoryResponse {
                people: Vec::new(),
                rooms: Vec::new(),
            };
        }

        let want_people = kind_filter.is_none() || kind_filter == Some("person");
        let want_rooms = kind_filter.is_none()
            || matches!(kind_filter, Some("group" | "biz" | "service" | "room"));

        let mut best_people: HashMap<String, (bool, u8, DirectoryPerson)> = HashMap::new();
        let mut best_rooms: HashMap<String, (bool, u8, DirectoryRoom)> = HashMap::new();

        for a in &self.aliases {
            let Some(tier) = eval_tier(a, raw, &lit_q, &py_q, allow_phonetic) else {
                continue;
            };
            let is_room_kind = matches!(a.kind.as_str(), "group" | "biz" | "service");
            if is_room_kind && a.room_id.is_empty() {
                if !want_rooms {
                    continue;
                }
                if let Some(kf) = kind_filter {
                    if kf != "room" && kf != a.kind {
                        continue;
                    }
                }
                let field = if tier >= 2 && !matches!(a.field, "label" | "signature") {
                    "pinyin".to_string()
                } else {
                    a.field.to_string()
                };
                let prof = self.profiles.get(&a.handle);
                let item = DirectoryRoom {
                    room_id: a.handle.clone(),
                    title: a.display_name.clone(),
                    kind: a.kind.clone(),
                    avatar_sha256: prof.and_then(|p| p.avatar_sha256.clone()),
                    member_count: self.room_member_counts.get(&a.handle).copied().unwrap_or(0),
                    matched: DirectoryMatch {
                        field,
                        text: a.name.clone(),
                        room_id: None,
                        room_title: None,
                    },
                };
                match best_rooms.get(&a.handle) {
                    Some(prev) if (prev.0, prev.1) <= (a.is_historical, tier) => {}
                    _ => {
                        best_rooms.insert(a.handle.clone(), (a.is_historical, tier, item));
                    }
                }
            } else if !is_room_kind {
                if !want_people {
                    continue;
                }
                let field = if !a.room_id.is_empty() {
                    "room_nickname".to_string()
                } else if tier >= 2 && !matches!(a.field, "label" | "signature") {
                    "pinyin".to_string()
                } else {
                    a.field.to_string()
                };
                let (m_room_id, m_room_title) = if !a.room_id.is_empty() {
                    let rt = self
                        .profiles
                        .get(&a.room_id)
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| a.room_id.clone());
                    (Some(a.room_id.clone()), Some(rt))
                } else if let Some(first_room) = self.member_rooms.get(&a.handle).and_then(|v| v.first()) {
                    let rt = self
                        .profiles
                        .get(&first_room.0)
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| first_room.0.clone());
                    (Some(first_room.0.clone()), Some(rt))
                } else {
                    (None, None)
                };
                let prof = self.profiles.get(&a.handle);
                let item = DirectoryPerson {
                    handle: a.handle.clone(),
                    display_name: a.display_name.clone(),
                    avatar_sha256: prof.and_then(|p| p.avatar_sha256.clone()),
                    dm_room_id: self
                        .active_rooms
                        .contains(&a.handle)
                        .then(|| a.handle.clone()),
                    matched: DirectoryMatch {
                        field,
                        text: a.name.clone(),
                        room_id: m_room_id,
                        room_title: m_room_title,
                    },
                };
                match best_people.get(&a.handle) {
                    Some(prev) if (prev.0, prev.1) <= (a.is_historical, tier) => {}
                    _ => {
                        best_people.insert(a.handle.clone(), (a.is_historical, tier, item));
                    }
                }
            }
        }

        let mut people_vec: Vec<_> = best_people.into_values().collect();
        people_vec.sort_by(|a, b| (a.0, a.1, &a.2.handle).cmp(&(b.0, b.1, &b.2.handle)));
        people_vec.truncate(lim);

        let mut rooms_vec: Vec<_> = best_rooms.into_values().collect();
        rooms_vec.sort_by(|a, b| (a.0, a.1, &a.2.room_id).cmp(&(b.0, b.1, &b.2.room_id)));
        rooms_vec.truncate(lim);

        DirectoryResponse {
            people: people_vec.into_iter().map(|x| x.2).collect(),
            rooms: rooms_vec.into_iter().map(|x| x.2).collect(),
        }
    }
}

fn eval_tier(
    a: &IndexedAlias,
    raw: &str,
    lit_q: &str,
    py_q: &str,
    allow_phonetic: bool,
) -> Option<u8> {
    if a.literal_lower == lit_q || a.handle.eq_ignore_ascii_case(raw) {
        Some(0u8)
    } else if a.literal_lower.contains(lit_q) {
        Some(1u8)
    } else if allow_phonetic && a.full_pinyin.contains(py_q) {
        Some(2u8)
    } else if allow_phonetic && a.initials.contains(py_q) {
        Some(3u8)
    } else {
        None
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
    field: &'static str,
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
        field,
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
