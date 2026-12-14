//! Unicode folding, literal/phonetic normalization, unit segmentation,
//! aligned reading compilation, and adjacent-pair extraction for contact search.

use std::collections::BTreeSet;

/// Deterministic cap on aligned reading paths kept per alias assertion.
pub const MAX_READING_PATHS: usize = 32;

/// Minimum full-reading length (ASCII letters) eligible for typo suggestions.
pub const MIN_SUGGEST_LEN: usize = 5;

/// Maximum full-reading length (ASCII letters) eligible for typo suggestions.
pub const MAX_SUGGEST_LEN: usize = 32;

const COMBINING_GRAVE: char = '\u{0300}';
const COMBINING_ACUTE: char = '\u{0301}';
const COMBINING_CIRCUMFLEX: char = '\u{0302}';
const COMBINING_MACRON: char = '\u{0304}';
const COMBINING_DIAERESIS: char = '\u{0308}';
const COMBINING_CARON: char = '\u{030C}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    Han,
    Latin,
    Digits,
    Literal,
}

/// One segmented unit of an original contact name with its exact UTF-8 byte span.
#[derive(Debug, Clone)]
pub struct NameUnit {
    pub kind: UnitKind,
    pub byte_start: usize,
    pub byte_end: usize,
    /// Literal-normalized characters (full-width & ASCII case folded, NFC Latin).
    pub lit_chars: Vec<char>,
    /// Phonetically folded characters of the unit text itself (for Latin/Digits/Literal).
    pub phon_chars: Vec<char>,
}

/// One unit inside a single aligned reading path.
#[derive(Debug, Clone)]
pub struct AlignedUnit {
    pub kind: UnitKind,
    pub byte_start: usize,
    pub byte_end: usize,
    /// Literal-normalized chars of the original unit.
    pub lit_chars: Vec<char>,
    /// Phonetically folded chars of the original unit (used for non-Han units).
    pub phon_chars: Vec<char>,
    /// Phonetically folded Han syllable (non-empty for `UnitKind::Han`, empty otherwise).
    pub syllable_chars: Vec<char>,
}

/// One complete aligned reading path for an alias.
#[derive(Debug, Clone)]
pub struct ReadingPath {
    /// Index of this reading in `Alias::readings` (lower = higher preference).
    pub reading_index: usize,
    /// Original reading string as supplied by the caller.
    pub raw_reading: String,
    /// Aligned units matching the original name 1-to-1.
    pub units: Vec<AlignedUnit>,
    /// Compact full reading if eligible for `suggest` (5..=32 ASCII lowercase letters).
    pub full_reading_key: Option<String>,
}

/// Parsed phonetic query with explicit unit boundaries preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneticQuery {
    pub chars: Vec<char>,
    /// `sep_before[i] == true` requires a real unit boundary immediately before `chars[i]`.
    pub sep_before: Vec<bool>,
}

/// Fold full-width ASCII (`U+FF01..=U+FF5E`) to standard ASCII (`U+0021..=U+007E`).
#[inline]
pub fn fold_fullwidth_ascii(ch: char) -> char {
    let code = ch as u32;
    if (0xFF01..=0xFF5E).contains(&code) {
        char::from_u32(code - 0xFEE0).unwrap_or(ch)
    } else {
        ch
    }
}

#[inline]
pub fn is_han(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3007
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x2F800..=0x2FA1F
            | 0x30000..=0x3134F
            | 0x31350..=0x323AF
    )
}

#[inline]
fn is_handled_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        COMBINING_GRAVE
            | COMBINING_ACUTE
            | COMBINING_CIRCUMFLEX
            | COMBINING_MACRON
            | COMBINING_DIAERESIS
            | COMBINING_CARON
    )
}

#[inline]
fn is_combining_diacritical(ch: char) -> bool {
    ('\u{0300}'..='\u{036F}').contains(&ch)
}

#[inline]
pub fn is_phonetic_apostrophe(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{02BC}' | '\u{FF07}')
}

#[inline]
pub fn is_phonetic_separator(ch: char) -> bool {
    ch.is_whitespace() || is_phonetic_apostrophe(ch)
}

