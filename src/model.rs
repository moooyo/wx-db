//! Deterministic, room-local identity and relationship reducer.
use crate::archive::{anchor, validate_name, Fact};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Default)]
pub struct Message {
    pub room: String,
    pub sender: String,
    pub time: i64,
    pub order: i64,
    pub text: String,
    #[serde(default)]
    pub server_id: Option<u64>,
    #[serde(default)]
    pub reply: Option<u64>,
    #[serde(default)]
    pub recall: Option<u64>,
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub outgoing: Option<bool>,
    #[serde(default)]
    pub forwarded: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Attachment {
    pub room: String,
    pub target: String,
    pub slot: String,
    pub role: String,
    #[serde(default)]
    pub media_kind: Option<String>,
    pub hash: String,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Selection {
    pub hash: String,
    pub kind: String,
    pub observation: String,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Derivation {
    pub hash: String,
    pub kind: String,
    pub model: String,
    pub text: String,
    #[serde(default)]
    pub segments: Vec<Segment>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Action {
    Note {
        target: String,
        value: Option<String>,
    },
    Merge {
        targets: Vec<String>,
    },
    Distinct {
        left: String,
        right: String,
    },
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Decision {
    pub room: String,
    #[serde(flatten)]
    pub action: Action,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Name {
    pub handle: String,
    pub kind: String,
    pub scope: String,
    pub name: String,
    #[serde(default)]
    pub readings: Vec<String>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub(crate) enum Claim {
    Coverage(crate::media::RangeClaim),
    Message(Message),
    Attachment(Attachment),
    Decision(Decision),
    Name(Name),
    Derivation(Derivation),
    Selection(Selection),
}
impl Claim {
    pub fn parse(f: &Fact) -> Result<Self> {
        let value = serde_json::json!({"kind":f.stream,"data":f.payload});
        let claim: Self = serde_json::from_value(value)?;
        if let Some(room) = claim.room() {
            validate_name(room)?;
        }
        match &claim {
            Self::Coverage(range) => {
                for v in [&range.relation, &range.start, &range.end, &range.policy] {
                    validate_name(v)?;
                }
            }
            Self::Message(m) => {
                validate_name(&m.sender)?;
                ensure!(m.reply != Some(0) && m.recall != Some(0), "invalid target");
            }
            Self::Name(n) => {
                for field in [&n.handle, &n.scope, &n.kind, &n.name] {
                    validate_name(field)?;
                }
                ensure!(
                    matches!(n.kind.as_str(), "nick" | "remark" | "group" | "member"),
                    "unknown name kind"
                );
                ensure!(
                    (n.kind == "member") == (n.scope != "global"),
                    "invalid name scope"
                );
            }
            Self::Decision(d) => match &d.action {
                Action::Merge { targets } => ensure!(
                    targets.len() >= 2
                        && targets.iter().collect::<BTreeSet<_>>().len() == targets.len(),
                    "invalid merge"
                ),
                Action::Distinct { left, right } => ensure!(left != right, "cannot separate self"),
                _ => {}
            },
            Self::Attachment(a) => {
                for field in [&a.target, &a.slot, &a.role] {
                    validate_name(field)?;
                }
                validate_hash(&a.hash)?;
            }
            Self::Selection(d) => {
                validate_hash(&d.hash)?;
                validate_name(&d.observation)?;
                ensure!(
                    matches!(d.kind.as_str(), "ocr" | "voice" | "file"),
                    "unsupported selection"
                );
            }
            Self::Derivation(d) => {
                validate_hash(&d.hash)?;
                validate_name(&d.model)?;
                ensure!(
                    matches!(d.kind.as_str(), "ocr" | "voice" | "file"),
                    "unsupported derivation"
                );
                ensure!(
                    d.segments.iter().all(|s| s.start_ms <= s.end_ms),
                    "invalid interval"
                );
            }
        }
        Ok(claim)
    }
    pub fn room(&self) -> Option<&str> {
        match self {
            Self::Message(m) => Some(&m.room),
            Self::Attachment(a) => Some(&a.room),
            Self::Decision(d) => Some(&d.room),
            _ => None,
        }
    }
}
pub(crate) fn validate_hash(h: &str) -> Result<()> {
    ensure!(
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
        "invalid object digest"
    );
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Root {
    pub handle: String,
    pub anchors: Vec<String>,
    pub observations: Vec<String>,
    pub selected: String,
    pub message: Message,
    pub reply_to: Option<String>,
    pub recalled_by: Vec<String>,
    pub notes: BTreeMap<String, String>,
    pub attachments: Vec<Attachment>,
    pub conflict: bool,
}
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Issue {
    pub uid: String,
    pub reason: &'static str,
}
#[derive(Default)]
pub(crate) struct Resolution {
    pub roots: BTreeMap<String, Root>,
    pub issues: Vec<Issue>,
}
pub(crate) struct Current {
    pub uid: String,
    pub anchor: String,
    pub claim: Claim,
}
struct Groups {
    parent: Vec<usize>,
    apart: Vec<(usize, usize)>,
}
impl Groups {
    fn find(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            self.parent[i] = self.parent[self.parent[i]];
            i = self.parent[i];
        }
        i
    }
    fn join(&mut self, keys: &[usize]) -> bool {
        if keys.len() < 2 {
            return true;
        }
        let ids = keys.iter().map(|&k| self.find(k)).collect::<BTreeSet<_>>();
        for i in 0..self.apart.len() {
            let (a, b) = self.apart[i];
            if ids.contains(&self.find(a)) && ids.contains(&self.find(b)) {
                return false;
            }
        }
        let head = *ids.first().unwrap();
        for id in ids {
            self.parent[id] = head;
        }
        true
    }
}
/// Inputs are latest source versions. An action or binding references a physical anchor, never an ephemeral catalog key.
pub(crate) fn resolve(rows: &[Current]) -> Resolution {
    let mut out = Resolution::default();
    let mut msgs = BTreeMap::new();
    let mut actions = vec![];
    let mut attachments = vec![];
    for row in rows {
        match &row.claim {
            Claim::Message(m) => {
                msgs.insert(row.anchor.clone(), (row, m));
            }
            Claim::Decision(d) => actions.push((row, &d.action)),
            Claim::Attachment(a) => attachments.push((row, a)),
            _ => {}
        }
    }
    let keys = msgs
        .keys()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect::<BTreeMap<_, _>>();
    let mut groups = Groups {
        parent: (0..msgs.len()).collect(),
        apart: vec![],
    };
    let mut server: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (i, (_, m)) in msgs.values().enumerate() {
        if let Some(id) = m.server_id.filter(|v| *v > 0) {
            server.entry(id).or_default().push(i);
        }
    }
    let mut issue = |c: &Current, reason| {
        out.issues.push(Issue {
            uid: c.uid.clone(),
            reason,
        })
    };
    for (row, a) in &actions {
        if let Action::Distinct { left, right } = a {
            match (keys.get(left.as_str()), keys.get(right.as_str())) {
                (Some(&l), Some(&r)) => groups.apart.push((l, r)),
                _ => issue(row, "pending_distinct"),
            }
        }
    }
    for (row, a) in &actions {
        if let Action::Merge { targets } = a {
            let ids: Option<Vec<_>> = targets
                .iter()
                .map(|t| keys.get(t.as_str()).copied())
                .collect();
            match ids {
                None => issue(row, "pending_merge"),
                Some(v) => {
                    if !groups.join(&v) {
                        issue(row, "conflicting_merge");
                    }
                }
            }
        }
    }
    for ids in server.values() {
        groups.join(ids);
    }
    let mut members: BTreeMap<usize, Vec<_>> = BTreeMap::new();
    for (i, item) in msgs.values().enumerate() {
        members.entry(groups.find(i)).or_default().push(*item);
    }
    let mut owners = BTreeMap::new();
    let mut targets: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for items in members.values() {
        let handle = items[0].0.anchor.clone();
        let mut anchors = vec![];
        let mut observations = vec![];
        for (row, m) in items {
            anchors.push(row.anchor.clone());
            owners.insert(row.anchor.clone(), handle.clone());
            observations.push(row.uid.clone());
            if let Some(id) = m.server_id.filter(|v| *v > 0) {
                targets.entry(id).or_default().insert(handle.clone());
            }
        }
        let (selected, m) = items
            .iter()
            .max_by_key(|(r, m)| (m.revision, &r.anchor))
            .unwrap();
        let conflict = items
            .iter()
            .any(|(_, other)| other.revision == m.revision && other != m);
        if conflict {
            issue(selected, "conflicting_versions");
        }
        out.roots.insert(
            handle.clone(),
            Root {
                handle,
                anchors,
                observations,
                selected: selected.uid.clone(),
                message: (*m).clone(),
                reply_to: None,
                recalled_by: vec![],
                notes: BTreeMap::new(),
                attachments: vec![],
                conflict,
            },
        );
    }
    for (row, m) in msgs.values() {
        let source = &owners[&row.anchor];
        if out.roots[source].selected != row.uid {
            continue;
        }
        for (target, revoke) in [(m.reply, false), (m.recall, true)] {
            if let Some(id) = target {
                match targets.get(&id) {
                    None => issue(row, "pending_relation"),
                    Some(set) if set.len() != 1 => issue(row, "ambiguous_relation"),
                    Some(set) => {
                        let dest = set.first().unwrap();
                        if revoke {
                            out.roots
                                .get_mut(dest)
                                .unwrap()
                                .recalled_by
                                .push(source.clone());
                        } else {
                            out.roots.get_mut(source).unwrap().reply_to = Some(dest.clone());
                        }
                    }
                }
            }
        }
    }
    for (row, a) in actions {
        if let Action::Note { target, value } = a {
            if let Some(h) = owners.get(target) {
                if let Some(v) = value {
                    out.roots
                        .get_mut(h)
                        .unwrap()
                        .notes
                        .insert(row.anchor.clone(), v.clone());
                }
            } else {
                issue(row, "pending_note");
            }
        }
    }
    for (row, a) in attachments {
        if let Some(h) = owners.get(&a.target) {
            out.roots.get_mut(h).unwrap().attachments.push(a.clone());
        } else {
            issue(row, "pending_attachment");
        }
    }
    out
}
/// Compact internal keys are tied to their full anchor by a UNIQUE constraint in the catalog.
pub(crate) fn key(s: &str) -> i64 {
    let h = anchor(&["ordinal", s]);
    i64::from_str_radix(&h[..15], 16).unwrap()
}
