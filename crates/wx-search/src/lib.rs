pub mod engine;
pub mod error;
pub mod highlight;
pub mod normalize;
pub mod query_parser;
pub mod semantic;
pub mod tokenizer;

pub use engine::{
    IndexState, IndexSyncSummary, SearchEngine, SearchHit, SearchMode, SearchResponse, TalkerFacet,
    TOKENIZER_VERSION,
};
pub use error::SearchError;
pub use highlight::{highlight_snippet, HighlightSpan};
pub use normalize::{is_cjk, normalize_char, normalize_string, normalize_with_spans};
pub use query_parser::SearchRequest;
pub use semantic::{
    chunk_messages, fuse_rrf, ChunkMessageInput, ConversationChunk, ConversationChunker,
    EmbeddingProvider, ExternalEmbeddingConfig, LocalCharNgramEmbedder, QuantizedVectorIndex,
    SemanticHit, DEFAULT_MAX_CHARS, DEFAULT_MAX_GAP_SECS,
};
pub use tokenizer::{
    tokenize_bigram_tokens, WxCjkBigramTokenizer, WxCjkUnigramTokenizer, BIGRAM_TOKENIZER_NAME,
    SOURCE_SEPARATOR, UNIGRAM_TOKENIZER_NAME,
};