/// Decompose a Latin/pinyin character into `(lowercase_base, has_diaeresis, optional_tone_mark)`.
fn decompose_pinyin_char(ch: char) -> Option<(char, bool, Option<char>)> {
    match ch {
        'a' | 'A' => Some(('a', false, None)),
        'ā' | 'Ā' => Some(('a', false, Some(COMBINING_MACRON))),
        'á' | 'Á' => Some(('a', false, Some(COMBINING_ACUTE))),
        'ǎ' | 'Ǎ' => Some(('a', false, Some(COMBINING_CARON))),
        'à' | 'À' => Some(('a', false, Some(COMBINING_GRAVE))),
        'e' | 'E' => Some(('e', false, None)),
        'ē' | 'Ē' => Some(('e', false, Some(COMBINING_MACRON))),
        'é' | 'É' => Some(('e', false, Some(COMBINING_ACUTE))),
        'ě' | 'Ě' => Some(('e', false, Some(COMBINING_CARON))),
        'è' | 'È' => Some(('e', false, Some(COMBINING_GRAVE))),
        'ê' | 'Ê' => Some(('e', false, Some(COMBINING_CIRCUMFLEX))),
        'i' | 'I' => Some(('i', false, None)),
        'ī' | 'Ī' => Some(('i', false, Some(COMBINING_MACRON))),
        'í' | 'Í' => Some(('i', false, Some(COMBINING_ACUTE))),
        'ǐ' | 'Ǐ' => Some(('i', false, Some(COMBINING_CARON))),
        'ì' | 'Ì' => Some(('i', false, Some(COMBINING_GRAVE))),
        'o' | 'O' => Some(('o', false, None)),
        'ō' | 'Ō' => Some(('o', false, Some(COMBINING_MACRON))),
        'ó' | 'Ó' => Some(('o', false, Some(COMBINING_ACUTE))),
        'ǒ' | 'Ǒ' => Some(('o', false, Some(COMBINING_CARON))),
        'ò' | 'Ò' => Some(('o', false, Some(COMBINING_GRAVE))),
        'u' | 'U' => Some(('u', false, None)),
        'ū' | 'Ū' => Some(('u', false, Some(COMBINING_MACRON))),
        'ú' | 'Ú' => Some(('u', false, Some(COMBINING_ACUTE))),
        'ǔ' | 'Ǔ' => Some(('u', false, Some(COMBINING_CARON))),
        'ù' | 'Ù' => Some(('u', false, Some(COMBINING_GRAVE))),
        'ü' | 'Ü' => Some(('u', true, None)),
        'ǖ' | 'Ǖ' => Some(('u', true, Some(COMBINING_MACRON))),
        'ǘ' | 'Ǘ' => Some(('u', true, Some(COMBINING_ACUTE))),
        'ǚ' | 'Ǚ' => Some(('u', true, Some(COMBINING_CARON))),
        'ǜ' | 'Ǜ' => Some(('u', true, Some(COMBINING_GRAVE))),
        'n' | 'N' => Some(('n', false, None)),
        'ń' | 'Ń' => Some(('n', false, Some(COMBINING_ACUTE))),
        'ň' | 'Ň' => Some(('n', false, Some(COMBINING_CARON))),
        'ǹ' | 'Ǹ' => Some(('n', false, Some(COMBINING_GRAVE))),
        'm' | 'M' => Some(('m', false, None)),
        'ḿ' | 'Ḿ' => Some(('m', false, Some(COMBINING_ACUTE))),
        _ => None,
    }
}

