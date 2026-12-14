use serde::{Deserialize, Serialize};
use wx_core::RawMessageEnvelope;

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
