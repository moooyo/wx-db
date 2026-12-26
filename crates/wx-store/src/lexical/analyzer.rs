//! `mixed-clause-v1` lexical analyzer, query syntax parser, term encoders, and span highlighter.
//!
//! All character classifications follow Unicode 17.0 CJK Unified and Compatibility Ideograph blocks
//! and preserve original UTF-8 byte spans without global NFKC, accent stripping, or script folding.

use std::collections::HashSet;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tantivy::tokenizer::{PreTokenizedString, Token};

use super::st_table;

/// Search matching mode controlling strict literal vs query-time relaxed matching.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    /// Strict `mixed-clause-v1` literal phrase and boolean matching.
    #[default]
    Exact,
    /// Query-time relaxed matching: punctuation resilience, Simplified/Traditional folding,
    /// bigram quorum coverage, ASCII typo tolerance, and `"..."` exact phrase pins.
    Smart,
}

impl SearchMode {
    /// Parses an API/CLI mode string (`"exact"` or `"smart"`), defaulting to `Smart` when absent.
    pub fn parse_api(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("exact") => SearchMode::Exact,
            _ => SearchMode::Smart,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            SearchMode::Exact => "exact",
            SearchMode::Smart => "smart",
        }
    }
}

/// One parsed query clause carrying whether strict exact phrase semantics were requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryClause {
    pub units: Vec<Unit>,
    pub exact: bool,
}

/// Minimum ASCII letter length eligible for query-time distance-1 fuzzy matching.
pub(crate) const MIN_ASCII_FUZZY_LEN: usize = 4;

/// Maximum Simplified/Traditional variant combinations generated for a single adjacent pair.
const MAX_PAIR_VARIANTS: usize = 16;

/// Maximum Simplified/Traditional full phrase variants generated for exact phrase boosting.
const MAX_PHRASE_VARIANTS: usize = 8;

/// Version identifier committed into index metadata.
pub const ANALYZER_VERSION: &str = "mixed-clause-v1";

/// Maximum UTF-8 byte length of a single encoded unit or pair term.
pub const MAX_ENCODED_TERM_BYTES: usize = 1024;

/// Maximum token position permitted within a single passage.
pub const MAX_POSITION: u32 = 1_000_000;

/// Maximum number of passages permitted in one root document.
pub const MAX_PASSAGES_PER_DOC: usize = 4_096;

/// Maximum UTF-8 byte length of a single query string (`text` or `exclude`).
pub const MAX_QUERY_BYTES: usize = 4_096;

/// Maximum number of clauses permitted in a query string (`text` or `exclude`).
pub const MAX_QUERY_CLAUSES: usize = 32;

/// Maximum number of units permitted in a single contiguous clause.
pub const MAX_UNITS_PER_CLAUSE: usize = 128;

/// Normalized unit class under `mixed-clause-v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnitClass {
    Han,
    Letter,
    Digit,
    Connector,
}

impl UnitClass {
    #[inline]
    fn tag(self) -> char {
        match self {
            UnitClass::Han => 'h',
            UnitClass::Letter => 'l',
            UnitClass::Digit => 'd',
            UnitClass::Connector => 'c',
        }
    }

    #[inline]
    fn is_bridgeable(self) -> bool {
        matches!(self, UnitClass::Han | UnitClass::Letter | UnitClass::Digit)
    }
}

/// One normalized lexical unit with its half-open original UTF-8 byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub class: UnitClass,
    pub norm: String,
    pub start: usize,
    pub end: usize,
}

/// Result of scanning a passage or single clause.
#[derive(Debug, Clone)]
pub struct ScanOutput {
    pub runs: Vec<Vec<Unit>>,
    pub had_unconsumed: bool,
}

/// Pre-tokenized postings payload for one passage.
#[derive(Debug, Clone)]
pub struct AnalyzedPassage {
    pub pair_tokens: Vec<Token>,
    pub unit_terms: Vec<String>,
}

/// Returns `true` if `c` is a supported Han ideograph (Unicode 17.0 CJK Unified + Compatibility).
#[inline]
pub fn is_han(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x3400..=0x4DBF       // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs (BMP)
        | 0xF900..=0xFA6D     // CJK Compatibility Ideographs (part 1)
        | 0xFA70..=0xFAD9     // CJK Compatibility Ideographs (part 2)
        | 0x20000..=0x2A6DF   // CJK Unified Ideographs Extension B
        | 0x2A700..=0x2B739   // CJK Unified Ideographs Extension C
        | 0x2B740..=0x2B81D   // CJK Unified Ideographs Extension D
        | 0x2B820..=0x2CEA1   // CJK Unified Ideographs Extension E
        | 0x2CEB0..=0x2EBE0   // CJK Unified Ideographs Extension F
        | 0x2EBF0..=0x2EE5D   // CJK Unified Ideographs Extension I
        | 0x2F800..=0x2FA1D   // CJK Compatibility Ideographs Supplement
        | 0x30000..=0x3134A   // CJK Unified Ideographs Extension G
        | 0x31350..=0x323AF   // CJK Unified Ideographs Extension H
        | 0x323B0..=0x3347F   // CJK Unified Ideographs Extension J
    )
}

/// Returns `true` if `c` is a combining mark, variation selector, or joiner that must stay attached
/// to its preceding base scalar so sequences are never cut or silently stripped.
#[inline]
fn is_combining_or_variation(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x0300..=0x036F       // Combining Diacritical Marks
        | 0x1AB0..=0x1AFF     // Combining Diacritical Marks Extended
        | 0x1DC0..=0x1DFF     // Combining Diacritical Marks Supplement
        | 0x200D              // Zero Width Joiner
        | 0x20D0..=0x20FF     // Combining Diacritical Marks for Symbols
        | 0x302A..=0x302F     // Ideographic / Hangul combining tone marks
        | 0x3099..=0x309A     // Combining Katakana-Hiragana voiced sound marks
        | 0xFE00..=0xFE0F     // Variation Selectors
        | 0xFE20..=0xFE2F     // Combining Half Marks
        | 0xE0100..=0xE01EF   // Variation Selectors Supplement (IVS)
    )
}

/// Returns `true` if `c` is a horizontal space eligible for cross-class bridging inside passages.
#[inline]
fn is_horizontal_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\u{00A0}' | '\u{3000}')
}

/// Returns `true` if `c` separates unquoted Boolean clauses in a query string.
#[inline]
fn is_query_separator(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{00A0}' | '\u{3000}')
}