/// Recompose a lowercase NFC character for literal matching so NFC and NFD forms agree
/// without discarding diacritics.
fn compose_pinyin_nfc(base: char, has_diaeresis: bool, tone: Option<char>) -> Option<char> {
    match (base, has_diaeresis, tone) {
        ('a', false, None) => Some('a'),
        ('a', false, Some(COMBINING_MACRON)) => Some('ā'),
        ('a', false, Some(COMBINING_ACUTE)) => Some('á'),
        ('a', false, Some(COMBINING_CARON)) => Some('ǎ'),
        ('a', false, Some(COMBINING_GRAVE)) => Some('à'),
        ('e', false, None) => Some('e'),
        ('e', false, Some(COMBINING_MACRON)) => Some('ē'),
        ('e', false, Some(COMBINING_ACUTE)) => Some('é'),
        ('e', false, Some(COMBINING_CARON)) => Some('ě'),
        ('e', false, Some(COMBINING_GRAVE)) => Some('è'),
        ('e', false, Some(COMBINING_CIRCUMFLEX)) => Some('ê'),
        ('i', false, None) => Some('i'),
        ('i', false, Some(COMBINING_MACRON)) => Some('ī'),
        ('i', false, Some(COMBINING_ACUTE)) => Some('í'),
        ('i', false, Some(COMBINING_CARON)) => Some('ǐ'),
        ('i', false, Some(COMBINING_GRAVE)) => Some('ì'),
        ('o', false, None) => Some('o'),
        ('o', false, Some(COMBINING_MACRON)) => Some('ō'),
        ('o', false, Some(COMBINING_ACUTE)) => Some('ó'),
        ('o', false, Some(COMBINING_CARON)) => Some('ǒ'),
        ('o', false, Some(COMBINING_GRAVE)) => Some('ò'),
        ('u', false, None) => Some('u'),
        ('u', false, Some(COMBINING_MACRON)) => Some('ū'),
        ('u', false, Some(COMBINING_ACUTE)) => Some('ú'),
        ('u', false, Some(COMBINING_CARON)) => Some('ǔ'),
        ('u', false, Some(COMBINING_GRAVE)) => Some('ù'),
        ('u', true, None) => Some('ü'),
        ('u', true, Some(COMBINING_MACRON)) => Some('ǖ'),
        ('u', true, Some(COMBINING_ACUTE)) => Some('ǘ'),
        ('u', true, Some(COMBINING_CARON)) => Some('ǚ'),
        ('u', true, Some(COMBINING_GRAVE)) => Some('ǜ'),
        ('n', false, None) => Some('n'),
        ('n', false, Some(COMBINING_ACUTE)) => Some('ń'),
        ('n', false, Some(COMBINING_CARON)) => Some('ň'),
        ('n', false, Some(COMBINING_GRAVE)) => Some('ǹ'),
        ('m', false, None) => Some('m'),
        ('m', false, Some(COMBINING_ACUTE)) => Some('ḿ'),
        _ => None,
    }
}

/// Literal normalization: folds full-width ASCII and ASCII case, canonicalizes known
/// NFC/NFD Latin diacritics without stripping them, preserves symbols/digits/scripts,
/// and retains original UTF-8 byte spans `(char, byte_start, byte_end)`.
pub fn normalize_literal(input: &str) -> Vec<(char, usize, usize)> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.char_indices().peekable();

    while let Some((start, raw_ch)) = iter.next() {
        let mut end = start + raw_ch.len_utf8();
        let folded = fold_fullwidth_ascii(raw_ch);
        let lowered = if folded.is_ascii_uppercase() {
            folded.to_ascii_lowercase()
        } else {
            folded
        };

        if let Some((base, mut has_diaeresis, mut tone)) = decompose_pinyin_char(lowered) {
            let mut extra_marks = Vec::new();
            while let Some(&(_, next_ch)) = iter.peek() {
                if is_handled_combining_mark(next_ch) {
                    let (m_start, m_ch) = iter.next().unwrap();
                    let m_end = m_start + m_ch.len_utf8();
                    if m_ch == COMBINING_DIAERESIS && !has_diaeresis {
                        has_diaeresis = true;
                        end = m_end;
                    } else if m_ch != COMBINING_DIAERESIS && tone.is_none() {
                        tone = Some(m_ch);
                        end = m_end;
                    } else {
                        extra_marks.push((m_ch, m_start, m_end));
                    }
                } else {
                    break;
                }
            }
            if let Some(nfc) = compose_pinyin_nfc(base, has_diaeresis, tone) {
                out.push((nfc, start, end));
            } else {
                // Keep base and any uncomposable marks literally.
                out.push((base, start, start + raw_ch.len_utf8()));
                if has_diaeresis {
                    out.push((COMBINING_DIAERESIS, start, end));
                }
                if let Some(t) = tone {
                    out.push((t, start, end));
                }
            }
            for mark in extra_marks {
                out.push(mark);
            }
        } else {
            out.push((lowered, start, end));
        }
    }

    out
}

