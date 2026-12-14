//! Exact literal verification, memoized single-path phonetic alignment verification,
//! OSA-1 edit-distance verification, and deterministic ranking for contact search.

use super::fold::{AlignedUnit, PhoneticQuery, ReadingPath, UnitKind};
use super::{Alias, Options};

#[derive(Debug, Clone)]
pub struct CompiledAlias {
    pub alias_id: usize,
    pub alias: Alias,
    pub subject_type: String,
    /// Literal-normalized characters with their original `(byte_start, byte_end)` in `alias.name`.
    pub lit_chars: Vec<(char, usize, usize)>,
    pub paths: Vec<ReadingPath>,
}

/// Map an alias `kind` to its typed subject category.
pub fn subject_type_for_kind(kind: &str) -> &str {
    match kind {
        "remark" | "nick" => "person",
        "group" => "group",
        "member" => "member",
        other => other,
    }
}

#[inline]
pub fn period_rank(period: &str) -> u8 {
    if period == "now" {
        0
    } else {
        1
    }
}

#[inline]
pub fn kind_rank(kind: &str) -> u8 {
    match kind {
        "remark" => 0,
        "nick" => 1,
        "member" => 2,
        "group" => 3,
        _ => 4,
    }
}

/// Authorization & scope gate applied to every candidate alias and display label.
pub fn alias_permitted(compiled: &CompiledAlias, options: &Options) -> bool {
    if compiled.alias.scope != options.scope {
        return false;
    }
    let kind_ok = match options.kind.as_str() {
        "person" | "group" | "member" => compiled.subject_type == options.kind,
        other => compiled.alias.kind == other,
    };
    if !kind_ok {
        return false;
    }
    if !options.past && compiled.alias.period != "now" {
        return false;
    }
    if options.exclude.iter().any(|h| h == &compiled.alias.handle) {
        return false;
    }
    true
}

