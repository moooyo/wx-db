use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

use crate::normalize::{is_cjk, normalize_char};

pub const BIGRAM_TOKENIZER_NAME: &str = "wx_cjk_bigram";
pub const UNIGRAM_TOKENIZER_NAME: &str = "wx_cjk_unigram";

/// Cross-source separator (`\u{001E}`) that inserts a +100 position gap so phrases
/// never match across body / rich card / OCR / Whisper boundaries.
pub const SOURCE_SEPARATOR: char = '\u{001E}';

/// Deterministic zero-dictionary CJK Bigram + Latin word tokenizer for WeChat chat search.
///
/// - Consecutive CJK runs of length >= 2 emit overlapping 2-char bigrams with consecutive
///   positions (`pos + 1`), making `PhraseQuery(slop = 0)` mathematically equivalent to an
///   exact contiguous substring match.
/// - Isolated single CJK chars emit as-is.
/// - Contiguous ASCII alphanumeric sequences stay intact.
/// - Punctuation inserts a +2 position gap to prevent cross-sentence false phrases.
#[derive(Clone, Default)]
pub struct WxCjkBigramTokenizer;

impl Tokenizer for WxCjkBigramTokenizer {
    type TokenStream<'a> = VecTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        VecTokenStream::new(tokenize_bigram_tokens(text))
    }
}

/// Compact single-CJK fallback tokenizer (indexed without positions).
#[derive(Clone, Default)]
pub struct WxCjkUnigramTokenizer;

impl Tokenizer for WxCjkUnigramTokenizer {
    type TokenStream<'a> = VecTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        let mut tokens = Vec::new();
        let mut pos = 0usize;
        for (byte_idx, ch) in text.char_indices() {
            let nc = normalize_char(ch);
            if is_cjk(nc) {
                tokens.push(Token {
                    offset_from: byte_idx,
                    offset_to: byte_idx + ch.len_utf8(),
                    position: pos,
                    text: nc.to_string(),
                    position_length: 1,
                });
                pos += 1;
            }
        }
        VecTokenStream::new(tokens)
    }
}

pub struct VecTokenStream {
    tokens: Vec<Token>,
    idx: usize,
}

impl VecTokenStream {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, idx: 0 }
    }
}

impl TokenStream for VecTokenStream {
    fn advance(&mut self) -> bool {
        if self.idx < self.tokens.len() {
            self.idx += 1;
            true
        } else {
            false
        }
    }

    fn token(&self) -> &Token {
        &self.tokens[self.idx - 1]
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.tokens[self.idx - 1]
    }
}

/// Core deterministic tokenization shared by index writes and query compilation.
pub fn tokenize_bigram_tokens(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut pos: usize = 0;

    let mut cjk_run: Vec<(char, usize, usize)> = Vec::new();
    let mut latin_run: Vec<(char, usize, usize)> = Vec::new();

    let flush_cjk = |run: &mut Vec<(char, usize, usize)>, tokens: &mut Vec<Token>, pos: &mut usize| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            let (c, s, e) = run[0];
            tokens.push(Token {
                offset_from: s,
                offset_to: e,
                position: *pos,
                text: c.to_string(),
                position_length: 1,
            });
            *pos += 1;
        } else {
            for w in run.windows(2) {
                let mut bi = String::with_capacity(6);
                bi.push(w[0].0);
                bi.push(w[1].0);
                tokens.push(Token {
                    offset_from: w[0].1,
                    offset_to: w[1].2,
                    position: *pos,
                    text: bi,
                    position_length: 1,
                });
                *pos += 1;
            }
        }
        run.clear();
    };

    let flush_latin =
        |run: &mut Vec<(char, usize, usize)>, tokens: &mut Vec<Token>, pos: &mut usize| {
            if run.is_empty() {
                return;
            }
            let s = run[0].1;
            let e = run[run.len() - 1].2;
            let word: String = run.iter().map(|(c, _, _)| *c).collect();
            tokens.push(Token {
                offset_from: s,
                offset_to: e,
                position: *pos,
                text: word,
                position_length: 1,
            });
            *pos += 1;
            run.clear();
        };

    for (byte_idx, raw_ch) in text.char_indices() {
        let end = byte_idx + raw_ch.len_utf8();
        if raw_ch == SOURCE_SEPARATOR {
            flush_cjk(&mut cjk_run, &mut tokens, &mut pos);
            flush_latin(&mut latin_run, &mut tokens, &mut pos);
            pos += 100;
            continue;
        }

        let ch = normalize_char(raw_ch);
        if is_cjk(ch) {
            flush_latin(&mut latin_run, &mut tokens, &mut pos);
            cjk_run.push((ch, byte_idx, end));
        } else if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens, &mut pos);
            latin_run.push((ch, byte_idx, end));
        } else if ch.is_whitespace() {
            flush_cjk(&mut cjk_run, &mut tokens, &mut pos);
            flush_latin(&mut latin_run, &mut tokens, &mut pos);
        } else {
            // Punctuation boundary: prevent cross-sentence false phrase matches.
            let had_tokens = !cjk_run.is_empty() || !latin_run.is_empty();
            flush_cjk(&mut cjk_run, &mut tokens, &mut pos);
            flush_latin(&mut latin_run, &mut tokens, &mut pos);
            if had_tokens {
                pos += 2;
            }
        }
    }

    flush_cjk(&mut cjk_run, &mut tokens, &mut pos);
    flush_latin(&mut latin_run, &mut tokens, &mut pos);

    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bigram_tokenizer_splits_cjk_latin_and_inserts_punctuation_gaps() {
        let toks = tokenize_bigram_tokens("昨在Ａ座星巴克。立减金");
        let pairs: Vec<(&str, usize)> = toks.iter().map(|t| (t.text.as_str(), t.position)).collect();
        assert_eq!(
            pairs,
            vec![
                ("昨在", 0),
                ("a", 1),
                ("座星", 2),
                ("星巴", 3),
                ("巴克", 4),
                // punctuation adds +2 gap (5 -> 7)
                ("立减", 7),
                ("减金", 8),
            ]
        );
    }

    #[test]
    fn source_separator_inserts_large_gap() {
        let toks = tokenize_bigram_tokens("正文\u{001E}标题");
        assert_eq!(toks[0].text, "正文");
        assert_eq!(toks[1].text, "标题");
        assert!(toks[1].position - toks[0].position >= 100);
    }
}