/// Phonetic folding of a contiguous token (no separators):
/// - Folds full-width ASCII and ASCII case.
/// - Maps `ü`, `v`, `u:` (including NFD `u` + `\u{0308}` and toned `ǖǘǚǜ`) to `'v'`
///   **before** removing tone marks.
/// - Removes tone marks on pinyin vowels (`āáǎà` -> `a`, etc., both NFC and NFD).
/// - Preserves Han characters, digits, symbols, and non-Han scripts verbatim.
pub fn normalize_phonetic_token(input: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(input.len());
    let mut iter = input.chars().peekable();

    while let Some(raw_ch) = iter.next() {
        let folded = fold_fullwidth_ascii(raw_ch);
        let lowered = if folded.is_ascii_uppercase() {
            folded.to_ascii_lowercase()
        } else {
            folded
        };

        if let Some((base, mut has_diaeresis, _tone)) = decompose_pinyin_char(lowered) {
            while let Some(&next_ch) = iter.peek() {
                if is_handled_combining_mark(next_ch) {
                    iter.next();
                    if next_ch == COMBINING_DIAERESIS {
                        has_diaeresis = true;
                    }
                } else {
                    break;
                }
            }
            if base == 'u' {
                if has_diaeresis {
                    out.push('v');
                } else if iter
                    .peek()
                    .map(|&c| fold_fullwidth_ascii(c) == ':')
                    .unwrap_or(false)
                {
                    iter.next();
                    out.push('v');
                } else {
                    out.push('u');
                }
            } else {
                out.push(base);
            }
        } else if lowered == 'v' {
            // Consume any stray tone marks attached to `v`.
            while let Some(&next_ch) = iter.peek() {
                if is_handled_combining_mark(next_ch) {
                    iter.next();
                } else {
                    break;
                }
            }
            out.push('v');
        } else {
            out.push(lowered);
        }
    }

    out
}

/// Parse a user query into a phonetic query with explicit unit boundaries.
/// Returns `None` for empty inputs, dangling apostrophes, or single-character inputs
/// (single-character queries are handled by the literal lane only).
pub fn parse_phonetic_query(input: &str) -> Option<PhoneticQuery> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    let first_ch = trimmed.chars().next()?;
    let last_ch = trimmed.chars().next_back()?;
    if is_phonetic_apostrophe(first_ch) || is_phonetic_apostrophe(last_ch) {
        return None;
    }

    let mut chars = Vec::new();
    let mut sep_before = Vec::new();
    let mut segment = String::new();
    let mut pending_sep = false;

    for ch in trimmed.chars() {
        if is_phonetic_separator(ch) {
            if !segment.is_empty() {
                let folded = normalize_phonetic_token(&segment);
                for (idx, fc) in folded.into_iter().enumerate() {
                    sep_before.push(idx == 0 && pending_sep && !chars.is_empty());
                    chars.push(fc);
                }
                segment.clear();
            }
            if !chars.is_empty() {
                pending_sep = true;
            }
        } else {
            segment.push(ch);
        }
    }

    if !segment.is_empty() {
        let folded = normalize_phonetic_token(&segment);
        for (idx, fc) in folded.into_iter().enumerate() {
            sep_before.push(idx == 0 && pending_sep && !chars.is_empty());
            chars.push(fc);
        }
    }

    if chars.len() < 2 {
        return None;
    }

    Some(PhoneticQuery { chars, sep_before })
}

/// Parse a user query for full-reading typo recovery (`suggest`).
/// Eligible iff the trimmed input contains no explicit separators and folds to
/// 5..=32 ASCII lowercase letters.
pub fn parse_suggest_query(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().any(is_phonetic_separator) {
        return None;
    }
    let folded = normalize_phonetic_token(trimmed);
    if folded.len() < MIN_SUGGEST_LEN || folded.len() > MAX_SUGGEST_LEN {
        return None;
    }
    if !folded.iter().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    Some(folded.into_iter().collect())
}

