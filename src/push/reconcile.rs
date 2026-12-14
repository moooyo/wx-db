//! Evidence-based head/nested reconciliation, O(N log N) repeated-position tracking, and counts.
use super::{
    url::{push_gap, sanitize_url, BaseKey, SanitizedUrl, UrlInfo, UrlKey, UrlKind},
    xml::{ParsedDoc, RawCard},
    Candidate, CandidateOrigin, CandidateStatus, CategorySummary, Counts, Gap, GapKind,
    HeadOutcome, HeadReconciliation, LocatedValue, PublisherHint, Push, PushShape, RedactionMode,
    RedactionRecord, ScopeNotice, MAX_ALTERNATE_URLS,
};
use std::collections::BTreeMap;

struct PreparedCard {
    path: String,
    category_index: Option<usize>,
    item_position: Option<usize>,
    appmsg_type: Option<i64>,
    primary_url: Option<LocatedValue>,
    alternate_urls: Vec<LocatedValue>,
    infos: Vec<UrlInfo>,
    saw_weixin_scheme: bool,
    saw_rejected_url: bool,
    title: Option<LocatedValue>,
    summary: Option<LocatedValue>,
    cover: Option<LocatedValue>,
    author: Option<LocatedValue>,
    pub_time: Option<LocatedValue>,
    item_show_type: Option<String>,
    has_template: bool,
    has_non_article_marker: bool,
}

impl PreparedCard {
    fn from_raw(raw: RawCard, redactions: &mut Vec<RedactionRecord>, gaps: &mut Vec<Gap>) -> Self {
        let (mut primary_url, mut alternate_urls, mut infos) = (None, Vec::new(), Vec::new());
        let (mut saw_weixin_scheme, mut saw_rejected_url) = (false, false);

        for u in raw.url.into_iter().chain(raw.alt_urls) {
            match sanitize_url(&u, redactions, gaps) {
                SanitizedUrl::Http { located, info } => {
                    infos.push(*info);
                    if primary_url.is_none() {
                        primary_url = Some(located);
                    } else if alternate_urls.len() < MAX_ALTERNATE_URLS {
                        alternate_urls.push(located);
                    }
                }
                SanitizedUrl::WeixinInternal => saw_weixin_scheme = true,
                SanitizedUrl::Rejected => saw_rejected_url = true,
            }
        }
        let cover = raw
            .cover
            .and_then(|c| match sanitize_url(&c, redactions, gaps) {
                SanitizedUrl::Http { located, .. } => Some(located),
                _ => None,
            });
        Self {
            path: raw.path,
            category_index: raw.category_index,
            item_position: raw.item_position,
            appmsg_type: raw.appmsg_type,
            primary_url,
            alternate_urls,
            infos,
            saw_weixin_scheme,
            saw_rejected_url,
            title: raw.title,
            summary: raw.summary,
            cover,
            author: raw.author,
            pub_time: raw.pub_time,
            item_show_type: raw.item_show_type,
            has_template: raw.has_template,
            has_non_article_marker: raw.has_non_article_marker,
        }
    }

    fn ambiguous_link(&self) -> bool {
        self.infos.iter().any(|u| u.kind == UrlKind::Ambiguous)
    }

    fn has_service_url(&self) -> bool {
        self.infos.iter().any(|u| u.kind == UrlKind::WeChatService)
    }

    fn has_wrapper_url(&self) -> bool {
        self.saw_weixin_scheme
            || self
                .infos
                .iter()
                .any(|u| matches!(u.kind, UrlKind::WeChatWrapper | UrlKind::GenericRoot))
    }

    fn into_candidate(
        self,
        origin: CandidateOrigin,
        status: CandidateStatus,
        repeats_position_at: Option<String>,
        note: Option<String>,
    ) -> Candidate {
        Candidate {
            order: 0,
            origin,
            status,
            evidence_paths: vec![self.path],
            category_index: self.category_index,
            item_position: self.item_position,
            url: self.primary_url,
            alternate_urls: self.alternate_urls,
            title: self.title,
            summary: self.summary,
            cover: self.cover,
            author: self.author,
            pub_time: self.pub_time,
            item_show_type: self.item_show_type,
            repeats_position_at,
            notes: note.into_iter().collect(),
        }
    }
}

fn is_non_article_type(t: i64) -> bool {
    matches!(
        t,
        1 | 3 | 4 | 6 | 8 | 17 | 19 | 33 | 36 | 44 | 51 | 57 | 2000 | 2001
    )
}

fn head_rec(
    outcome: HeadOutcome,
    outer_path: Option<String>,
    matched_item_path: Option<String>,
    reason: impl Into<String>,
) -> HeadReconciliation {
    HeadReconciliation {
        outcome,
        outer_path,
        matched_item_path,
        reason: Some(reason.into()),
    }
}

