//! Bounded single-pass `quick-xml` streaming parser for offline WeChat push XML.
use super::{
    url::{push_gap, push_redaction},
    Gap, GapKind, LocatedValue, RedactionKind, RedactionRecord, MAX_ALTERNATE_URLS,
    MAX_ATTRS_PER_ELEMENT, MAX_CATEGORIES, MAX_DEPTH, MAX_EVENTS, MAX_INPUT_BYTES, MAX_ITEMS,
    MAX_PATH_BYTES, MAX_TAG_BYTES, MAX_TEXT_BYTES, MAX_UNKNOWN_NODES,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use quick_xml::{
    events::{BytesStart, Event},
    Reader,
};
use std::collections::BTreeMap;

/// Unified raw card extracted from either outer `<appmsg>` or a nested `<item>`.
#[derive(Default)]
pub(crate) struct RawCard {
    pub path: String,
    pub category_index: Option<usize>,
    pub item_position: Option<usize>,
    pub appmsg_type: Option<i64>,
    pub title: Option<LocatedValue>,
    pub summary: Option<LocatedValue>,
    pub url: Option<LocatedValue>,
    pub alt_urls: Vec<LocatedValue>,
    pub cover: Option<LocatedValue>,
    pub author: Option<LocatedValue>,
    pub pub_time: Option<LocatedValue>,
    pub item_show_type: Option<String>,
    pub has_template: bool,
    pub has_non_article_marker: bool,
}

#[derive(Default)]
pub(crate) struct RawCategory {
    pub path: String,
    pub category_type: Option<String>,
    pub name: Option<String>,
    pub declared_count: Option<usize>,
    pub items: Vec<RawCard>,
}

#[derive(Default)]
pub(crate) struct ParsedDoc {
    pub root_tag: String,
    pub root_children: Vec<String>,
    pub outer: Option<RawCard>,
    pub has_mmreader: bool,
    pub has_template_notice: bool,
    pub template_title: Option<LocatedValue>,
    pub template_summary: Option<LocatedValue>,
    pub categories: Vec<RawCategory>,
    pub publisher_username: Option<String>,
    pub publisher_name: Option<String>,
    pub publisher_paths: Vec<String>,
    pub gaps: Vec<Gap>,
    pub unknown_nodes: Vec<String>,
    pub redactions: Vec<RedactionRecord>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Root,
    Appmsg,
    Mmreader,
    Publisher,
    Template,
    Category,
    Item(usize, usize),
    Capture(Target),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    RootSender,
    RootRecipient,
    Outer,
    Publisher,
    Template,
    Category(usize),
    Item(usize, usize),
}

struct Frame {
    tag: String,
    path: String,
    role: Role,
    child_counts: BTreeMap<String, usize>,
    text: String,
}

pub(crate) fn validate_raw_bytes(raw: &[u8]) -> Result<()> {
    ensure!(!raw.is_empty(), "empty push XML");
    ensure!(
        raw.len() <= MAX_INPUT_BYTES,
        "push XML exceeds maximum size of {} bytes",
        MAX_INPUT_BYTES
    );
    ensure!(!raw.contains(&0), "push XML contains NUL byte");
    if matches!(
        raw,
        [0x1f, 0x8b, ..] | [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x78, 0x9c | 0xda, ..]
    ) {
        bail!("compressed push payload is unsupported; decompress within policy bounds first");
    }
    Ok(())
}

pub(crate) fn parse_xml(xml: &str) -> Result<ParsedDoc> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    reader.config_mut().expand_empty_elements = false;
    reader.config_mut().trim_text(false);

    let mut doc = ParsedDoc::default();
    let mut stack: Vec<Frame> = Vec::new();
    let (mut ignored_depth, mut events, mut items_seen, mut total_text, mut root_seen) =
        (0usize, 0usize, 0usize, 0usize, false);

    loop {
        let ev = reader.read_event().context("malformed push XML")?;
        events += 1;
        ensure!(
            events <= MAX_EVENTS,
            "push XML exceeds maximum event count of {}",
            MAX_EVENTS
        );

        match ev {
            Event::Decl(decl) => {
                if let Some(enc) = decl.encoding() {
                    let enc = enc.context("invalid XML declaration encoding")?;
                    let s = std::str::from_utf8(enc.as_ref()).context("non-UTF-8 encoding")?;
                    ensure!(
                        s.eq_ignore_ascii_case("utf-8") || s.eq_ignore_ascii_case("utf8"),
                        "unsupported XML encoding '{}'; only UTF-8 is accepted",
                        s
                    );
                }
            }
            Event::DocType(_) => bail!("DOCTYPE and external entities are forbidden"),
            Event::PI(_) => bail!("XML processing instructions are forbidden"),
            Event::Comment(_) => {}
            Event::Start(e) => {
                if ignored_depth > 0 {
                    validate_ignored(&e, stack.len() + ignored_depth + 1)?;
                    ignored_depth += 1;
                } else if let Some(frame) =
                    open(&e, &mut stack, &mut doc, &mut items_seen, &mut root_seen)?
                {
                    stack.push(frame);
                } else {
                    ignored_depth = 1;
                }
            }
            Event::Empty(e) => {
                if ignored_depth > 0 {
                    validate_ignored(&e, stack.len() + ignored_depth + 1)?;
                } else if let Some(frame) =
                    open(&e, &mut stack, &mut doc, &mut items_seen, &mut root_seen)?
                {
                    finish(frame, &mut doc);
                }
            }
            Event::Text(e) => {
                let s = e.unescape().context("invalid or unsupported XML entity")?;
                if stack.is_empty() && ignored_depth == 0 {
                    ensure!(
                        s.trim().is_empty(),
                        "unexpected text outside root XML element"
                    );
                } else if ignored_depth == 0 {
                    append_text(stack.last_mut().unwrap(), &s, &mut total_text)?;
                }
            }
            Event::CData(e) => {
                ensure!(
                    !stack.is_empty() || ignored_depth > 0,
                    "CDATA outside root XML element"
                );
                let s = std::str::from_utf8(e.as_ref()).context("invalid UTF-8 in CDATA")?;
                if ignored_depth == 0 {
                    append_text(stack.last_mut().unwrap(), s, &mut total_text)?;
                }
            }
            Event::End(_) => {
                if ignored_depth > 0 {
                    ignored_depth -= 1;
                } else {
                    let frame = stack
                        .pop()
                        .ok_or_else(|| anyhow!("unexpected closing tag"))?;
                    finish(frame, &mut doc);
                }
            }
            Event::Eof => break,
        }
    }

    ensure!(root_seen, "missing root XML element");
    ensure!(
        stack.is_empty() && ignored_depth == 0,
        "unclosed XML element"
    );
    Ok(doc)
}

