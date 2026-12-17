//! `mixed-clause-v1` lexical analyzer, query syntax parser, term encoders, and span highlighter.
//!
//! All character classifications follow Unicode 17.0 CJK Unified and Compatibility Ideograph blocks
//! and preserve original UTF-8 byte spans without global NFKC, accent stripping, or script folding.

use std::collections::HashSet;

use anyhow::{bail, Result};
use tantivy::tokenizer::{PreTokenizedString, Token};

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