/// Folds full-width ASCII (`U+FF01..=U+FF5E`) to ASCII without applying global NFKC.
#[inline]
fn fold_fullwidth_ascii(c: char) -> char {
    let cp = c as u32;
    if (0xFF01..=0xFF5E).contains(&cp) {
        // Safe: 0xFF01..=0xFF5E maps strictly to 0x21..=0x7E.
        char::from_u32(cp - 0xFEE0).unwrap_or(c)
    } else {
        c
    }
}

#[derive(Debug, Clone, Copy)]
enum RawAtom {
    Han(char),
    Letter(u8),
    Digit(u8),
    PotentialConnector(u8),
    HorizSpace,
    Other,
}

impl RawAtom {
    #[inline]
    fn is_alnum(self) -> bool {
        matches!(self, RawAtom::Letter(_) | RawAtom::Digit(_))
    }
}

#[derive(Debug, Clone, Copy)]
struct RawSpan {
    atom: RawAtom,
    start: usize,
    end: usize,
}

/// Reads the next base scalar (absorbing any trailing combining marks / variation selectors)
/// starting at `offset` in `text`.
#[inline]
fn next_raw_span(text: &str, offset: usize) -> Option<RawSpan> {
    let rest = &text[offset..];
    let mut chars = rest.char_indices();
    let (_, base) = chars.next()?;
    let mut end = offset + base.len_utf8();
    let mut has_extender = false;

    for (rel_idx, next_c) in chars {
        if is_combining_or_variation(next_c) {
            has_extender = true;
            end = offset + rel_idx + next_c.len_utf8();
        } else {
            break;
        }
    }

    let atom = if has_extender || is_combining_or_variation(base) {
        // Never strip accents/variation selectors or split a combining sequence.
        RawAtom::Other
    } else if is_horizontal_space(base) {
        RawAtom::HorizSpace
    } else if is_han(base) {
        RawAtom::Han(base)
    } else {
        let folded = fold_fullwidth_ascii(base);
        if folded.is_ascii_alphabetic() {
            RawAtom::Letter(folded.to_ascii_lowercase() as u8)
        } else if folded.is_ascii_digit() {
            RawAtom::Digit(folded as u8)
        } else if matches!(folded, '.' | '-' | '_') {
            RawAtom::PotentialConnector(folded as u8)
        } else {
            RawAtom::Other
        }
    };

    Some(RawSpan {
        atom,
        start: offset,
        end,
    })
}

/// Scans `text` according to `mixed-clause-v1`, returning contiguous unit runs and whether any
/// unconsumed characters (unsupported chars, hard boundaries, or unbridged spaces) were seen.
pub fn scan_text(text: &str) -> ScanOutput {
    let mut runs: Vec<Vec<Unit>> = Vec::new();
    let mut current_run: Vec<Unit> = Vec::new();
    let mut had_unconsumed = false;

    let mut pos = 0usize;
    let mut prev_unit_class: Option<UnitClass> = None;
    let mut prev_atom_was_alnum = false;
    let mut pending_horiz_space = false;
    let mut hard_gap = false;

    while let Some(span) = next_raw_span(text, pos) {
        pos = span.end;

        match span.atom {
            RawAtom::HorizSpace => {
                if prev_unit_class.is_none() || hard_gap {
                    had_unconsumed = true;
                } else {
                    pending_horiz_space = true;
                }
                prev_atom_was_alnum = false;
            }
            RawAtom::Other => {
                had_unconsumed = true;
                hard_gap = true;
                pending_horiz_space = false;
                prev_atom_was_alnum = false;
                if !current_run.is_empty() {
                    runs.push(std::mem::take(&mut current_run));
                }
            }
            RawAtom::PotentialConnector(b) => {
                let next_is_alnum = next_raw_span(text, pos).is_some_and(|n| n.atom.is_alnum());
                if prev_atom_was_alnum && !pending_horiz_space && !hard_gap && next_is_alnum {
                    current_run.push(Unit {
                        class: UnitClass::Connector,
                        norm: (b as char).to_string(),
                        start: span.start,
                        end: span.end,
                    });
                    prev_unit_class = Some(UnitClass::Connector);
                    prev_atom_was_alnum = false;
                } else {
                    had_unconsumed = true;
                    hard_gap = true;
                    pending_horiz_space = false;
                    prev_atom_was_alnum = false;
                    if !current_run.is_empty() {
                        runs.push(std::mem::take(&mut current_run));
                    }
                }
            }
            RawAtom::Han(c) => {
                let can_continue = if hard_gap || current_run.is_empty() {
                    false
                } else if pending_horiz_space {
                    prev_unit_class
                        .is_some_and(|prev| prev.is_bridgeable() && prev != UnitClass::Han)
                } else {
                    true
                };

                if pending_horiz_space && !can_continue {
                    had_unconsumed = true;
                }
                if !can_continue && !current_run.is_empty() {
                    runs.push(std::mem::take(&mut current_run));
                }

                let mut s = String::with_capacity(c.len_utf8());
                s.push(c);
                current_run.push(Unit {
                    class: UnitClass::Han,
                    norm: s,
                    start: span.start,
                    end: span.end,
                });
                prev_unit_class = Some(UnitClass::Han);
                prev_atom_was_alnum = false;
                pending_horiz_space = false;
                hard_gap = false;
            }
            RawAtom::Letter(first_b) => {
                let mut norm = String::new();
                norm.push(first_b as char);
                let start = span.start;
                let mut end = span.end;
                while let Some(next) = next_raw_span(text, pos) {
                    if let RawAtom::Letter(b) = next.atom {
                        norm.push(b as char);
                        end = next.end;
                        pos = next.end;
                    } else {
                        break;
                    }
                }

                let can_continue = if hard_gap || current_run.is_empty() {
                    false
                } else if pending_horiz_space {
                    prev_unit_class
                        .is_some_and(|prev| prev.is_bridgeable() && prev != UnitClass::Letter)
                } else {
                    true
                };

                if pending_horiz_space && !can_continue {
                    had_unconsumed = true;
                }
                if !can_continue && !current_run.is_empty() {
                    runs.push(std::mem::take(&mut current_run));
                }

                current_run.push(Unit {
                    class: UnitClass::Letter,
                    norm,
                    start,
                    end,
                });
                prev_unit_class = Some(UnitClass::Letter);
                prev_atom_was_alnum = true;
                pending_horiz_space = false;
                hard_gap = false;
            }
            RawAtom::Digit(first_b) => {
                let mut norm = String::new();
                norm.push(first_b as char);
                let start = span.start;
                let mut end = span.end;
                while let Some(next) = next_raw_span(text, pos) {
                    if let RawAtom::Digit(b) = next.atom {
                        norm.push(b as char);
                        end = next.end;
                        pos = next.end;
                    } else {
                        break;
                    }
                }

                let can_continue = if hard_gap || current_run.is_empty() {
                    false
                } else if pending_horiz_space {
                    prev_unit_class
                        .is_some_and(|prev| prev.is_bridgeable() && prev != UnitClass::Digit)
                } else {
                    true
                };

                if pending_horiz_space && !can_continue {
                    had_unconsumed = true;
                }
                if !can_continue && !current_run.is_empty() {
                    runs.push(std::mem::take(&mut current_run));
                }

                current_run.push(Unit {
                    class: UnitClass::Digit,
                    norm,
                    start,
                    end,
                });
                prev_unit_class = Some(UnitClass::Digit);
                prev_atom_was_alnum = true;
                pending_horiz_space = false;
                hard_gap = false;
            }
        }
    }

    if pending_horiz_space {
        // Trailing horizontal space had no following unit to bridge to.
        had_unconsumed = true;
    }

    if !current_run.is_empty() {
        runs.push(current_run);
    }

    ScanOutput {
        runs,
        had_unconsumed,
    }
}

