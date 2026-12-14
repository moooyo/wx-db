pub mod backup;
pub mod http;
pub mod mcp;
pub mod redaction;
pub mod security;

use serde::{Deserialize, Serialize};
use wx_core::RawMessageEnvelope;

pub use backup::{create_online_backup, BackupFileEntry, BackupManifest};
pub use http::{build_router, AppState, LiveChangeNotification};

pub async fn serve_tcp(
    listener: tokio::net::TcpListener,
    app: axum::Router,
) -> std::io::Result<()> {
    axum::serve(listener, app).await
}
pub use mcp::{handle_mcp_request, run_mcp_stdio, McpScopeConfig};
pub use redaction::redact_sensitive_text;
pub use security::SecurityPolicy;

/// Unified ingest sink trait enabling both standalone in-process archival and
/// two-stage Mac-collector -> Linux-server HTTP delivery.
pub trait IngestSink {
    type Error;

    fn push_messages(&mut self, batch: &[RawMessageEnvelope]) -> Result<IngestAck, Self::Error>;
}

/// Server acknowledgment returned only after `evidence.db` `COMMIT` succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestAck {
    pub inserted: usize,
    pub latest_evidence_seq: i64,
}
