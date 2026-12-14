//! Owner-facing application adapters. Ledger and name failures do not change the archive.
use crate::{
    contacts::{Alias, Names},
    Catalog,
};
use anyhow::Result;

#[cfg(feature = "ledger")]
use crate::{
    ledger::{self, ManualRevision, Observation},
    Archive, Fact,
};
#[cfg(feature = "ledger")]
use anyhow::ensure;
#[cfg(feature = "ledger")]
use std::io::Read;

impl Catalog {
    pub fn name_index(&self) -> Result<Names> {
        Names::build(
            self.names()?
                .into_iter()
                .map(|r| {
                    let readings = if r.name.readings.is_empty() {
                        crate::contacts::readings::infer(&r.name.name, &r.name.kind)
                    } else {
                        r.name.readings
                    };
                    Alias {
                        handle: r.name.handle,
                        kind: r.name.kind,
                        scope: r.name.scope,
                        period: if r.current { "now" } else { "past" }.into(),
                        name: r.name.name,
                        readings,
                    }
                })
                .collect(),
        )
    }
}
#[cfg(feature = "ledger")]
impl Archive {
    pub fn ledger(&self) -> Result<ledger::Report> {
        let mut observations = vec![];
        for hash in self.statements()? {
            let mut bytes = vec![];
            self.object(&hash)?
                .take(64 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 64 * 1024 * 1024, "statement too large");
            use sha2::{Digest, Sha256};
            ensure!(
                hex::encode(Sha256::digest(&bytes)) == hash,
                "damaged statement object"
            );
            observations.extend(ledger::parse_statement(&bytes, &hash)?);
        }
        let mut s = self
            .db
            .prepare("SELECT raw FROM facts WHERE stream='ledger_decision' ORDER BY seq")?;
        let mut rows = s.query([])?;
        while let Some(row) = rows.next()? {
            let f = Fact::parse(row.get_ref(0)?.as_blob()?)?;
            let cmd: ManualRevision = serde_json::from_value(f.payload)?;
            observations.push(Observation::manual_revision(f.uid, cmd.op, cmd.supersedes));
        }
        ledger::reconcile(&observations)
    }
}