/// Encodes a single unit term.
///
/// The four normalized alphabets (`Han`, ASCII lowercase `Letter`, ASCII `Digit`, and ASCII
/// `Connector` `.`, `-`, `_`) are mutually disjoint, so the normalized string itself unambiguously
/// identifies both the unit class and value.
#[inline]
pub fn encode_unit(unit: &Unit) -> Result<&str> {
    if unit.norm.len() > MAX_ENCODED_TERM_BYTES {
        bail!(
            "encoded unit term length {} exceeds budget {}",
            unit.norm.len(),
            MAX_ENCODED_TERM_BYTES
        );
    }
    Ok(&unit.norm)
}

/// Encodes an adjacent pair `(left, right)` within the same run.
///
/// - Two Han units use the raw concatenated UTF-8 form (leading byte `>= 0xE0`) on the hot path.
/// - All other pairs use the disjoint, length-delimited ASCII-prefixed encoding
///   `"{c1}{c2}{len1}:{u1}{u2}"` so unit classes and boundaries are always unambiguously
///   recoverable and never collide with Han+Han terms.
pub fn encode_pair(left: &Unit, right: &Unit) -> Result<String> {
    let encoded = if left.class == UnitClass::Han && right.class == UnitClass::Han {
        let mut s = String::with_capacity(left.norm.len() + right.norm.len());
        s.push_str(&left.norm);
        s.push_str(&right.norm);
        s
    } else {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(left.norm.len() + right.norm.len() + 8);
        s.push(left.class.tag());
        s.push(right.class.tag());
        let _ = write!(s, "{}:", left.norm.len());
        s.push_str(&left.norm);
        s.push_str(&right.norm);
        s
    };

    if encoded.len() > MAX_ENCODED_TERM_BYTES {
        bail!(
            "encoded pair term length {} exceeds budget {}",
            encoded.len(),
            MAX_ENCODED_TERM_BYTES
        );
    }
    Ok(encoded)
}

/// Analyzes one passage into positional pair tokens and unit terms, checking all term and position
/// budgets before indexing.
pub fn analyze_passage(text: &str) -> Result<AnalyzedPassage> {
    let scan = scan_text(text);
    let mut pair_tokens: Vec<Token> = Vec::new();
    let mut unit_terms: Vec<String> = Vec::new();
    let mut next_pair_pos: u32 = 0;

    for run in &scan.runs {
        for unit in run {
            let term = encode_unit(unit)?;
            unit_terms.push(term.to_owned());
        }

        if run.len() >= 2 {
            for pair in run.windows(2) {
                if next_pair_pos > MAX_POSITION {
                    bail!(
                        "passage token position {} exceeds budget {}",
                        next_pair_pos,
                        MAX_POSITION
                    );
                }
                let encoded = encode_pair(&pair[0], &pair[1])?;
                pair_tokens.push(Token {
                    offset_from: pair[0].start,
                    offset_to: pair[1].end,
                    position: next_pair_pos as usize,
                    text: encoded,
                    position_length: 1,
                });
                next_pair_pos = next_pair_pos
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("passage token position overflow"))?;
            }
            // Leave at least one unused position at every hard boundary between runs.
            next_pair_pos = next_pair_pos
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("passage token position overflow"))?;
        }
    }

    Ok(AnalyzedPassage {
        pair_tokens,
        unit_terms,
    })
}

/// Builds a `PreTokenizedString` for a `{kind}_pair` field value.
pub fn pair_pre_tokenized(tokens: Vec<Token>) -> PreTokenizedString {
    PreTokenizedString {
        text: String::new(),
        tokens,
    }
}

/// Builds a deduplicated `PreTokenizedString` for a `{kind}_unit` field (`IndexRecordOption::Basic`).
pub fn unit_pre_tokenized(unit_terms: Vec<String>) -> PreTokenizedString {
    let mut seen = HashSet::with_capacity(unit_terms.len());
    let mut tokens = Vec::with_capacity(unit_terms.len());
    for (idx, term) in unit_terms.into_iter().enumerate() {
        if seen.insert(term.clone()) {
            tokens.push(Token {
                offset_from: 0,
                offset_to: 0,
                position: idx,
                text: term,
                position_length: 1,
            });
        }
    }
    PreTokenizedString {
        text: String::new(),
        tokens,
    }
}