fn validate_ignored(e: &BytesStart<'_>, depth: usize) -> Result<()> {
    ensure!(
        depth <= MAX_DEPTH,
        "push XML exceeds maximum nesting depth of {}",
        MAX_DEPTH
    );
    ensure!(
        e.name().as_ref().len() <= MAX_TAG_BYTES,
        "XML tag exceeds length limit"
    );
    let mut n = 0usize;
    for attr in e.attributes() {
        let attr = attr.context("malformed XML attribute")?;
        n += 1;
        ensure!(
            n <= MAX_ATTRS_PER_ELEMENT,
            "XML element exceeds attribute limit"
        );
        attr.unescape_value()
            .context("invalid or unsupported entity in attribute")?;
    }
    Ok(())
}

fn append_text(frame: &mut Frame, chunk: &str, total: &mut usize) -> Result<()> {
    if matches!(frame.role, Role::Capture(_)) {
        *total = total.saturating_add(chunk.len());
        ensure!(
            *total <= MAX_TEXT_BYTES,
            "push XML exceeds maximum decoded text size"
        );
        frame.text.push_str(chunk);
    }
    Ok(())
}

/// Returns `Ok(None)` when the element starts an ignored subtree (zero frame allocation).
fn open(
    e: &BytesStart<'_>,
    stack: &mut [Frame],
    doc: &mut ParsedDoc,
    items_seen: &mut usize,
    root_seen: &mut bool,
) -> Result<Option<Frame>> {
    ensure!(
        stack.len() < MAX_DEPTH,
        "push XML exceeds maximum nesting depth of {}",
        MAX_DEPTH
    );
    let name = e.name();
    ensure!(
        name.as_ref().len() <= MAX_TAG_BYTES,
        "XML tag exceeds length limit"
    );
    let tag = std::str::from_utf8(name.as_ref())
        .context("non-UTF-8 XML tag")?
        .to_string();

    let parent_role = stack.last().map(|f| f.role);
    let need_cat_attrs = parent_role == Some(Role::Mmreader) && tag == "category";
    let (mut cat_type, mut cat_count, mut attr_count) = (None, None, 0usize);
    for attr in e.attributes() {
        let attr = attr.context("malformed XML attribute")?;
        attr_count += 1;
        ensure!(
            attr_count <= MAX_ATTRS_PER_ELEMENT,
            "XML element exceeds attribute limit"
        );
        let val = attr
            .unescape_value()
            .context("invalid or unsupported entity in attribute")?;
        if need_cat_attrs {
            match attr.key.as_ref() {
                b"type" => cat_type = Some(val.into_owned()),
                b"count" => cat_count = Some(val.into_owned()),
                _ => {}
            }
        }
    }

    let path = if let Some(parent) = stack.last_mut() {
        let count = parent.child_counts.entry(tag.clone()).or_default();
        let idx = *count;
        *count += 1;
        let next = if tag == "category" || tag == "item" || idx > 0 {
            format!("{}/{}[{}]", parent.path, tag, idx)
        } else {
            format!("{}/{}", parent.path, tag)
        };
        ensure!(
            next.len() <= MAX_PATH_BYTES,
            "XML path exceeds length limit"
        );
        next
    } else {
        ensure!(!*root_seen, "multiple root XML elements");
        *root_seen = true;
        doc.root_tag = tag.clone();
        tag.clone()
    };

    let role = match (parent_role, tag.as_str()) {
        (None, "appmsg") => {
            doc.outer = Some(RawCard {
                path: path.clone(),
                ..Default::default()
            });
            Some(Role::Appmsg)
        }
        (None, "mmreader") => {
            doc.has_mmreader = true;
            Some(Role::Mmreader)
        }
        (None, _) => Some(Role::Root),

        (Some(Role::Root), t) => {
            if doc.root_children.len() < 16 {
                doc.root_children.push(tag.clone());
            }
            match t {
                "appmsg" if doc.outer.is_none() => {
                    doc.outer = Some(RawCard {
                        path: path.clone(),
                        ..Default::default()
                    });
                    Some(Role::Appmsg)
                }
                "appmsg" => {
                    push_unknown(&mut doc.unknown_nodes, &path);
                    push_gap(
                        &mut doc.gaps,
                        GapKind::UnsupportedNode,
                        &path,
                        "multiple <appmsg> nodes unsupported",
                    );
                    None
                }
                "mmreader" => {
                    doc.has_mmreader = true;
                    Some(Role::Mmreader)
                }
                "fromusername" => Some(Role::Capture(Target::RootSender)),
                "tousername" => Some(Role::Capture(Target::RootRecipient)),
                "appinfo" | "scene" | "commenturl" => None,
                _ => {
                    if doc.outer.is_some() || doc.has_mmreader {
                        push_unknown(&mut doc.unknown_nodes, &path);
                    }
                    None
                }
            }
        }

        (Some(Role::Appmsg), "mmreader") => {
            doc.has_mmreader = true;
            Some(Role::Mmreader)
        }
        (Some(Role::Appmsg), t) => match t {
            "title" | "des" | "digest" | "summary" | "type" | "url" | "lowurl" | "thumburl"
            | "cover" | "sourcedisplayname" | "sourceusername" | "author" | "writer"
            | "pub_time" | "pubtime" => Some(Role::Capture(Target::Outer)),
            "weappinfo" | "wcpayinfo" | "payinfo" | "finderFeed" | "findernamecard"
            | "recorditem" | "appattach" | "refermsg" => {
                if let Some(o) = &mut doc.outer {
                    o.has_non_article_marker = true;
                }
                None
            }
            "template_header" | "template_detail" | "template_op_type" | "tplid" => {
                if let Some(o) = &mut doc.outer {
                    o.has_template = true;
                }
                Some(Role::Template)
            }
            "action" | "showtype" | "content" | "contentattr" | "dataurl" | "lowdataurl"
            | "extinfo" | "md5" | "statextstr" | "webviewshared" | "secretmsg" | "commenturl"
            | "appinfo" => None,
            _ => {
                push_unknown(&mut doc.unknown_nodes, &path);
                None
            }
        },

        (Some(Role::Mmreader), "category") => {
            ensure!(
                doc.categories.len() < MAX_CATEGORIES,
                "push XML exceeds category limit"
            );
            let mut cat = RawCategory {
                path: path.clone(),
                category_type: cat_type,
                ..Default::default()
            };
            if let Some(raw_count) = cat_count {
                match raw_count.trim().parse::<usize>() {
                    Ok(n) => cat.declared_count = Some(n),
                    Err(_) => push_gap(
                        &mut doc.gaps,
                        GapKind::InvalidDeclaredCount,
                        &format!("{path}/@count"),
                        "invalid category count",
                    ),
                }
            }
            doc.categories.push(cat);
            Some(Role::Category)
        }
        (Some(Role::Mmreader), "publisher") => Some(Role::Publisher),
        (
            Some(Role::Mmreader),
            "template_header" | "template_detail" | "template_op_type" | "tplid",
        ) => {
            doc.has_template_notice = true;
            Some(Role::Template)
        }
        (Some(Role::Mmreader), "forbid_forward" | "newmsgid" | "account_type") => None,
        (Some(Role::Mmreader), _) => {
            push_unknown(&mut doc.unknown_nodes, &path);
            None
        }

        (Some(Role::Publisher), "username" | "nickname") => Some(Role::Capture(Target::Publisher)),
        (Some(Role::Publisher), _) => None,

        (Some(Role::Template), "title" | "word" | "des" | "digest") => {
            Some(Role::Capture(Target::Template))
        }
        (Some(Role::Template), _) => Some(Role::Template),

        (Some(Role::Category), t) => {
            let ci = doc.categories.len() - 1;
            match t {
                "item" => {
                    *items_seen += 1;
                    ensure!(
                        *items_seen <= MAX_ITEMS,
                        "push XML exceeds maximum item count of {}",
                        MAX_ITEMS
                    );
                    let pos = doc.categories[ci].items.len();
                    doc.categories[ci].items.push(RawCard {
                        path: path.clone(),
                        category_index: Some(ci),
                        item_position: Some(pos),
                        ..Default::default()
                    });
                    Some(Role::Item(ci, pos))
                }
                "name" | "count" => Some(Role::Capture(Target::Category(ci))),
                "topnew" | "release_time" | "type" => None,
                _ => {
                    push_unknown(&mut doc.unknown_nodes, &path);
                    None
                }
            }
        }

        (Some(Role::Item(ci, ii)), t) => match t {
            "title" | "url" | "shorturl" | "longurl" | "summary" | "digest" | "cover"
            | "cover_235_1" | "cover_1_1" | "cover_16_9" | "pic_url" | "author" | "writer"
            | "pub_time" | "pubtime" | "itemshowtype" => Some(Role::Capture(Target::Item(ci, ii))),
            "template_detail" | "template_header" => {
                doc.categories[ci].items[ii].has_template = true;
                None
            }
            "del_flag" | "contentattr" | "play_length" | "sources" | "styles" | "native_url"
            | "appmsg_like_type" | "is_pay_subscribe" | "pic_urls" | "voiceid" | "tid"
            | "nonce_id" | "vid" | "tweetid" | "fileid" | "msgid" | "idx" | "weappinfo" => None,
            _ => {
                push_unknown(&mut doc.unknown_nodes, &path);
                None
            }
        },

        _ => None,
    };

    Ok(role.map(|r| Frame {
        tag,
        path,
        role: r,
        child_counts: BTreeMap::new(),
        text: String::new(),
    }))
}