fn is_latin_unit_base(ch: char) -> bool {
    let folded = fold_fullwidth_ascii(ch);
    folded.is_ascii_alphabetic() || decompose_pinyin_char(folded).is_some()
}

fn is_digit_unit_char(ch: char) -> bool {
    fold_fullwidth_ascii(ch).is_ascii_digit()
}

/// Segment an original contact name into aligned units:
/// Han graphemes, maximal Latin word runs, maximal digit runs, and individual literal
/// symbols/other-script graphemes. Whitespace acts as a unit boundary rather than a unit.
pub fn segment_name_units(name: &str) -> Vec<NameUnit> {
    let mut units = Vec::new();
    let mut iter = name.char_indices().peekable();

    while let Some((start, ch)) = iter.next() {
        if ch.is_whitespace() {
            continue;
        }

        if is_han(ch) {
            let end = start + ch.len_utf8();
            let slice = &name[start..end];
            let lit_chars: Vec<char> = normalize_literal(slice).into_iter().map(|t| t.0).collect();
            let phon_chars = normalize_phonetic_token(slice);
            units.push(NameUnit {
                kind: UnitKind::Han,
                byte_start: start,
                byte_end: end,
                lit_chars,
                phon_chars,
            });
        } else if is_latin_unit_base(ch) {
            let mut end = start + ch.len_utf8();
            while let Some(&(n_start, n_ch)) = iter.peek() {
                if is_latin_unit_base(n_ch) || is_combining_diacritical(n_ch) {
                    iter.next();
                    end = n_start + n_ch.len_utf8();
                } else {
                    break;
                }
            }
            let slice = &name[start..end];
            let lit_chars: Vec<char> = normalize_literal(slice).into_iter().map(|t| t.0).collect();
            let phon_chars = normalize_phonetic_token(slice);
            units.push(NameUnit {
                kind: UnitKind::Latin,
                byte_start: start,
                byte_end: end,
                lit_chars,
                phon_chars,
            });
        } else if is_digit_unit_char(ch) {
            let mut end = start + ch.len_utf8();
            while let Some(&(n_start, n_ch)) = iter.peek() {
                if is_digit_unit_char(n_ch) {
                    iter.next();
                    end = n_start + n_ch.len_utf8();
                } else {
                    break;
                }
            }
            let slice = &name[start..end];
            let lit_chars: Vec<char> = normalize_literal(slice).into_iter().map(|t| t.0).collect();
            let phon_chars = normalize_phonetic_token(slice);
            units.push(NameUnit {
                kind: UnitKind::Digits,
                byte_start: start,
                byte_end: end,
                lit_chars,
                phon_chars,
            });
        } else {
            let mut end = start + ch.len_utf8();
            while let Some(&(n_start, n_ch)) = iter.peek() {
                if is_combining_diacritical(n_ch) {
                    iter.next();
                    end = n_start + n_ch.len_utf8();
                } else {
                    break;
                }
            }
            let slice = &name[start..end];
            let lit_chars: Vec<char> = normalize_literal(slice).into_iter().map(|t| t.0).collect();
            let phon_chars = normalize_phonetic_token(slice);
            units.push(NameUnit {
                kind: UnitKind::Literal,
                byte_start: start,
                byte_end: end,
                lit_chars,
                phon_chars,
            });
        }
    }

    units
}