/// Validates and parses a single contiguous clause under `mixed-clause-v1`.
///
/// Rejects empty input, unsupported characters/punctuation/scripts, invalid connectors, hard gaps,
/// combining/variation sequences, and over-budget clauses.
pub fn parse_single_clause(input: &str) -> Result<Vec<Unit>> {
    if input.is_empty() {
        bail!("empty clause");
    }
    if input.len() > MAX_QUERY_BYTES {
        bail!(
            "clause byte length {} exceeds budget {}",
            input.len(),
            MAX_QUERY_BYTES
        );
    }

    let scan = scan_text(input);
    if scan.had_unconsumed {
        bail!(
            "clause contains unsupported character, invalid connector, or hard boundary: {input:?}"
        );
    }
    if scan.runs.len() != 1 {
        bail!("clause is not a single contiguous unit run: {input:?}");
    }

    let run = scan.runs.into_iter().next().unwrap();
    if run.is_empty() {
        bail!("clause produced no lexical units: {input:?}");
    }
    if run.len() > MAX_UNITS_PER_CLAUSE {
        bail!(
            "clause unit count {} exceeds budget {}",
            run.len(),
            MAX_UNITS_PER_CLAUSE
        );
    }

    // Validate all encoded term lengths up front.
    if run.len() == 1 {
        let _ = encode_unit(&run[0])?;
    } else {
        for pair in run.windows(2) {
            let _ = encode_pair(&pair[0], &pair[1])?;
        }
    }

    Ok(run)
}

/// Parses a query string (`Query.text` or `Query.exclude`) into validated positive clauses.
///
/// Syntax is parsed before normalization:
/// - Outside ASCII quotes (`"`), whitespace separates independent Boolean clauses.
/// - Inside ASCII quotes (`"..."`), passage rules apply, including cross-class horizontal-space
///   bridging, and the entire quoted content must form one contiguous clause.
/// - Full-width punctuation (such as `＂`) is never promoted into a query operator.
pub fn parse_query_clauses(input: &str) -> Result<Vec<Vec<Unit>>> {
    if input.len() > MAX_QUERY_BYTES {
        bail!(
            "query byte length {} exceeds budget {}",
            input.len(),
            MAX_QUERY_BYTES
        );
    }

    let mut clauses: Vec<Vec<Unit>> = Vec::new();
    let mut iter = input.char_indices().peekable();

    while let Some(&(start, ch)) = iter.peek() {
        if is_query_separator(ch) {
            iter.next();
            continue;
        }

        if ch == '"' {
            // Quoted phrase clause.
            iter.next();
            let content_start = start + 1;
            let mut content_end = None;
            for (idx, c) in iter.by_ref() {
                if c == '"' {
                    content_end = Some(idx);
                    break;
                }
            }
            let Some(end) = content_end else {
                bail!("unclosed quote in query: {input:?}");
            };
            if let Some(&(_, next_c)) = iter.peek() {
                if !is_query_separator(next_c) {
                    bail!("unexpected character after closing quote in query: {input:?}");
                }
            }
            let slice = &input[content_start..end];
            clauses.push(parse_single_clause(slice)?);
        } else {
            // Unquoted single-token clause.
            let token_start = start;
            let mut token_end = input.len();
            while let Some(&(idx, c)) = iter.peek() {
                if is_query_separator(c) {
                    token_end = idx;
                    break;
                }
                if c == '"' {
                    bail!("unexpected quote inside unquoted clause: {input:?}");
                }
                iter.next();
            }
            let slice = &input[token_start..token_end];
            clauses.push(parse_single_clause(slice)?);
        }

        if clauses.len() > MAX_QUERY_CLAUSES {
            bail!("query exceeds maximum clause budget of {MAX_QUERY_CLAUSES}");
        }
    }

    if clauses.is_empty() {
        bail!("query contains no searchable text clauses");
    }

    Ok(clauses)
}

/// Computes original UTF-8 byte spans `(start, end)` in `text` matching any clause in `query`.
///
/// Strictly overlapping windows are unioned (`next.start < cur.end`); merely touching occurrences
/// (`next.start == cur.end`) are kept distinct.
pub fn match_spans(text: &str, query: &str) -> Result<Vec<(usize, usize)>> {
    passage_spans(text, query, false)
}

