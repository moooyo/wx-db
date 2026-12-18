//! Contact, session, and group-name incremental WAL diffing for [`RealtimeCollector`].

use std::collections::HashMap;

use wx_protocol::{ContactInput, IngestRecord};

use crate::wechat::{
    normalize::{classify_contact_kind, md5_hex},
    wal_btree::{SqlValue, TableRow, WalDbReader},
};

use super::{RealtimeCollector, RealtimeEvent, RealtimeEventKind};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct ContactNameSnapshot {
    pub(super) alias_id: Option<String>,
    pub(super) remark: Option<String>,
    pub(super) nickname: Option<String>,
}

impl ContactNameSnapshot {
    fn is_empty(&self) -> bool {
        self.alias_id.is_none() && self.remark.is_none() && self.nickname.is_none()
    }
}

impl RealtimeCollector {
    pub(super) fn poll_contact_and_session(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        if let Some(r) = self.contact_reader.as_mut() {
            if let Ok(commits) = r.poll_commits() {
                for c in commits {
                    if r.apply_commit(&c).is_err() {
                        continue;
                    }
                    if c.checkpoint_reset {
                        diff_contacts_from_reader(
                            r,
                            &mut self.md5_to_room,
                            &mut self.contact_names,
                            now,
                            events,
                        );
                        load_md5_names_from_reader(
                            r,
                            "chat_room",
                            "username",
                            &mut self.md5_to_room,
                        );
                    } else {
                        diff_contacts_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &mut self.md5_to_room,
                            &mut self.contact_names,
                            now,
                            events,
                        );
                        load_md5_names_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &["chat_room"],
                            "username",
                            &mut self.md5_to_room,
                        );
                    }
                }
            }
        }
        if let Some(r) = self.session_reader.as_mut() {
            if let Ok(commits) = r.poll_commits() {
                for c in commits {
                    if r.apply_commit(&c).is_err() {
                        continue;
                    }
                    if c.checkpoint_reset {
                        load_md5_names_from_reader(
                            r,
                            "SessionTable",
                            "username",
                            &mut self.md5_to_room,
                        );
                    } else {
                        load_md5_names_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &["SessionTable"],
                            "username",
                            &mut self.md5_to_room,
                        );
                    }
                }
            }
        }
    }
}

fn parse_contact_name_row(
    row: &TableRow,
    user_col: Option<usize>,
    alias_col: Option<usize>,
    remark_col: Option<usize>,
    nick_col: Option<usize>,
) -> Option<(String, ContactNameSnapshot)> {
    let username = row
        .get(user_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let alias_id = row
        .get(alias_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remark = row
        .get(remark_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let nickname = row
        .get(nick_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((
        username,
        ContactNameSnapshot {
            alias_id,
            remark,
            nickname,
        },
    ))
}

pub(super) fn load_contacts_from_reader(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
) {
    let Some(schema) = reader.schema("contact").cloned() else {
        return;
    };
    let user_col = schema.col_index("username");
    let alias_col = schema.col_index("alias");
    let remark_col = schema.col_index("remark");
    let nick_col = schema.col_index("nick_name");
    if let Ok(rows) = reader.read_table_rows("contact") {
        for r in rows {
            if let Some((u, snap)) =
                parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
            {
                md5_to_room.insert(md5_hex(&u), u.clone());
                contact_names.insert(u, snap);
            }
        }
    }
}

fn apply_contact_row_diff(
    username: String,
    snap: ContactNameSnapshot,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    md5_to_room.insert(md5_hex(&username), username.clone());
    match contact_names.get(&username) {
        Some(prev) if *prev == snap => return,
        None if snap.is_empty() => {
            contact_names.insert(username, snap);
            return;
        }
        _ => {}
    }
    contact_names.insert(username.clone(), snap.clone());
    if snap.is_empty() {
        return;
    }
    let kind = classify_contact_kind(&username).to_string();
    events.push(RealtimeEvent {
        kind: RealtimeEventKind::ContactUpdate,
        observed_ms: now,
        shard: "contact.db".into(),
        record: IngestRecord::Contact(ContactInput {
            handle: username,
            kind,
            alias_id: snap.alias_id,
            nickname: snap.nickname,
            remark: snap.remark,
            ..Default::default()
        }),
        blobs: Vec::new(),
    });
}

fn diff_contacts_from_reader(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    let Some(schema) = reader.schema("contact").cloned() else {
        return;
    };
    let user_col = schema.col_index("username");
    let alias_col = schema.col_index("alias");
    let remark_col = schema.col_index("remark");
    let nick_col = schema.col_index("nick_name");
    if let Ok(rows) = reader.read_table_rows("contact") {
        for r in rows {
            if let Some((u, snap)) =
                parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
            {
                apply_contact_row_diff(u, snap, md5_to_room, contact_names, now, events);
            }
        }
    }
}

fn diff_contacts_from_changed_pages(
    reader: &mut WalDbReader,
    changed_pages: &std::collections::BTreeSet<u32>,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    for &pgno in changed_pages {
        let Some(tbl) = reader.table_for_page(pgno).map(str::to_string) else {
            continue;
        };
        if !tbl.eq_ignore_ascii_case("contact") {
            continue;
        }
        let Some(schema) = reader.schema(&tbl).cloned() else {
            continue;
        };
        let user_col = schema.col_index("username");
        let alias_col = schema.col_index("alias");
        let remark_col = schema.col_index("remark");
        let nick_col = schema.col_index("nick_name");
        if let Ok(rows) = reader.read_leaf_page_rows(pgno, &schema) {
            for r in rows {
                if let Some((u, snap)) =
                    parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
                {
                    apply_contact_row_diff(u, snap, md5_to_room, contact_names, now, events);
                }
            }
        }
    }
}

pub(super) fn load_md5_names_from_reader(
    reader: &mut WalDbReader,
    table: &str,
    col_name: &str,
    md5_to_room: &mut HashMap<String, String>,
) {
    let Some(schema) = reader.schema(table).cloned() else {
        return;
    };
    let col = schema.col_index(col_name);
    if let Ok(rows) = reader.read_table_rows(table) {
        for r in rows {
            if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                if !u.is_empty() {
                    md5_to_room.insert(md5_hex(u), u.to_string());
                }
            }
        }
    }
}

fn load_md5_names_from_changed_pages(
    reader: &mut WalDbReader,
    changed_pages: &std::collections::BTreeSet<u32>,
    allowed_tables: &[&str],
    col_name: &str,
    md5_to_room: &mut HashMap<String, String>,
) {
    for &pgno in changed_pages {
        let Some(tbl) = reader.table_for_page(pgno).map(str::to_string) else {
            continue;
        };
        if !allowed_tables
            .iter()
            .any(|t| t.eq_ignore_ascii_case(&tbl))
        {
            continue;
        }
        let Some(schema) = reader.schema(&tbl).cloned() else {
            continue;
        };
        let col = schema.col_index(col_name);
        if let Ok(rows) = reader.read_leaf_page_rows(pgno, &schema) {
            for r in rows {
                if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                    if !u.is_empty() {
                        md5_to_room.insert(md5_hex(u), u.to_string());
                    }
                }
            }
        }
    }
}