/// Align supplied space-delimited readings to segmented name units.
/// Malformed/unaligned or empty readings are skipped while preserving literal search.
pub fn compile_reading_paths(units: &[NameUnit], readings: &[String]) -> Vec<ReadingPath> {
    if units.is_empty() || readings.is_empty() {
        return Vec::new();
    }

    let mut paths = Vec::new();
    for (reading_index, raw) in readings.iter().take(MAX_READING_PATHS).enumerate() {
        let tokens: Vec<&str> = raw.split_whitespace().collect();
        if tokens.len() != units.len() {
            continue;
        }

        let mut aligned = Vec::with_capacity(units.len());
        let mut full_chars = Vec::new();
        let mut valid = true;

        for (unit, token) in units.iter().zip(tokens.iter()) {
            let token_phon = normalize_phonetic_token(token);
            if token_phon.is_empty() {
                valid = false;
                break;
            }
            let syllable_chars = if unit.kind == UnitKind::Han {
                full_chars.extend_from_slice(&token_phon);
                token_phon
            } else {
                full_chars.extend_from_slice(&unit.phon_chars);
                Vec::new()
            };

            aligned.push(AlignedUnit {
                kind: unit.kind,
                byte_start: unit.byte_start,
                byte_end: unit.byte_end,
                lit_chars: unit.lit_chars.clone(),
                phon_chars: unit.phon_chars.clone(),
                syllable_chars,
            });
        }

        if !valid {
            continue;
        }

        let full_reading_key = if full_chars.len() >= MIN_SUGGEST_LEN
            && full_chars.len() <= MAX_SUGGEST_LEN
            && full_chars.iter().all(|c| c.is_ascii_lowercase())
        {
            Some(full_chars.into_iter().collect())
        } else {
            None
        };

        paths.push(ReadingPath {
            reading_index,
            raw_reading: raw.clone(),
            units: aligned,
            full_reading_key,
        });
    }

    paths
}

/// Format an adjacent character pair into a compact UTF-8 term key.
#[inline]
pub fn pair_key(a: char, b: char) -> String {
    let mut s = String::with_capacity(a.len_utf8() + b.len_utf8());
    s.push(a);
    s.push(b);
    s
}

/// Emit all adjacent character pairs from a slice of characters.
pub fn adjacent_pairs(chars: &[char]) -> Vec<String> {
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    for w in chars.windows(2) {
        seen.insert(pair_key(w[0], w[1]));
    }
    seen.into_iter().collect()
}

/// Emit all phonetic candidate pairs for a single reading path:
/// - Internal pairs of every unit rendering (Han syllable, Latin/Digits/Literal text).
/// - Boundary pairs between every possible ending char of unit `i` and beginning char
///   of unit `i + 1`.
pub fn collect_path_pairs(path: &ReadingPath, out: &mut BTreeSet<String>) {
    for unit in &path.units {
        match unit.kind {
            UnitKind::Han => {
                for w in unit.syllable_chars.windows(2) {
                    out.insert(pair_key(w[0], w[1]));
                }
            }
            UnitKind::Latin | UnitKind::Digits | UnitKind::Literal => {
                for w in unit.phon_chars.windows(2) {
                    out.insert(pair_key(w[0], w[1]));
                }
                if unit.lit_chars != unit.phon_chars {
                    for w in unit.lit_chars.windows(2) {
                        out.insert(pair_key(w[0], w[1]));
                    }
                }
            }
        }
    }

    for pair in path.units.windows(2) {
        let left = &pair[0];
        let right = &pair[1];

        let mut left_ends = Vec::with_capacity(3);
        match left.kind {
            UnitKind::Han => {
                if let Some(&c) = left.lit_chars.last() {
                    left_ends.push(c);
                }
                if let Some(&c) = left.syllable_chars.last() {
                    left_ends.push(c);
                }
                if let Some(&c) = left.syllable_chars.first() {
                    left_ends.push(c);
                }
            }
            UnitKind::Latin | UnitKind::Digits | UnitKind::Literal => {
                if let Some(&c) = left.phon_chars.last() {
                    left_ends.push(c);
                }
                if let Some(&c) = left.lit_chars.last() {
                    left_ends.push(c);
                }
            }
        }

        let mut right_starts = Vec::with_capacity(2);
        match right.kind {
            UnitKind::Han => {
                if let Some(&c) = right.lit_chars.first() {
                    right_starts.push(c);
                }
                if let Some(&c) = right.syllable_chars.first() {
                    right_starts.push(c);
                }
            }
            UnitKind::Latin | UnitKind::Digits | UnitKind::Literal => {
                if let Some(&c) = right.phon_chars.first() {
                    right_starts.push(c);
                }
                if let Some(&c) = right.lit_chars.first() {
                    right_starts.push(c);
                }
            }
        }

        for &a in &left_ends {
            for &b in &right_starts {
                out.insert(pair_key(a, b));
            }
        }
    }
}