/// In correlated mode every clause needs a witness in this one value. A clause
/// can never span two hard runs, but separate clauses need not be contiguous.
pub(crate) fn passage_spans(
    text: &str,
    query: &str,
    require_all: bool,
) -> Result<Vec<(usize, usize)>> {
    let clauses = parse_query_clauses(query)?;
    let scan = scan_text(text);
    let mut raw_spans: Vec<(usize, usize)> = Vec::new();

    for clause in &clauses {
        let before = raw_spans.len();
        let m = clause.len();
        for run in &scan.runs {
            if run.len() < m {
                continue;
            }
            for window in run.windows(m) {
                let matched = window
                    .iter()
                    .zip(clause.iter())
                    .all(|(a, b)| a.class == b.class && a.norm == b.norm);
                if matched {
                    raw_spans.push((window[0].start, window[m - 1].end));
                }
            }
        }
        if require_all && raw_spans.len() == before {
            return Ok(Vec::new());
        }
    }

    raw_spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_spans.len());
    for (start, end) in raw_spans {
        if let Some((_, last_end)) = merged.last_mut() {
            if start < *last_end {
                if end > *last_end {
                    *last_end = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }

    Ok(merged)
}

#[inline]
fn push_fts5_token(out: &mut String, prefix: char, raw: &str) {
    out.push(prefix);
    out.push_str(&hex::encode(raw.as_bytes()));
}

/// Encodes `text` under `mixed-clause-v1` into `(pair_str, unit_str)` suitable for SQLite FTS5
/// tables created with `tokenize='ascii'`.
///
/// Every token is pure lowercase `[a-z0-9]+`:
/// - Pair tokens are encoded as `p<hex>` in exact positional order so adjacent pairs match FTS5
///   phrase queries `"p<hex0> p<hex1> ..."`.
/// - Hard boundaries between runs emit a sentinel `b` token in `pair_str` so phrase queries never
///   cross punctuation/newline boundaries.
/// - Deduplicated unit tokens are encoded as `u<hex>` in first-seen order.
pub fn fts5_encode_passage(text: &str) -> (String, String) {
    if let Ok(analyzed) = analyze_passage(text) {
        let mut pair_str = String::new();
        let mut prev_pos: Option<usize> = None;
        for tok in &analyzed.pair_tokens {
            if let Some(prev) = prev_pos {
                if tok.position > prev + 1 {
                    pair_str.push_str(" b");
                }
                pair_str.push(' ');
            }
            push_fts5_token(&mut pair_str, 'p', &tok.text);
            prev_pos = Some(tok.position);
        }

        let mut unit_str = String::new();
        let mut seen = HashSet::with_capacity(analyzed.unit_terms.len());
        for term in &analyzed.unit_terms {
            if seen.insert(term.as_str()) {
                if !unit_str.is_empty() {
                    unit_str.push(' ');
                }
                push_fts5_token(&mut unit_str, 'u', term);
            }
        }
        return (pair_str, unit_str);
    }

    // Lenient fallback for oversized passages (e.g., an article containing a >1024-byte URL or
    // base64 token): skip over-budget individual terms instead of dropping the entire passage.
    let scan = scan_text(text);
    let mut pair_str = String::new();
    let mut unit_str = String::new();
    let mut seen_units: HashSet<String> = HashSet::new();
    let mut next_pair_pos: u32 = 0;
    let mut prev_pair_pos: Option<u32> = None;

    for run in &scan.runs {
        for unit in run {
            if let Ok(term) = encode_unit(unit) {
                if seen_units.insert(term.to_owned()) {
                    if !unit_str.is_empty() {
                        unit_str.push(' ');
                    }
                    push_fts5_token(&mut unit_str, 'u', term);
                }
            }
        }

        if run.len() >= 2 && next_pair_pos <= MAX_POSITION {
            for pair in run.windows(2) {
                if next_pair_pos > MAX_POSITION {
                    break;
                }
                if let Ok(encoded) = encode_pair(&pair[0], &pair[1]) {
                    if let Some(prev) = prev_pair_pos {
                        if next_pair_pos > prev + 1 {
                            pair_str.push_str(" b");
                        }
                        pair_str.push(' ');
                    }
                    push_fts5_token(&mut pair_str, 'p', &encoded);
                    prev_pair_pos = Some(next_pair_pos);
                }
                next_pair_pos = next_pair_pos.saturating_add(1);
            }
            next_pair_pos = next_pair_pos.saturating_add(1);
        }
    }

    (pair_str, unit_str)
}

fn format_fts5_col_filter(cols: &[&str]) -> Result<Option<String>> {
    if cols.is_empty() {
        return Ok(None);
    }
    for &col in cols {
        if col.is_empty() || !col.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            bail!("invalid FTS5 column name {col:?}");
        }
    }
    if cols.len() == 1 {
        Ok(Some(cols[0].to_string()))
    } else {
        Ok(Some(format!("{{{}}}", cols.join(" "))))
    }
}

fn compile_fts5_clause(
    units: &[Unit],
    pair_filter: Option<&str>,
    unit_filter: Option<&str>,
) -> Result<String> {
    match units.len() {
        0 => bail!("cannot compile empty FTS5 clause"),
        1 => {
            let uf = unit_filter.ok_or_else(|| anyhow::anyhow!("unit_cols must not be empty"))?;
            let raw = encode_unit(&units[0])?;
            let mut expr = String::with_capacity(uf.len() + raw.len() * 2 + 8);
            expr.push('(');
            expr.push_str(uf);
            expr.push_str(" : ");
            push_fts5_token(&mut expr, 'u', raw);
            expr.push(')');
            Ok(expr)
        }
        _ => {
            let pf = pair_filter.ok_or_else(|| anyhow::anyhow!("pair_cols must not be empty"))?;
            let mut expr = String::new();
            expr.push('(');
            expr.push_str(pf);
            expr.push_str(" : \"");
            for (idx, pair) in units.windows(2).enumerate() {
                if idx > 0 {
                    expr.push(' ');
                }
                let raw = encode_pair(&pair[0], &pair[1])?;
                push_fts5_token(&mut expr, 'p', &raw);
            }
            expr.push_str("\")");
            Ok(expr)
        }
    }
}

/// Compiles `text` and optional `exclude` under `mixed-clause-v1` into a safe SQLite FTS5 `MATCH`
/// expression targeting `pair_cols` (for 2+ unit pair phrases) and `unit_cols` (for single units).
pub fn fts5_compile_match_expr(
    text: &str,
    exclude: Option<&str>,
    pair_cols: &[&str],
    unit_cols: &[&str],
) -> Result<String> {
    let pair_filter = format_fts5_col_filter(pair_cols)?;
    let unit_filter = format_fts5_col_filter(unit_cols)?;

    let positive_clauses = parse_query_clauses(text)?;
    let negative_clauses = match exclude.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ex) => parse_query_clauses(ex)?,
        None => Vec::new(),
    };

    let mut pos_parts = Vec::with_capacity(positive_clauses.len());
    for clause in &positive_clauses {
        pos_parts.push(compile_fts5_clause(
            clause,
            pair_filter.as_deref(),
            unit_filter.as_deref(),
        )?);
    }

    let mut expr = if pos_parts.len() == 1 {
        pos_parts.pop().unwrap()
    } else {
        format!("({})", pos_parts.join(" AND "))
    };

    for clause in &negative_clauses {
        let neg = compile_fts5_clause(clause, pair_filter.as_deref(), unit_filter.as_deref())?;
        expr.push_str(" NOT ");
        expr.push_str(&neg);
    }

    Ok(expr)
}

/// Parses a query string in `Smart` mode:
/// - Quoted `"..."` spans emit `exact: true` clauses (preserving strict literal matching).
/// - Unquoted spans tolerate punctuation, emoji, and hard boundaries by splitting into valid
///   `mixed-clause-v1` runs instead of rejecting the query.
/// - Returns an empty `Vec` (never an error) when the input contains only punctuation/whitespace.
pub fn parse_smart_query_clauses(input: &str) -> Result<Vec<QueryClause>> {
    if input.len() > MAX_QUERY_BYTES {
        bail!(
            "query byte length {} exceeds budget {}",
            input.len(),
            MAX_QUERY_BYTES
        );
    }

    let mut clauses: Vec<QueryClause> = Vec::new();
    let mut iter = input.char_indices().peekable();

    let push_scanned = |slice: &str, exact: bool, out: &mut Vec<QueryClause>| {
        let scan = scan_text(slice);
        for mut run in scan.runs {
            if run.is_empty() {
                continue;
            }
            if run.len() > MAX_UNITS_PER_CLAUSE {
                run.truncate(MAX_UNITS_PER_CLAUSE);
            }
            let valid = if run.len() == 1 {
                encode_unit(&run[0]).is_ok()
            } else {
                run.iter().all(|u| encode_unit(u).is_ok())
                    && run.windows(2).all(|p| encode_pair(&p[0], &p[1]).is_ok())
            };
            if valid && out.len() < MAX_QUERY_CLAUSES {
                out.push(QueryClause { units: run, exact });
            }
        }
    };

    while let Some(&(start, ch)) = iter.peek() {
        if is_query_separator(ch) {
            iter.next();
            continue;
        }

        if ch == '"' {
            iter.next();
            let content_start = start + 1;
            let mut content_end = None;
            for (idx, c) in iter.by_ref() {
                if c == '"' {
                    content_end = Some(idx);
                    break;
                }
            }
            if let Some(end) = content_end {
                push_scanned(&input[content_start..end], true, &mut clauses);
            } else {
                // Unclosed quote: degrade gracefully to unquoted smart parsing.
                push_scanned(&input[content_start..], false, &mut clauses);
                break;
            }
        } else {
            let token_start = start;
            let mut token_end = input.len();
            while let Some(&(idx, c)) = iter.peek() {
                if is_query_separator(c) || c == '"' {
                    token_end = idx;
                    break;
                }
                iter.next();
            }
            push_scanned(&input[token_start..token_end], false, &mut clauses);
        }

        if clauses.len() >= MAX_QUERY_CLAUSES {
            break;
        }
    }

    Ok(clauses)
}

