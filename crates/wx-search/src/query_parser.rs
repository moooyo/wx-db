use serde::{Deserialize, Serialize};
use tantivy::query::{AllQuery, BooleanQuery, Occur, PhraseQuery, Query, RangeQuery, RegexQuery, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Schema};
use tantivy::Term;

use crate::error::SearchError;
use crate::normalize::{is_cjk, normalize_string};
use crate::tokenizer::tokenize_bigram_tokens;

/// Structured user search request supporting both UI filter controls and power syntax.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    pub talker: Option<String>,
    pub sender: Option<String>,
    pub msg_type: Option<u32>,
    pub hit_kind: Option<String>,
    pub after_time: Option<i64>,
    pub before_time: Option<i64>,
    pub include_hidden: bool,
    pub limit: usize,
}

/// Parsed power filters + clean highlightable text terms extracted from `SearchRequest`.
#[derive(Debug)]
pub struct CompiledQuery {
    pub tantivy_query: Box<dyn Query>,
    pub highlight_terms: Vec<String>,
}

/// Compile a `SearchRequest` (including `in:`, `from:`, `type:`, `after:`, `before:`, `has:forwarded`)
/// into a Tantivy query tree + highlight terms.
pub fn compile_search_query(
    req: &SearchRequest,
    schema: &Schema,
) -> Result<CompiledQuery, SearchError> {
    let f_talker = schema.get_field("talker").unwrap();
    let f_sender = schema.get_field("sender").unwrap();
    let f_create_time = schema.get_field("create_time").unwrap();
    let f_msg_type = schema.get_field("msg_type").unwrap();
    let f_hit_kind = schema.get_field("hit_kind").unwrap();
    let f_is_hidden = schema.get_field("is_hidden").unwrap();
    let f_bigram = schema.get_field("body_bigram").unwrap();
    let f_unigram = schema.get_field("body_unigram").unwrap();

    let mut talker = req.talker.clone();
    let mut sender = req.sender.clone();
    let mut msg_type = req.msg_type;
    let mut hit_kind = req.hit_kind.clone();
    let mut after_time = req.after_time;
    let mut before_time = req.before_time;
    let mut raw_terms = Vec::<String>::new();

    for token in req.query.split_whitespace() {
        if let Some(v) = token.strip_prefix("in:") {
            if !v.is_empty() {
                talker = Some(v.to_string());
            }
        } else if let Some(v) = token.strip_prefix("from:") {
            if !v.is_empty() {
                sender = Some(v.to_string());
            }
        } else if let Some(v) = token.strip_prefix("type:") {
            msg_type = parse_type_alias(v);
        } else if let Some(v) = token.strip_prefix("after:") {
            after_time = v.parse::<i64>().ok().or(after_time);
        } else if let Some(v) = token.strip_prefix("before:") {
            before_time = v.parse::<i64>().ok().or(before_time);
        } else if token == "has:forwarded" {
            hit_kind = Some("forwarded".to_string());
        } else if !token.is_empty() {
            raw_terms.push(token.to_string());
        }
    }

    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();

    // Enforce privacy isolation at the Tantivy layer by default.
    if !req.include_hidden {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_u64(f_is_hidden, 0),
                IndexRecordOption::Basic,
            )),
        ));
    }

    if let Some(ref t) = talker {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(f_talker, t),
                IndexRecordOption::Basic,
            )),
        ));
    }
    if let Some(ref s) = sender {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(f_sender, s),
                IndexRecordOption::Basic,
            )),
        ));
    }
    if let Some(mt) = msg_type {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_u64(f_msg_type, mt as u64),
                IndexRecordOption::Basic,
            )),
        ));
    }
    if let Some(ref hk) = hit_kind {
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(
                Term::from_field_text(f_hit_kind, hk),
                IndexRecordOption::Basic,
            )),
        ));
    }
    if after_time.is_some() || before_time.is_some() {
        let lo = after_time.unwrap_or(i64::MIN);
        let hi = before_time.unwrap_or(i64::MAX);
        clauses.push((
            Occur::Must,
            Box::new(RangeQuery::new_i64_bounds(
                "create_time".to_string(),
                std::ops::Bound::Included(lo),
                std::ops::Bound::Included(hi),
            )),
        ));
    }
    let _ = f_create_time;

    let term_count = raw_terms.len();
    for (idx, term) in raw_terms.iter().enumerate() {
        let is_last = idx + 1 == term_count;
        if let Some(q) = build_term_subquery(term, is_last, f_bigram, f_unigram)? {
            clauses.push((Occur::Must, q));
        }
    }

    let tantivy_query: Box<dyn Query> = if clauses.is_empty() {
        Box::new(AllQuery)
    } else {
        Box::new(BooleanQuery::new(clauses))
    };

    Ok(CompiledQuery {
        tantivy_query,
        highlight_terms: raw_terms,
    })
}

fn build_term_subquery(
    raw_term: &str,
    allow_latin_prefix: bool,
    f_bigram: Field,
    f_unigram: Field,
) -> Result<Option<Box<dyn Query>>, SearchError> {
    let norm = normalize_string(raw_term);
    let chars: Vec<char> = norm.chars().collect();
    if chars.is_empty() {
        return Ok(None);
    }

    // 1-character CJK term -> route to compact positionless `body_unigram`.
    if chars.len() == 1 && is_cjk(chars[0]) {
        return Ok(Some(Box::new(TermQuery::new(
            Term::from_field_text(f_unigram, &norm),
            IndexRecordOption::Basic,
        ))));
    }

    // Pure ASCII alphanumeric word -> exact match or prefix match for trailing typing token.
    if chars.iter().all(|c| c.is_ascii_alphanumeric()) {
        if allow_latin_prefix && chars.len() >= 2 {
            let pattern = format!("{norm}.*");
            let rq = RegexQuery::from_pattern(&pattern, f_bigram)
                .map_err(|e| SearchError::QueryParse(e.to_string()))?;
            return Ok(Some(Box::new(rq)));
        }
        return Ok(Some(Box::new(TermQuery::new(
            Term::from_field_text(f_bigram, &norm),
            IndexRecordOption::WithFreqs,
        ))));
    }

    // Multi-char CJK or mixed CJK+Latin -> tokenize with exact same WxCjkBigramTokenizer
    // and enforce strict adjacency via PhraseQuery(slop = 0).
    let toks = tokenize_bigram_tokens(&norm);
    match toks.len() {
        0 => Ok(None),
        1 => Ok(Some(Box::new(TermQuery::new(
            Term::from_field_text(f_bigram, &toks[0].text),
            IndexRecordOption::WithFreqs,
        )))),
        _ => {
            let terms_with_offset: Vec<(usize, Term)> = toks
                .iter()
                .map(|t| (t.position, Term::from_field_text(f_bigram, &t.text)))
                .collect();
            let mut pq = PhraseQuery::new_with_offset(terms_with_offset);
            pq.set_slop(0);
            Ok(Some(Box::new(pq)))
        }
    }
}

fn parse_type_alias(v: &str) -> Option<u32> {
    match v.to_ascii_lowercase().as_str() {
        "text" => Some(1),
        "image" => Some(3),
        "voice" => Some(34),
        "video" => Some(43),
        "location" => Some(48),
        "pay" | "link" | "file" | "app" | "forwarded" => Some(49),
        other => other.parse::<u32>().ok(),
    }
}