/// Resolve the permitted display label for a handle strictly within `options`.
/// Never exposes labels from disallowed scopes, kinds, or periods.
pub fn resolve_permitted_label(
    all_aliases: &[CompiledAlias],
    handle_alias_ids: &[usize],
    options: &Options,
) -> Option<(String, String)> {
    handle_alias_ids
        .iter()
        .map(|&id| &all_aliases[id])
        .filter(|a| alias_permitted(a, options))
        .min_by_key(|a| {
            (
                period_rank(&a.alias.period),
                kind_rank(&a.alias.kind),
                a.alias_id,
            )
        })
        .map(|a| (a.alias.name.clone(), a.alias.period.clone()))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExactRankKey {
    pub period_rank: u8,
    /// 0 = literal exact, 1 = literal substring, 2 = full/mixed syllables, 3 = initials
    pub tier_rank: u8,
    /// 0 = whole name, 1 = partial
    pub partial_rank: u8,
    pub start_byte: usize,
    pub reading_index: usize,
    pub kind_rank: u8,
    pub handle: String,
    pub name: String,
    pub alias_id: usize,
}

#[derive(Debug, Clone)]
pub struct VerifiedExact {
    pub alias_id: usize,
    pub rank: ExactRankKey,
    pub reason: &'static str,
    pub matched_reading: Option<String>,
    pub spans: Vec<(usize, usize)>,
}

/// Verify an alias against the literal query and optional phonetic query.
/// Returns the best valid single-alias match, if any.
pub fn verify_exact(
    compiled: &CompiledAlias,
    q_lit: &[char],
    q_phon: Option<&PhoneticQuery>,
) -> Option<VerifiedExact> {
    if !q_lit.is_empty() {
        if let Some(lit_hit) = match_literal(compiled, q_lit) {
            return Some(lit_hit);
        }
    }

    let q_phon = q_phon?;
    let mut best: Option<VerifiedExact> = None;

    for path in &compiled.paths {
        if let Some(hit) = verify_reading_path(compiled, path, q_phon) {
            let replace = match &best {
                None => true,
                Some(prev) => hit.rank < prev.rank,
            };
            if replace {
                best = Some(hit);
            }
        }
    }

    best
}

fn match_literal(compiled: &CompiledAlias, q_lit: &[char]) -> Option<VerifiedExact> {
    let n = compiled.lit_chars.len();
    let m = q_lit.len();
    if m == 0 || m > n {
        return None;
    }

    for start in 0..=(n - m) {
        let mut matched = true;
        for j in 0..m {
            if compiled.lit_chars[start + j].0 != q_lit[j] {
                matched = false;
                break;
            }
        }
        if matched {
            let is_exact = start == 0 && m == n;
            let byte_start = compiled.lit_chars[start].1;
            let byte_end = compiled.lit_chars[start + m - 1].2;
            let rank = ExactRankKey {
                period_rank: period_rank(&compiled.alias.period),
                tier_rank: if is_exact { 0 } else { 1 },
                partial_rank: if is_exact { 0 } else { 1 },
                start_byte: byte_start,
                reading_index: 0,
                kind_rank: kind_rank(&compiled.alias.kind),
                handle: compiled.alias.handle.clone(),
                name: compiled.alias.name.clone(),
                alias_id: compiled.alias_id,
            };
            return Some(VerifiedExact {
                alias_id: compiled.alias_id,
                rank,
                reason: if is_exact {
                    "literal_exact"
                } else {
                    "literal_substring"
                },
                matched_reading: None,
                spans: vec![(byte_start, byte_end)],
            });
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SuffixBest {
    end_u: usize,
    has_non_initial: bool,
    has_initial: bool,
}

impl SuffixBest {
    fn rank_tuple(&self, total_units: usize, prefer_whole: bool) -> (u8, u8, u8, usize) {
        let tier = if self.has_non_initial { 0 } else { 1 };
        let whole = if prefer_whole && self.end_u == total_units {
            0
        } else {
            1
        };
        let mixed = if self.has_initial { 1 } else { 0 };
        (tier, whole, mixed, self.end_u)
    }
}

#[derive(Debug, Clone, Copy)]
enum StepKind {
    Literal,
    Full,
    Initial,
}

/// Check whether `cand` matches `q.chars[q_off..]` with no internal explicit separator.
#[inline]
fn matches_without_internal_sep(q: &PhoneticQuery, q_off: usize, cand: &[char]) -> bool {
    let len = cand.len();
    if len == 0 || q_off + len > q.chars.len() {
        return false;
    }
    if q.chars[q_off..q_off + len] != *cand {
        return false;
    }
    !q.sep_before[q_off + 1..q_off + len].contains(&true)
}

fn solve_dp(
    units: &[AlignedUnit],
    q: &PhoneticQuery,
    u: usize,
    q_off: usize,
    prefer_whole: bool,
    memo: &mut [Option<Option<SuffixBest>>],
) -> Option<SuffixBest> {
    let q_len = q.chars.len();
    let cols = q_len + 1;
    let idx = u * cols + q_off;
    if let Some(cached) = memo[idx] {
        return cached;
    }

    let result = if q_off == q_len {
        Some(SuffixBest {
            end_u: u,
            has_non_initial: false,
            has_initial: false,
        })
    } else if u == units.len() {
        None
    } else {
        let unit = &units[u];
        let mut best: Option<SuffixBest> = None;

        let mut try_step = |cand: &[char], step: StepKind| {
            if !matches_without_internal_sep(q, q_off, cand) {
                return;
            }
            if let Some(tail) = solve_dp(units, q, u + 1, q_off + cand.len(), prefer_whole, memo) {
                let candidate = SuffixBest {
                    end_u: tail.end_u,
                    has_non_initial: tail.has_non_initial
                        || matches!(step, StepKind::Literal | StepKind::Full),
                    has_initial: tail.has_initial || matches!(step, StepKind::Initial),
                };
                let better = match best {
                    None => true,
                    Some(prev) => {
                        candidate.rank_tuple(units.len(), prefer_whole)
                            < prev.rank_tuple(units.len(), prefer_whole)
                    }
                };
                if better {
                    best = Some(candidate);
                }
            }
        };

        match unit.kind {
            UnitKind::Han => {
                try_step(&unit.lit_chars, StepKind::Literal);
                try_step(&unit.syllable_chars, StepKind::Full);
                if unit.syllable_chars.len() > 1 {
                    try_step(&unit.syllable_chars[..1], StepKind::Initial);
                }
            }
            UnitKind::Latin | UnitKind::Digits | UnitKind::Literal => {
                try_step(&unit.phon_chars, StepKind::Literal);
                if unit.lit_chars != unit.phon_chars {
                    try_step(&unit.lit_chars, StepKind::Literal);
                }
            }
        }

        best
    };

    memo[idx] = Some(result);
    result
}

fn verify_reading_path(
    compiled: &CompiledAlias,
    path: &ReadingPath,
    q: &PhoneticQuery,
) -> Option<VerifiedExact> {
    let u_len = path.units.len();
    let q_len = q.chars.len();
    if u_len == 0 || q_len < 2 {
        return None;
    }

    let table_size = (u_len + 1) * (q_len + 1);
    let mut memo_whole = vec![None; table_size];
    let mut memo_partial = vec![None; table_size];
    let mut best: Option<VerifiedExact> = None;

    for start_u in 0..u_len {
        let prefer_whole = start_u == 0;
        let memo = if prefer_whole {
            &mut memo_whole
        } else {
            &mut memo_partial
        };

        if let Some(suffix) = solve_dp(&path.units, q, start_u, 0, prefer_whole, memo) {
            if suffix.end_u <= start_u {
                continue;
            }
            let is_whole = start_u == 0 && suffix.end_u == u_len;
            let tier_rank = if suffix.has_non_initial { 2 } else { 3 };
            let reason = if !suffix.has_non_initial {
                "phonetic_initials"
            } else if suffix.has_initial {
                "phonetic_mixed"
            } else {
                "phonetic_full"
            };
            let byte_start = path.units[start_u].byte_start;
            let byte_end = path.units[suffix.end_u - 1].byte_end;

            let rank = ExactRankKey {
                period_rank: period_rank(&compiled.alias.period),
                tier_rank,
                partial_rank: if is_whole { 0 } else { 1 },
                start_byte: byte_start,
                reading_index: path.reading_index,
                kind_rank: kind_rank(&compiled.alias.kind),
                handle: compiled.alias.handle.clone(),
                name: compiled.alias.name.clone(),
                alias_id: compiled.alias_id,
            };

            let candidate = VerifiedExact {
                alias_id: compiled.alias_id,
                rank,
                reason,
                matched_reading: Some(path.raw_reading.clone()),
                spans: vec![(byte_start, byte_end)],
            };

            let replace = match &best {
                None => true,
                Some(prev) => candidate.rank < prev.rank,
            };
            if replace {
                best = Some(candidate);
            }
        }
    }

    best
}

/// Exact Optimal String Alignment (restricted Damerau-Levenshtein) distance == 1 check:
/// returns `true` iff `a` and `b` differ by exactly one insertion, omission,
/// substitution, or adjacent transposition.
pub fn is_one_osa_edit(a: &[u8], b: &[u8]) -> bool {
    let la = a.len();
    let lb = b.len();
    if a == b || la.abs_diff(lb) > 1 {
        return false;
    }

    let min_len = la.min(lb);
    let mut i = 0;
    while i < min_len && a[i] == b[i] {
        i += 1;
    }

    if la == lb {
        // One substitution:
        if a[i + 1..] == b[i + 1..] {
            return true;
        }
        // One adjacent transposition:
        i + 1 < la && a[i] == b[i + 1] && a[i + 1] == b[i] && a[i + 2..] == b[i + 2..]
    } else if la + 1 == lb {
        // One omission in `a` (insertion in `b`):
        a[i..] == b[i + 1..]
    } else {
        // One insertion in `a` (omission in `b`):
        a[i + 1..] == b[i..]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SuggestRankKey {
    pub period_rank: u8,
    pub reading_index: usize,
    pub kind_rank: u8,
    pub handle: String,
    pub name: String,
    pub alias_id: usize,
}

#[derive(Debug, Clone)]
pub struct VerifiedSuggest {
    pub alias_id: usize,
    pub rank: SuggestRankKey,
    pub matched_reading: String,
}

/// Verify an alias against a compact full-reading typo query on a single allowed path.
pub fn verify_suggest(compiled: &CompiledAlias, q_suggest: &str) -> Option<VerifiedSuggest> {
    let q_bytes = q_suggest.as_bytes();
    for path in &compiled.paths {
        if let Some(ref key) = path.full_reading_key {
            if is_one_osa_edit(q_bytes, key.as_bytes()) {
                return Some(VerifiedSuggest {
                    alias_id: compiled.alias_id,
                    rank: SuggestRankKey {
                        period_rank: period_rank(&compiled.alias.period),
                        reading_index: path.reading_index,
                        kind_rank: kind_rank(&compiled.alias.kind),
                        handle: compiled.alias.handle.clone(),
                        name: compiled.alias.name.clone(),
                        alias_id: compiled.alias_id,
                    },
                    matched_reading: path.raw_reading.clone(),
                });
            }
        }
    }
    None
}