/// Returns `true` if `input` parses into at least one unquoted clause in `Smart` mode.
pub fn query_has_unquoted_clauses(input: &str) -> bool {
    parse_smart_query_clauses(input)
        .map(|clauses| clauses.iter().any(|c| !c.exact))
        .unwrap_or(false)
}

/// Expands a single normalized unit into its Simplified/Traditional query variants (original first).
pub(crate) fn expand_unit_variants(unit: &Unit) -> Vec<String> {
    if unit.class == UnitClass::Han {
        if let Some(ch) = unit.norm.chars().next() {
            if let Some(group) = st_table::han_variants(ch) {
                let mut out = Vec::with_capacity(group.chars().count());
                out.push(unit.norm.clone());
                for v in group.chars() {
                    if v != ch {
                        out.push(v.to_string());
                    }
                }
                return out;
            }
        }
    }
    vec![unit.norm.clone()]
}

/// Expands an adjacent pair into its Simplified/Traditional encoded pair variants (original first).
pub(crate) fn expand_pair_variants(left: &Unit, right: &Unit) -> Result<Vec<String>> {
    let orig = encode_pair(left, right)?;
    let left_vars = expand_unit_variants(left);
    let right_vars = expand_unit_variants(right);
    if left_vars.len() == 1 && right_vars.len() == 1 {
        return Ok(vec![orig]);
    }
    let mut out = Vec::with_capacity((left_vars.len() * right_vars.len()).min(MAX_PAIR_VARIANTS));
    out.push(orig);
    for lv in &left_vars {
        for rv in &right_vars {
            if out.len() >= MAX_PAIR_VARIANTS {
                return Ok(out);
            }
            let lu = Unit {
                class: left.class,
                norm: lv.clone(),
                start: left.start,
                end: left.end,
            };
            let ru = Unit {
                class: right.class,
                norm: rv.clone(),
                start: right.start,
                end: right.end,
            };
            if let Ok(enc) = encode_pair(&lu, &ru) {
                if !out.contains(&enc) {
                    out.push(enc);
                }
            }
        }
    }
    Ok(out)
}