pub(crate) fn reconcile(mut doc: ParsedDoc) -> Push {
    let publisher = if doc.publisher_username.is_some() || doc.publisher_name.is_some() {
        Some(PublisherHint {
            username: doc.publisher_username.take(),
            display_name: doc.publisher_name.take(),
            evidence_paths: std::mem::take(&mut doc.publisher_paths),
        })
    } else {
        None
    };

    let mut categories = Vec::with_capacity(doc.categories.len());
    let mut nested: Vec<Candidate> = Vec::new();
    let mut exact_index: BTreeMap<UrlKey, usize> = BTreeMap::new();
    let mut base_index: BTreeMap<BaseKey, usize> = BTreeMap::new();
    let (mut nested_wx_long, mut nested_wx_short) = (false, false);
    let mut declared_sum: Option<usize> = None;

    for cat in std::mem::take(&mut doc.categories) {
        let observed = cat.items.len();
        if let Some(declared) = cat.declared_count {
            declared_sum = Some(declared_sum.unwrap_or(0).saturating_add(declared));
            if declared != observed {
                push_gap(
                    &mut doc.gaps,
                    GapKind::CountMismatch,
                    &cat.path,
                    format!("category declared count {declared} but observed {observed} <item> elements"),
                );
            }
        }
        let cat_service = cat
            .category_type
            .as_deref()
            .is_some_and(|s| matches!(s.trim(), "1000" | "template" | "service"));
        categories.push(CategorySummary {
            path: cat.path,
            category_type: cat.category_type,
            name: cat.name,
            declared_count: cat.declared_count,
            observed_items: observed,
            count_matches: cat.declared_count.map(|d| d == observed),
        });

        for raw in cat.items {
            let card = PreparedCard::from_raw(raw, &mut doc.redactions, &mut doc.gaps);
            let is_service = cat_service || card.has_template || card.has_service_url();
            let (status, note) = if is_service {
                (
                    CandidateStatus::ServiceNotice,
                    Some("service notice; not an article candidate".into()),
                )
            } else if card.ambiguous_link()
                || (card.primary_url.is_some() && card.has_wrapper_url())
            {
                push_gap(
                    &mut doc.gaps,
                    GapKind::InvalidUrl,
                    &card.path,
                    "uncertain item URL or wrapper",
                );
                (CandidateStatus::Ambiguous, None)
            } else if card.primary_url.is_some() {
                (CandidateStatus::Article, None)
            } else {
                let note = if card.saw_rejected_url || card.saw_weixin_scheme {
                    Some("item URL was invalid or unsupported".into())
                } else {
                    push_gap(
                        &mut doc.gaps,
                        GapKind::MissingUrl,
                        &card.path,
                        "nested <item> has no usable URL",
                    );
                    None
                };
                (CandidateStatus::MissingUrl, note)
            };

            let item_idx = nested.len();
            let mut repeats_at = None;
            if status == CandidateStatus::Article {
                for info in &card.infos {
                    nested_wx_long |= info.kind == UrlKind::WeChatLong;
                    nested_wx_short |= info.kind == UrlKind::WeChatShort;
                    if let Some(k) = &info.exact_key {
                        if let Some(&first) = exact_index.get(k) {
                            if first < item_idx {
                                repeats_at
                                    .get_or_insert_with(|| nested[first].evidence_paths[0].clone());
                            }
                        } else {
                            exact_index.insert(k.clone(), item_idx);
                        }
                    }
                    if let Some(bk) = &info.base_key {
                        base_index.entry(bk.clone()).or_insert(item_idx);
                    }
                }
            }
            nested.push(card.into_candidate(CandidateOrigin::NestedItem, status, repeats_at, note));
        }
    }

    let appmsg_type = doc.outer.as_ref().and_then(|o| o.appmsg_type);
    let (shape, head, mut candidates) = match doc.outer.take() {
        None if nested.is_empty() => {
            let detail = if doc.root_children.is_empty() {
                format!("non-appmsg XML push under <{}>", doc.root_tag)
            } else {
                format!(
                    "non-appmsg XML push under <{}> ({})",
                    doc.root_tag,
                    doc.root_children.join(", ")
                )
            };
            push_gap(&mut doc.gaps, GapKind::NoAppmsg, &doc.root_tag, detail);
            (
                PushShape::NoAppmsg,
                head_rec(
                    HeadOutcome::None,
                    None,
                    None,
                    "no <appmsg> or <mmreader> items observed",
                ),
                Vec::new(),
            )
        }
        None => (
            PushShape::NestedOnly,
            head_rec(
                HeadOutcome::None,
                None,
                None,
                "nested <mmreader>/<category>/<item> without <appmsg>",
            ),
            nested,
        ),
        Some(raw_outer) => {
            let mut outer = PreparedCard::from_raw(raw_outer, &mut doc.redactions, &mut doc.gaps);
            outer.has_template |= doc.has_template_notice;
            outer.title = outer.title.or_else(|| doc.template_title.take());
            outer.summary = outer.summary.or_else(|| doc.template_summary.take());
            if nested.is_empty() {
                reconcile_outer_only(outer, &mut doc.gaps)
            } else {
                reconcile_outer_and_nested(
                    outer,
                    nested,
                    &exact_index,
                    &base_index,
                    nested_wx_long,
                    nested_wx_short,
                    &mut doc.gaps,
                )
            }
        }
    };

    let mut counts = Counts {
        declared_category_positions: declared_sum,
        observed_nested_items: categories.iter().map(|c| c.observed_items).sum(),
        total_candidates: candidates.len(),
        gaps: doc.gaps.len(),
        ..Default::default()
    };
    for (i, c) in candidates.iter_mut().enumerate() {
        c.order = i;
        match c.status {
            CandidateStatus::Article => counts.article_candidates += 1,
            CandidateStatus::MissingUrl => counts.missing_url_candidates += 1,
            CandidateStatus::Ambiguous => counts.ambiguous_candidates += 1,
            CandidateStatus::ServiceNotice | CandidateStatus::NonArticle => {
                counts.non_article_entries += 1
            }
        }
        if !c.status.is_non_article() && c.url.is_some() {
            counts.url_bearing_candidates += 1;
        }
        if c.repeats_position_at.is_some() {
            counts.repeated_positions += 1;
        }
    }

    Push {
        scope: ScopeNotice::default(),
        redaction: RedactionMode::Standard,
        root_tag: doc.root_tag,
        shape,
        appmsg_type,
        publisher,
        head,
        categories,
        candidates,
        counts,
        gaps: doc.gaps,
        unknown_nodes: doc.unknown_nodes,
        redactions: doc.redactions,
    }
}

