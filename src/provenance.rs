//! Source metadata belongs to immutable envelopes, not business payloads.
use crate::{archive::validate_name, Fact};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, Transaction};
use serde::{Deserialize, Serialize};

pub(crate) const SCHEMA: &str = "
CREATE TABLE source_bindings(
    producer TEXT NOT NULL, generation TEXT NOT NULL,
    namespace TEXT NOT NULL, source_schema TEXT NOT NULL,
    PRIMARY KEY(producer,generation)
) STRICT, WITHOUT ROWID;";

/// Only a proven conflict at a unique fact coordinate may park an item.
#[derive(Debug)]
pub(crate) enum Conflict {
    Uid(String),
    Version(String),
}
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Uid(_) => f.write_str("observation ID reused with different bytes"),
            Self::Version(_) => f.write_str("source version already has a different identity"),
        }
    }
}
impl std::error::Error for Conflict {}

#[derive(Serialize)]
pub(crate) struct Envelope<'a> {
    #[serde(flatten)]
    pub fact: &'a Fact,
    pub source_namespace: &'a str,
    pub source_schema_version: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prior_uid: Option<&'a str>,
}

#[derive(Deserialize)]
struct Origin {
    source_namespace: Option<String>,
    source_schema_version: Option<String>,
    producer_seq: Option<i64>,
    prior_uid: Option<String>,
}
fn source(f: &Fact, raw: &[u8]) -> Result<(String, String)> {
    let origin: Origin = serde_json::from_slice(raw)?;
    ensure!(
        origin.source_namespace.is_some() == origin.source_schema_version.is_some(),
        "incomplete source binding"
    );
    let namespace = origin.source_namespace.unwrap_or_else(|| "default".into());
    let schema = origin.source_schema_version.unwrap_or_else(|| "v1".into());
    validate_name(&namespace)?;
    validate_name(&schema)?;
    if let Some(seq) = origin.producer_seq {
        ensure!(
            seq > 0 && (f.version > 1) == origin.prior_uid.is_some(),
            "invalid observation lineage"
        );
    }
    if let Some(prior) = origin.prior_uid {
        validate_name(&prior)?;
        ensure!(
            origin.producer_seq.is_some() && prior != f.uid,
            "invalid predecessor"
        );
    }
    Ok((namespace, schema))
}

fn matches(db: &Connection, f: &Fact, namespace: &str, schema: &str) -> Result<()> {
    let valid:bool=db.prepare_cached("SELECT namespace=? AND source_schema=? FROM source_bindings WHERE producer=? AND generation=?")?
        .query_row(params![namespace,schema,f.producer,f.generation],|r|r.get(0))?;
    ensure!(valid, "source binding mismatch; use a distinct generation");
    Ok(())
}

pub(crate) fn verify(db: &Connection, f: &Fact, raw: &[u8]) -> Result<()> {
    let (namespace, schema) = source(f, raw)?;
    matches(db, f, &namespace, &schema)
}

/// A generation is unique within a producer, including across journal resets.
pub(crate) fn bind(tx: &Transaction<'_>, f: &Fact, raw: &[u8]) -> Result<()> {
    let (namespace, schema) = source(f, raw)?;
    let inserted=tx.prepare_cached("INSERT INTO source_bindings VALUES(?,?,?,?) ON CONFLICT(producer,generation) DO NOTHING")?
        .execute(params![f.producer,f.generation,namespace,schema])?;
    if inserted == 0 {
        matches(tx, f, &namespace, &schema)?;
    }
    Ok(())
}
