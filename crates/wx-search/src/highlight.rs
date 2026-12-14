use aho_corasick::AhoCorasick;
use serde::{Deserialize, Serialize};

use crate::normalize::{normalize_string, normalize_with_spans};

/// Structured, XSS-safe highlighted text segment produced in Rust memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightSpan {
    pub text: String,
    pub hit: bool,
}

/// Produce an exact, XSS-safe highlighted snippet over `raw` for `query_terms`.
///
/// Uses single-pass normalization + `orig_spans` byte mapping + `aho-corasick` matching +
/// interval merging + highest-density ~`max_chars` window snapping.
pub fn highlight_snippet(
    raw: &str,
    query_terms: &[String],
    max_chars: usize,
) -> Vec<HighlightSpan> {
    if raw.is_empty() {
        return Vec::new();
    }

    let norm_patterns: Vec<String> = query_terms
        .iter()
        .map(|t| normalize_string(t))
        .filter(|t| !t.is_empty())
        .collect();

    if norm_patterns.is_empty() {
        return vec![HighlightSpan {
            text: truncate_chars(raw, max_chars),
            hit: false,
        }];
    }

    let (norm_chars, orig_spans) = normalize_with_spans(raw);
    let norm_text: String = norm_chars.iter().collect();

    // Map UTF-8 byte offsets in `norm_text` -> char index in `norm_chars`.
    let mut norm_byte_to_char_idx = vec![0usize; norm_text.len() + 1];
    for (ci, (bi, ch)) in norm_text.char_indices().enumerate() {
        norm_byte_to_char_idx[bi] = ci;
        norm_byte_to_char_idx[bi + ch.len_utf8()] = ci + 1;
    }

    let Ok(ac) = AhoCorasick::new(&norm_patterns) else {
        return vec![HighlightSpan {
            text: truncate_chars(raw, max_chars),
            hit: false,
        }];
    };

    // Find all matches (overlapping so adjacent/shared substrings merge cleanly) and convert to
    // original UTF-8 byte ranges.
    let mut char_hits: Vec<(usize, usize, usize)> = Vec::new(); // (start_ci, end_ci, pattern_id)
    for m in ac.find_overlapping_iter(&norm_text) {
        let start_ci = norm_byte_to_char_idx[m.start()];
        let end_ci = norm_byte_to_char_idx[m.end()];
        if start_ci < end_ci && end_ci <= orig_spans.len() {
            char_hits.push((start_ci, end_ci, m.pattern().as_usize()));
        }
    }

    if char_hits.is_empty() {
        return vec![HighlightSpan {
            text: truncate_chars(raw, max_chars),
            hit: false,
        }];
    }

    // Pick best window in char coordinates maximizing distinct patterns + hit density.
    let total_chars = norm_chars.len();
    let (win_start_ci, win_end_ci) = select_best_window(total_chars, max_chars, &char_hits, &norm_chars);

    // Filter hits within window and merge overlapping/adjacent original UTF-8 byte ranges.
    let mut byte_intervals: Vec<(usize, usize)> = char_hits
        .iter()
        .filter(|&&(s, e, _)| s >= win_start_ci && e <= win_end_ci)
        .map(|&(s, e, _)| (orig_spans[s].0, orig_spans[e - 1].1))
        .collect();
    byte_intervals.sort_unstable();

    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in byte_intervals {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let win_byte_start = orig_spans[win_start_ci].0;
    let win_byte_end = orig_spans[win_end_ci - 1].1;

    let mut out = Vec::new();
    if win_start_ci > 0 {
        out.push(HighlightSpan {
            text: "…".to_string(),
            hit: false,
        });
    }

    let mut cursor = win_byte_start;
    for (hs, he) in merged {
        if hs > cursor {
            out.push(HighlightSpan {
                text: raw[cursor..hs].to_string(),
                hit: false,
            });
        }
        out.push(HighlightSpan {
            text: raw[hs..he].to_string(),
            hit: true,
        });
        cursor = he;
    }

    if cursor < win_byte_end {
        out.push(HighlightSpan {
            text: raw[cursor..win_byte_end].to_string(),
            hit: false,
        });
    }

    if win_end_ci < total_chars {
        out.push(HighlightSpan {
            text: "…".to_string(),
            hit: false,
        });
    }

    out
}

fn select_best_window(
    total_chars: usize,
    max_chars: usize,
    hits: &[(usize, usize, usize)],
    norm_chars: &[char],
) -> (usize, usize) {
    if total_chars <= max_chars || max_chars == 0 {
        return (0, total_chars);
    }

    let mut best_score = (0usize, 0usize); // (distinct_patterns, total_hits)
    let mut best_range = (0usize, max_chars.min(total_chars));

    for &(hs, _, _) in hits {
        let start = hs.saturating_sub(max_chars / 4);
        let end = (start + max_chars).min(total_chars);
        let start = end.saturating_sub(max_chars);

        let mut distinct = std::collections::HashSet::new();
        let mut count = 0usize;
        for &(s, e, pid) in hits {
            if s >= start && e <= end {
                distinct.insert(pid);
                count += 1;
            }
        }
        let score = (distinct.len(), count);
        if score > best_score {
            best_score = score;
            best_range = (start, end);
        }
    }

    // Gently snap window edges to nearby punctuation/newline if within 12 chars.
    let (mut s, mut e) = best_range;
    if s > 0 {
        let first_hit_in_win = hits.iter().find(|h| h.0 >= s).map(|h| h.0).unwrap_or(s);
        let search_limit = (s + 12).min(first_hit_in_win);
        for i in s..search_limit {
            if is_break_char(norm_chars[i]) {
                s = i + 1;
                break;
            }
        }
    }
    if e < total_chars {
        let last_hit_in_win = hits
            .iter()
            .rev()
            .find(|h| h.1 <= e)
            .map(|h| h.1)
            .unwrap_or(e);
        let search_floor = e.saturating_sub(12).max(last_hit_in_win);
        for i in (search_floor..e).rev() {
            if is_break_char(norm_chars[i]) {
                e = i + 1;
                break;
            }
        }
    }
    (s.min(e), e.max(s + 1).min(total_chars))
}

fn is_break_char(c: char) -> bool {
    matches!(c, '\n' | '。' | '！' | '？' | '，' | '.' | ',' | '!' | '?' | ';' | '；')
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_traditional_and_fullwidth_preserving_original_bytes() {
        let raw = "昨天在Ａ座銀行用微信立減金买了星巴克";
        let spans = highlight_snippet(raw, &["a座银行".into(), "立减金".into()], 120);
        let hits: Vec<&str> = spans.iter().filter(|s| s.hit).map(|s| s.text.as_str()).collect();
        assert_eq!(hits, vec!["Ａ座銀行", "立減金"]);
        let reconstructed: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(reconstructed, raw);
    }

    #[test]
    fn windows_long_text_around_densest_match() {
        let prefix = "这是一段很长的背景闲聊内容。".repeat(12);
        let raw = format!("{prefix}关键发票在星巴克用立减金报销。结尾说明。");
        let spans = highlight_snippet(&raw, &["星巴克".into(), "立减金".into()], 40);
        assert!(spans.iter().any(|s| s.hit && s.text == "星巴克"));
        assert!(spans.iter().any(|s| s.hit && s.text == "立减金"));
        assert!(spans[0].text == "…");
    }
}
