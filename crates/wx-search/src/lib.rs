use serde::{Deserialize, Serialize};

/// Dimensional hit kind carried by every indexed document in `search/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitKind {
    Message,
    Ocr,
    Voice,
    Forwarded,
    Chunk,
}

/// Structured, XSS-safe highlighted text segment produced by the memory highlighter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightSpan {
    pub text: String,
    pub hit: bool,
}

/// Search engine trait to be implemented by Tantivy + `usearch` HNSW in Phase 1 / Phase 3.
pub trait SearchBackend {
    fn backend_name(&self) -> &'static str;
}