fn finish(frame: Frame, doc: &mut ParsedDoc) {
    let Role::Capture(target) = frame.role else {
        return;
    };
    let val = frame.text.trim();
    if val.is_empty() {
        return;
    }
    let lv = LocatedValue {
        path: frame.path.clone(),
        value: val.to_string(),
    };
    match target {
        Target::RootRecipient => push_redaction(
            &mut doc.redactions,
            &frame.path,
            RedactionKind::RecipientIdentifier,
            None,
        ),
        Target::RootSender if val.starts_with("gh_") => {
            set_publisher(
                &mut doc.publisher_username,
                &mut doc.publisher_paths,
                frame.path,
                val,
            );
        }
        Target::RootSender => push_redaction(
            &mut doc.redactions,
            &frame.path,
            RedactionKind::PersonalSenderIdentifier,
            None,
        ),
        Target::Publisher if frame.tag == "username" => {
            set_publisher(
                &mut doc.publisher_username,
                &mut doc.publisher_paths,
                frame.path,
                val,
            );
        }
        Target::Publisher => {
            set_publisher(
                &mut doc.publisher_name,
                &mut doc.publisher_paths,
                frame.path,
                val,
            );
        }
        Target::Template => {
            let slot = if frame.tag == "title" {
                &mut doc.template_title
            } else {
                &mut doc.template_summary
            };
            if slot.is_none() {
                *slot = Some(lv);
            }
        }
        Target::Category(ci) if frame.tag == "name" => {
            set_publisher(
                &mut doc.publisher_name,
                &mut doc.publisher_paths,
                frame.path,
                val,
            );
            doc.categories[ci].name = Some(val.to_string());
        }
        Target::Category(ci) => match val.parse::<usize>() {
            Ok(n) => match doc.categories[ci].declared_count {
                Some(prev) if prev != n => push_gap(
                    &mut doc.gaps,
                    GapKind::CountMismatch,
                    &frame.path,
                    format!("category <count> ({n}) disagrees with @count ({prev})"),
                ),
                None => doc.categories[ci].declared_count = Some(n),
                _ => {}
            },
            Err(_) => push_gap(
                &mut doc.gaps,
                GapKind::InvalidDeclaredCount,
                &frame.path,
                "invalid category <count>",
            ),
        },
        Target::Outer => match frame.tag.as_str() {
            "sourceusername" => set_publisher(
                &mut doc.publisher_username,
                &mut doc.publisher_paths,
                frame.path,
                val,
            ),
            "sourcedisplayname" => set_publisher(
                &mut doc.publisher_name,
                &mut doc.publisher_paths,
                frame.path,
                val,
            ),
            _ => {
                if let Some(card) = &mut doc.outer {
                    apply_card_field(card, &frame.tag, lv, &mut doc.gaps);
                }
            }
        },
        Target::Item(ci, ii) => apply_card_field(
            &mut doc.categories[ci].items[ii],
            &frame.tag,
            lv,
            &mut doc.gaps,
        ),
    }
}