/// Expands a 3+ unit phrase into up to [`MAX_PHRASE_VARIANTS`] Simplified/Traditional pair sequences
/// (with the original query phrase always first).
pub(crate) fn expand_phrase_variants(units: &[Unit]) -> Result<Vec<Vec<String>>> {
    let mut orig_pairs = Vec::with_capacity(units.len().saturating_sub(1));
    for pair in units.windows(2) {
        orig_pairs.push(encode_pair(&pair[0], &pair[1])?);
    }

    let unit_choices: Vec<Vec<String>> = units.iter().map(expand_unit_variants).collect();
    if unit_choices.iter().all(|v| v.len() == 1) {
        return Ok(vec![orig_pairs]);
    }

    let mut combos: Vec<Vec<usize>> = vec![vec![0; units.len()]];
    for (pos, choices) in unit_choices.iter().enumerate() {
        if choices.len() <= 1 || combos.len() >= MAX_PHRASE_VARIANTS {
            continue;
        }
        let existing_len = combos.len();
        'outer: for alt_idx in 1..choices.len() {
            for base_idx in 0..existing_len {
                if combos.len() >= MAX_PHRASE_VARIANTS {
                    break 'outer;
                }
                let mut next = combos[base_idx].clone();
                next[pos] = alt_idx;
                combos.push(next);
            }
        }
    }

    let mut phrases = Vec::with_capacity(combos.len());
    phrases.push(orig_pairs);
    for combo in combos.into_iter().skip(1) {
        let mut pairs = Vec::with_capacity(units.len() - 1);
        let mut ok = true;
        for idx in 0..units.len() - 1 {
            let lu = Unit {
                class: units[idx].class,
                norm: unit_choices[idx][combo[idx]].clone(),
                start: units[idx].start,
                end: units[idx].end,
            };
            let ru = Unit {
                class: units[idx + 1].class,
                norm: unit_choices[idx + 1][combo[idx + 1]].clone(),
                start: units[idx + 1].start,
                end: units[idx + 1].end,
            };
            match encode_pair(&lu, &ru) {
                Ok(enc) => pairs.push(enc),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !phrases.contains(&pairs) {
            phrases.push(pairs);
        }
    }
    Ok(phrases)
}

/// Returns `true` if two normalized ASCII letter runs are within optimal-string-alignment
/// (Damerau-Levenshtein) edit distance <= 1 (1 substitution, insertion, deletion, or adjacent
/// transposition). Only applies when `query_norm.len() >= MIN_ASCII_FUZZY_LEN`.
#[inline]
pub(crate) fn ascii_fuzzy_match(query_norm: &str, candidate_norm: &str) -> bool {
    if query_norm == candidate_norm {
        return true;
    }
    if query_norm.len() < MIN_ASCII_FUZZY_LEN {
        return false;
    }
    let a = query_norm.as_bytes();
    let b = candidate_norm.as_bytes();
    let la = a.len();
    let lb = b.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    if la == lb {
        if prefix == la {
            return true;
        }
        // Single substitution
        if a[prefix + 1..] == b[prefix + 1..] {
            return true;
        }
        // Adjacent transposition
        prefix + 1 < la
            && a[prefix] == b[prefix + 1]
            && a[prefix + 1] == b[prefix]
            && a[prefix + 2..] == b[prefix + 2..]
    } else if la + 1 == lb {
        a[prefix..] == b[prefix + 1..]
    } else {
        a[prefix + 1..] == b[prefix..]
    }
}

#[inline]
fn unit_matches(query_unit: &Unit, text_unit: &Unit, allow_st: bool, allow_ascii_fuzzy: bool) -> bool {
    if query_unit.class != text_unit.class {
        return false;
    }
    if query_unit.norm == text_unit.norm {
        return true;
    }
    match query_unit.class {
        UnitClass::Han if allow_st => match (query_unit.norm.chars().next(), text_unit.norm.chars().next()) {
            (Some(a), Some(b)) => st_table::han_equiv(a, b),
            _ => false,
        },
        UnitClass::Letter if allow_ascii_fuzzy => ascii_fuzzy_match(&query_unit.norm, &text_unit.norm),
        _ => false,
    }
}

/// Computes original UTF-8 byte spans `(start, end)` in `text` matching `query` under `mode`.
///
/// - `SearchMode::Exact`: identical to [`match_spans`].
/// - `SearchMode::Smart`: highlights exact clause matches (including Simplified/Traditional
///   equivalents), and for unquoted clauses without an exact contiguous match highlights matching
///   bigrams, fuzzy ASCII letter units, and co-occurring units.
pub fn match_spans_for_mode(
    text: &str,
    query: &str,
    mode: SearchMode,
) -> Result<Vec<(usize, usize)>> {
    if mode == SearchMode::Exact {
        return match_spans(text, query);
    }

    let clauses = parse_smart_query_clauses(query)?;
    if clauses.is_empty() {
        return Ok(Vec::new());
    }
    let scan = scan_text(text);
    let mut raw_spans: Vec<(usize, usize)> = Vec::new();

    for clause in &clauses {
        let m = clause.units.len();
        let allow_st = !clause.exact;
        let allow_fuzzy_single = !clause.exact && m == 1;
        let before_exact = raw_spans.len();

        // 1. Full contiguous clause match (exact, or S/T equivalent when unquoted).
        for run in &scan.runs {
            if run.len() < m {
                continue;
            }
            for window in run.windows(m) {
                let matched = window
                    .iter()
                    .zip(clause.units.iter())
                    .all(|(tu, qu)| unit_matches(qu, tu, allow_st, allow_fuzzy_single));
                if matched {
                    raw_spans.push((window[0].start, window[m - 1].end));
                }
            }
        }

        if clause.exact || raw_spans.len() > before_exact || m < 2 {
            continue;
        }

        // 2. Relaxed bigram span highlights for unquoted multi-unit clauses.
        let before_pairs = raw_spans.len();
        for run in &scan.runs {
            if run.len() < 2 {
                continue;
            }
            for window in run.windows(2) {
                let matched = clause.units.windows(2).any(|qp| {
                    unit_matches(&qp[0], &window[0], true, false)
                        && unit_matches(&qp[1], &window[1], true, false)
                });
                if matched {
                    raw_spans.push((window[0].start, window[1].end));
                }
            }
        }

        // 3. Co-occurring unit highlights (catches reordered 2/3-char phrases, interior typos, and
        //    mixed ASCII typos like `hyat酒店` -> `Hyatt 酒店`) when at least 2 distinct query
        //    units appear in this passage.
        if raw_spans.len() == before_pairs || m <= 4 {
            let mut matched_q_indices = HashSet::new();
            let mut unit_spans = Vec::new();
            for run in &scan.runs {
                for tu in run {
                    for (qi, qu) in clause.units.iter().enumerate() {
                        if unit_matches(qu, tu, true, true) {
                            matched_q_indices.insert(qi);
                            unit_spans.push((tu.start, tu.end));
                            break;
                        }
                    }
                }
            }
            if matched_q_indices.len() >= 2.min(m) {
                raw_spans.extend(unit_spans);
            }
        }
    }

    raw_spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_spans.len());
    for (start, end) in raw_spans {
        if let Some((_, last_end)) = merged.last_mut() {
            if start < *last_end {
                if end > *last_end {
                    *last_end = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }

    Ok(merged)
}

fn compile_fts5_unit_variants(unit: &Unit, unit_filter: &str, expand_st: bool) -> Result<String> {
    let vars = if expand_st {
        expand_unit_variants(unit)
    } else {
        vec![encode_unit(unit)?.to_owned()]
    };
    if vars.len() == 1 {
        let mut expr = String::with_capacity(unit_filter.len() + vars[0].len() * 2 + 8);
        expr.push('(');
        expr.push_str(unit_filter);
        expr.push_str(" : ");
        push_fts5_token(&mut expr, 'u', &vars[0]);
        expr.push(')');
        return Ok(expr);
    }
    let mut parts = Vec::with_capacity(vars.len());
    for v in &vars {
        let mut tok = String::with_capacity(v.len() * 2 + 1);
        push_fts5_token(&mut tok, 'u', v);
        parts.push(tok);
    }
    Ok(format!("({unit_filter} : ({}))", parts.join(" OR ")))
}

fn compile_fts5_pair_variants(
    left: &Unit,
    right: &Unit,
    pair_filter: &str,
    expand_st: bool,
) -> Result<String> {
    let vars = if expand_st {
        expand_pair_variants(left, right)?
    } else {
        vec![encode_pair(left, right)?]
    };
    if vars.len() == 1 {
        let mut expr = String::with_capacity(pair_filter.len() + vars[0].len() * 2 + 8);
        expr.push('(');
        expr.push_str(pair_filter);
        expr.push_str(" : ");
        push_fts5_token(&mut expr, 'p', &vars[0]);
        expr.push(')');
        return Ok(expr);
    }
    let mut parts = Vec::with_capacity(vars.len());
    for v in &vars {
        let mut tok = String::with_capacity(v.len() * 2 + 1);
        push_fts5_token(&mut tok, 'p', v);
        parts.push(tok);
    }
    Ok(format!("({pair_filter} : ({}))", parts.join(" OR ")))
}

fn compile_fts5_smart_clause(
    clause: &QueryClause,
    pair_filter: Option<&str>,
    unit_filter: Option<&str>,
    fallback: bool,
) -> Result<String> {
    if clause.exact {
        return compile_fts5_clause(&clause.units, pair_filter, unit_filter);
    }
    let m = clause.units.len();
    let uf = unit_filter.ok_or_else(|| anyhow::anyhow!("unit_cols must not be empty"))?;
    if m == 1 {
        return compile_fts5_unit_variants(&clause.units[0], uf, true);
    }
    let pf = pair_filter.ok_or_else(|| anyhow::anyhow!("pair_cols must not be empty"))?;
    let pair_exprs: Vec<String> = clause
        .units
        .windows(2)
        .map(|w| compile_fts5_pair_variants(&w[0], &w[1], pf, true))
        .collect::<Result<Vec<_>>>()?;
    let unit_exprs: Vec<String> = clause
        .units
        .iter()
        .map(|u| compile_fts5_unit_variants(u, uf, true))
        .collect::<Result<Vec<_>>>()?;

    match m {
        2 => Ok(format!(
            "({} OR ({} AND {}))",
            pair_exprs[0], unit_exprs[0], unit_exprs[1]
        )),
        3 => {
            if fallback {
                Ok(format!(
                    "({} OR {} OR ({} AND {}) OR ({} AND {}) OR ({} AND {}))",
                    pair_exprs[0],
                    pair_exprs[1],
                    unit_exprs[0],
                    unit_exprs[1],
                    unit_exprs[0],
                    unit_exprs[2],
                    unit_exprs[1],
                    unit_exprs[2]
                ))
            } else {
                let exact_phrase = compile_fts5_clause(&clause.units, pair_filter, unit_filter)?;
                Ok(format!(
                    "({exact_phrase} OR ({} AND {} AND {}))",
                    unit_exprs[0], unit_exprs[1], unit_exprs[2]
                ))
            }
        }
        4 => {
            if fallback {
                Ok(format!("({})", pair_exprs.join(" OR ")))
            } else {
                let exact_phrase = compile_fts5_clause(&clause.units, pair_filter, unit_filter)?;
                let any_two_pairs = format!(
                    "(({} AND {}) OR ({} AND {}) OR ({} AND {}))",
                    pair_exprs[0],
                    pair_exprs[1],
                    pair_exprs[0],
                    pair_exprs[2],
                    pair_exprs[1],
                    pair_exprs[2]
                );
                let any_pair = format!("({})", pair_exprs.join(" OR "));
                let any_three_units = format!(
                    "(({} AND {} AND {}) OR ({} AND {} AND {}) OR ({} AND {} AND {}) OR ({} AND {} AND {}))",
                    unit_exprs[0], unit_exprs[1], unit_exprs[2],
                    unit_exprs[0], unit_exprs[1], unit_exprs[3],
                    unit_exprs[0], unit_exprs[2], unit_exprs[3],
                    unit_exprs[1], unit_exprs[2], unit_exprs[3]
                );
                Ok(format!(
                    "({exact_phrase} OR {any_two_pairs} OR ({any_pair} AND {any_three_units}))"
                ))
            }
        }
        _ => {
            if fallback {
                Ok(format!("({})", pair_exprs.join(" OR ")))
            } else {
                let exact_phrase = compile_fts5_clause(&clause.units, pair_filter, unit_filter)?;
                // Linear O(P) split into even-indexed and odd-indexed pairs: requires >= 2
                // distinct pairs and survives any 1-char substitution at any position.
                let even: Vec<&str> = pair_exprs
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % 2 == 0)
                    .map(|(_, s)| s.as_str())
                    .collect();
                let odd: Vec<&str> = pair_exprs
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % 2 == 1)
                    .map(|(_, s)| s.as_str())
                    .collect();
                Ok(format!(
                    "({exact_phrase} OR (({}) AND ({})))",
                    even.join(" OR "),
                    odd.join(" OR ")
                ))
            }
        }
    }
}

/// Compiles `text` and optional `exclude` into a SQLite FTS5 `MATCH` expression under `mode`.
///
/// Returns `Ok(None)` in `SearchMode::Smart` when `text` contains no searchable lexical units
/// (e.g. pure punctuation), allowing callers to return 0 hits cleanly instead of a parse error.
pub fn fts5_compile_match_expr_with_mode(
    text: &str,
    exclude: Option<&str>,
    pair_cols: &[&str],
    unit_cols: &[&str],
    mode: SearchMode,
    fallback: bool,
) -> Result<Option<String>> {
    if mode == SearchMode::Exact {
        return fts5_compile_match_expr(text, exclude, pair_cols, unit_cols).map(Some);
    }

    let pair_filter = format_fts5_col_filter(pair_cols)?;
    let unit_filter = format_fts5_col_filter(unit_cols)?;

    let positive_clauses = parse_smart_query_clauses(text)?;
    if positive_clauses.is_empty() {
        return Ok(None);
    }
    let negative_clauses = match exclude.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ex) => parse_smart_query_clauses(ex)?,
        None => Vec::new(),
    };

    let mut exact_parts = Vec::new();
    let mut smart_parts = Vec::new();
    for clause in &positive_clauses {
        let compiled = compile_fts5_smart_clause(
            clause,
            pair_filter.as_deref(),
            unit_filter.as_deref(),
            fallback,
        )?;
        if clause.exact {
            exact_parts.push(compiled);
        } else {
            smart_parts.push(compiled);
        }
    }

    let mut root_parts = exact_parts;
    if !smart_parts.is_empty() {
        let combined = if smart_parts.len() == 1 {
            smart_parts.pop().unwrap()
        } else if fallback {
            format!("({})", smart_parts.join(" OR "))
        } else if smart_parts.len() == 2 {
            format!("({} AND {})", smart_parts[0], smart_parts[1])
        } else if smart_parts.len() == 3 {
            format!(
                "(({} AND {}) OR ({} AND {}) OR ({} AND {}))",
                smart_parts[0],
                smart_parts[1],
                smart_parts[0],
                smart_parts[2],
                smart_parts[1],
                smart_parts[2]
            )
        } else {
            let even: Vec<&str> = smart_parts
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 0)
                .map(|(_, s)| s.as_str())
                .collect();
            let odd: Vec<&str> = smart_parts
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 1)
                .map(|(_, s)| s.as_str())
                .collect();
            format!("(({}) AND ({}))", even.join(" OR "), odd.join(" OR "))
        };
        root_parts.push(combined);
    }

    let mut expr = if root_parts.len() == 1 {
        root_parts.pop().unwrap()
    } else {
        format!("({})", root_parts.join(" AND "))
    };

    for clause in &negative_clauses {
        let neg = compile_fts5_clause(
            &clause.units,
            pair_filter.as_deref(),
            unit_filter.as_deref(),
        )?;
        expr.push_str(" NOT ");
        expr.push_str(&neg);
    }

    Ok(Some(expr))
}
