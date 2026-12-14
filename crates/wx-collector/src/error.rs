use thiserror::Error;

#[derive(Debug, Error)]
pub enum CollectorError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("zstd decode error: {0}")]
    Zstd(String),

    #[error("invalid key: {0}")]
    InvalidKey(String),

    #[error("key not configured for account '{0}'")]
    KeyNotConfigured(String),

    #[error("incorrect database key or corrupted page {page_num}")]
    HmacMismatch { page_num: u32 },

    #[error("aes decryption failed: {0}")]
    AesFailed(String),

    #[error("database file too small (expected >= {expected}, got {actual})")]
    FileTooSmall { expected: usize, actual: usize },

    #[error("database is already plaintext SQLite")]
    AlreadyDecrypted,

    #[error("invalid WAL header: {0}")]
    InvalidWal(String),

    #[error("invalid media format: {0}")]
    InvalidMedia(String),

    #[error("media key missing or could not be detected: {0}")]
    MediaKeyMissing(String),

    #[error("snapshot failed: {0}")]
    Snapshot(String),
}
