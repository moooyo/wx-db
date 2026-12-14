//! Offline push intake. Persist the source, not a particular parser's interpretation.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs::File, io::Read, path::Path};
use wx_db::{journal::Journal, Archive, Fact};

use wx_db::push::MAX_INPUT_BYTES as MAX_XML;
const STREAM: &str = "received_push";

fn input(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_XML as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_XML,
        "expected 1 byte to 1 MiB of push XML"
    );
    Ok(bytes)
}

pub fn inspect(path: &Path) -> Result<()> {
    super::output(wx_db::push::parse(&input(path)?)?)
}

pub fn capture(
    j: &mut Journal,
    path: &Path,
    namespace: &str,
    schema: &str,
    generation: &str,
    record: &str,
) -> Result<()> {
    ensure!(
        !j.capture_policy().is_relation_excluded(STREAM),
        "push capture excluded by policy"
    );
    let text = String::from_utf8(input(path)?).context("push input must be UTF-8")?;
    // The inventory describes this inline source only, never the linked pages.
    let payload = serde_json::to_vec(
        &json!({"xml":text,"resources":{"version":1,"complete":true,"items":[]}}),
    )?;
    ensure!(
        payload.len() <= 4 * 1024 * 1024,
        "encoded push exceeds producer budget"
    );
    let uid = j.observe_source(namespace, schema, generation, STREAM, record, &payload)?;
    super::output(json!({"captured":uid.is_some(),"uid":uid}))
}

pub fn inspect_fact(a: &Archive, uid: &str) -> Result<()> {
    let raw = a.raw(uid)?.context("observation not found")?;
    let fact = Fact::parse(&raw)?;
    ensure!(fact.stream == STREAM, "not a received push");
    let xml = fact
        .payload
        .get("xml")
        .and_then(Value::as_str)
        .context("missing push XML")?;
    ensure!(xml.len() <= MAX_XML, "push exceeds parser budget");
    let result = wx_db::push::parse(xml.as_bytes())?;
    super::output(json!({"uid":uid,"anchor":fact.anchor(),"version":fact.version,"push":result}))
}