fn apply_card_field(card: &mut RawCard, tag: &str, lv: LocatedValue, gaps: &mut Vec<Gap>) {
    match tag {
        "title" if card.title.is_none() => card.title = Some(lv),
        "title" => push_gap(
            gaps,
            GapKind::DuplicateField,
            &lv.path,
            "duplicate <title> field",
        ),
        "des" | "digest" | "summary" if card.summary.is_none() => card.summary = Some(lv),
        "type" => match lv.value.parse::<i64>() {
            Ok(n) => card.appmsg_type = Some(n),
            Err(_) => push_gap(
                gaps,
                GapKind::UnsupportedNode,
                &lv.path,
                "non-integer appmsg/type",
            ),
        },
        "url" if card.url.is_none() => card.url = Some(lv),
        "url" => {
            if card.alt_urls.is_empty() {
                push_gap(
                    gaps,
                    GapKind::DuplicateField,
                    &lv.path,
                    "duplicate <url> field",
                );
            }
            if card.alt_urls.len() < MAX_ALTERNATE_URLS {
                card.alt_urls.push(lv);
            }
        }
        "longurl" | "shorturl" | "lowurl" if card.alt_urls.len() < MAX_ALTERNATE_URLS => {
            card.alt_urls.push(lv);
        }
        "cover" => card.cover = Some(lv),
        "thumburl" | "cover_235_1" | "cover_1_1" | "cover_16_9" | "pic_url"
            if card.cover.is_none() =>
        {
            card.cover = Some(lv);
        }
        "author" | "writer" if card.author.is_none() => card.author = Some(lv),
        "pub_time" | "pubtime" if card.pub_time.is_none() => card.pub_time = Some(lv),
        "itemshowtype" if card.item_show_type.is_none() => card.item_show_type = Some(lv.value),
        _ => {}
    }
}

fn set_publisher(slot: &mut Option<String>, paths: &mut Vec<String>, path: String, val: &str) {
    if slot.is_none() {
        *slot = Some(val.to_string());
    }
    if paths.len() < 8 && !paths.contains(&path) {
        paths.push(path);
    }
}

fn push_unknown(unknowns: &mut Vec<String>, path: &str) {
    if unknowns.len() < MAX_UNKNOWN_NODES {
        unknowns.push(path.to_string());
    }
}