fn reconcile_outer_only(
    outer: PreparedCard,
    gaps: &mut Vec<Gap>,
) -> (PushShape, HeadReconciliation, Vec<Candidate>) {
    let p = outer.path.clone();
    if outer.has_template || outer.has_service_url() {
        let h = head_rec(
            HeadOutcome::ServiceOrNonArticle,
            Some(p),
            None,
            "service template notice",
        );
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::ServiceNotice,
            None,
            Some("service notice; not an article candidate".into()),
        );
        return (PushShape::NonArticleAppmsg, h, vec![c]);
    }
    if outer.appmsg_type.is_some_and(is_non_article_type)
        || (outer.has_non_article_marker && outer.primary_url.is_none())
    {
        let msg = format!("non-article appmsg (type={:?})", outer.appmsg_type);
        let h = head_rec(HeadOutcome::ServiceOrNonArticle, Some(p), None, msg.clone());
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::NonArticle,
            None,
            Some(msg),
        );
        return (PushShape::NonArticleAppmsg, h, vec![c]);
    }
    if outer.ambiguous_link() {
        push_gap(gaps, GapKind::InvalidUrl, &p, "ambiguous URL coordinates");
        let h = head_rec(
            HeadOutcome::Unresolved,
            Some(p),
            None,
            "ambiguous URL coordinates",
        );
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::Ambiguous,
            None,
            None,
        );
        return (PushShape::OuterOnly, h, vec![c]);
    }
    if outer.has_wrapper_url() {
        let h = head_rec(
            HeadOutcome::Wrapper,
            Some(p),
            None,
            "wrapper URL without nested items",
        );
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::Ambiguous,
            None,
            Some("wrapper URL without nested items".into()),
        );
        return (PushShape::OuterOnly, h, vec![c]);
    }
    if outer.primary_url.is_none() {
        if !outer.saw_rejected_url {
            push_gap(
                gaps,
                GapKind::MissingUrl,
                &p,
                "outer <appmsg> has no usable URL",
            );
        }
        let h = head_rec(
            HeadOutcome::OuterOnly,
            Some(p),
            None,
            "outer card missing usable URL",
        );
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::MissingUrl,
            None,
            None,
        );
        return (PushShape::OuterOnly, h, vec![c]);
    }
    if let Some(t) = outer
        .appmsg_type
        .filter(|&t| t != 5 && !is_non_article_type(t))
    {
        let msg = format!("unrecognized appmsg/type={t}");
        push_gap(gaps, GapKind::UnsupportedNode, &p, msg.clone());
        let h = head_rec(HeadOutcome::Unresolved, Some(p), None, msg.clone());
        let c = outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::Ambiguous,
            None,
            Some(msg),
        );
        return (PushShape::OuterOnly, h, vec![c]);
    }
    let h = head_rec(
        HeadOutcome::OuterOnly,
        Some(p),
        None,
        "single outer <appmsg> candidate",
    );
    let c = outer.into_candidate(
        CandidateOrigin::OuterAppmsg,
        CandidateStatus::Article,
        None,
        None,
    );
    (PushShape::OuterOnly, h, vec![c])
}

fn reconcile_outer_and_nested(
    outer: PreparedCard,
    mut nested: Vec<Candidate>,
    exact_index: &BTreeMap<UrlKey, usize>,
    base_index: &BTreeMap<BaseKey, usize>,
    nested_wx_long: bool,
    nested_wx_short: bool,
    gaps: &mut Vec<Gap>,
) -> (PushShape, HeadReconciliation, Vec<Candidate>) {
    let p = outer.path.clone();
    if outer.has_template || outer.has_service_url() {
        let h = head_rec(
            HeadOutcome::ServiceOrNonArticle,
            Some(p),
            None,
            "outer service notice alongside nested items",
        );
        let mut out = vec![outer.into_candidate(
            CandidateOrigin::OuterAppmsg,
            CandidateStatus::ServiceNotice,
            None,
            Some("outer service notice".into()),
        )];
        out.extend(nested);
        return (PushShape::OuterAndNested, h, out);
    }

    let mut matches = outer
        .infos
        .iter()
        .filter_map(|u| exact_index.get(u.exact_key.as_ref()?).copied());
    let first = matches.next();
    let ambiguous = outer.ambiguous_link() || matches.any(|idx| Some(idx) != first);
    if let Some(idx) = first.filter(|_| !ambiguous) {
        let target = &mut nested[idx];
        let matched = target.evidence_paths[0].clone();
        target.origin = CandidateOrigin::OuterAndNestedItem;
        target.evidence_paths.insert(0, p.clone());
        for u in outer.primary_url.into_iter().chain(outer.alternate_urls) {
            if target.alternate_urls.len() < MAX_ALTERNATE_URLS {
                target.alternate_urls.push(u);
            }
        }
        target.title = target.title.take().or(outer.title);
        target.summary = target.summary.take().or(outer.summary);
        target.cover = target.cover.take().or(outer.cover);
        target.author = target.author.take().or(outer.author);
        target.pub_time = target.pub_time.take().or(outer.pub_time);
        let h = head_rec(
            HeadOutcome::DuplicateHead,
            Some(p),
            Some(matched),
            "outer URL matched nested item; both paths retained",
        );
        return (PushShape::OuterAndNested, h, nested);
    }

    if !ambiguous
        && (outer.has_wrapper_url() || (outer.primary_url.is_none() && !outer.saw_rejected_url))
    {
        let h = head_rec(
            HeadOutcome::Wrapper,
            Some(p),
            None,
            "outer card wraps nested items",
        );
        return (PushShape::OuterAndNested, h, nested);
    }

    let conflict_idx = outer
        .infos
        .iter()
        .filter_map(|u| u.base_key.as_ref())
        .find_map(|bk| base_index.get(bk).copied());
    let cross_form = outer.infos.iter().any(|u| match u.kind {
        UrlKind::WeChatShort => nested_wx_long,
        UrlKind::WeChatLong => nested_wx_short,
        UrlKind::GenericArticle => nested_wx_long || nested_wx_short,
        _ => false,
    });

    let unresolved = if ambiguous {
        Some((
            None,
            "conflicting URL coordinates or multiple matching item positions",
        ))
    } else if outer.saw_rejected_url {
        Some((
            None,
            "outer URL was invalid or unsupported alongside nested items",
        ))
    } else if let Some(idx) = conflict_idx {
        Some((
            Some(nested[idx].evidence_paths[0].clone()),
            "outer URL shares base coordinates with nested item but differs in signature or unknown parameters",
        ))
    } else if cross_form {
        Some((
            nested.first().map(|c| c.evidence_paths[0].clone()),
            "outer URL form cannot be reconciled with nested item URL without alias evidence",
        ))
    } else {
        None
    };

    let (head, first) = if let Some((matched, reason)) = unresolved {
        push_gap(gaps, GapKind::AmbiguousHead, &p, reason);
        (
            head_rec(HeadOutcome::Unresolved, Some(p), matched, reason),
            outer.into_candidate(
                CandidateOrigin::OuterAppmsg,
                CandidateStatus::Ambiguous,
                None,
                Some(reason.into()),
            ),
        )
    } else {
        (
            head_rec(
                HeadOutcome::DistinctHead,
                Some(p),
                None,
                "outer URL identifies a distinct head article",
            ),
            outer.into_candidate(
                CandidateOrigin::OuterAppmsg,
                CandidateStatus::Article,
                None,
                None,
            ),
        )
    };
    let mut out = Vec::with_capacity(1 + nested.len());
    out.push(first);
    out.extend(nested);
    (PushShape::OuterAndNested, head, out)
}
