//! Owner-supplied page captures. Explicit publisher and publication keys are
//! assertions, not inferred from URL aliases, arrival order or content hashes.
mod package;
use crate::{
    archive::{anchor, validate_name},
    article::{self, Completeness, Document},
    journal::schema::sha256_hex,
    push, Archive, Fact,
};
use anyhow::{ensure, Context, Result};
pub use package::{ImportedPage, Position};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;

const PRODUCER: &str = "owner-html";
const GENERATION: &str = "offline-1";
const MAX_DOCUMENT_BYTES: u64 = 12 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub publisher: String,
    pub publication: String,
    pub capture: String,
    pub observed_ms: i64,
    pub editorial_order: Option<i64>,
    pub attested_full: bool,
    pub push_uid: Option<String>,
    pub item: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Capture {
    pub uid: String,
    pub article: String,
    pub origin: Origin,
    pub raw_hash: String,
    pub document_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_hash: Option<String>,
    pub completeness: Completeness,
    pub image_count: usize,
}

#[derive(Debug, Serialize)]
pub struct History {
    pub article: String,
    pub captures: Vec<Capture>,
    pub selected: Option<String>,
    pub conflict: bool,
}

#[derive(Debug, Serialize)]
pub struct IllustrationState {
    pub slot: String,
    pub status: &'static str,
    pub hash: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Reading {
    pub document: Document,
    pub illustrations: Vec<IllustrationState>,
    /// All enumerated positions have a unique available binding. This is not
    /// an assertion of authenticity, complete acquisition or independent backup.
    pub resources_available: bool,
}

enum SlotBinding {
    Unbound,
    Unique(String),
    Conflict,
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalImage {
    slot: String,
    role: article::ImageRole,
    alt: Option<String>,
    caption: Option<String>,
    node_id: Option<String>,
    digest: String,
}

#[derive(Debug, PartialEq, Eq)]
struct CanonicalRevision {
    kind: article::DocumentKind,
    inventory_complete: bool,
    title: Option<String>,
    byline: Option<article::Byline>,
    notice: Option<String>,
    nodes: Vec<article::ContentNode>,
    gaps: Vec<article::Gap>,
    images: Vec<CanonicalImage>,
}

fn canonical_revision(
    doc: Document,
    bound_slots: &[(String, String)],
) -> Result<CanonicalRevision> {
    ensure!(
        doc.images.len() == bound_slots.len(),
        "capture image binding count mismatch"
    );
    let mut images = Vec::with_capacity(doc.images.len());
    for (img, (slot, digest)) in doc.images.into_iter().zip(bound_slots) {
        ensure!(img.slot == *slot, "capture illustration slot mismatch");
        // Compare structural position metadata and evidenced image digests
        // (declared or bound) without claiming local image bytes were verified
        // and without depending on volatile fetch URLs.
        images.push(CanonicalImage {
            slot: img.slot,
            role: img.role,
            alt: img.alt,
            caption: img.caption,
            node_id: img.node_id,
            digest: digest.clone(),
        });
    }
    // Exclude parser version and volatile page hints/chrome from editorial equivalence.
    Ok(CanonicalRevision {
        kind: doc.kind,
        inventory_complete: doc.inventory_complete,
        title: doc.title,
        byline: doc.byline,
        notice: doc.notice,
        nodes: doc.nodes,
        gaps: doc.gaps,
        images,
    })
}

fn article_id(account: &str, publisher: &str, publication: &str) -> Result<String> {
    validate_name(publisher)?;
    validate_name(publication)?;
    Ok(anchor(&["article:1", account, publisher, publication]))
}

fn object(hash: &str, slot: &str, bytes: usize) -> Value {
    json!({"slot":slot,"node":"root","role":slot,"representation":slot,"hash":hash,"bytes":bytes})
}

fn capture_fact(a: &Archive, uid: &str) -> Result<(Fact, Capture)> {
    let raw = a.raw(uid)?.context("unknown capture")?;
    let f = Fact::parse(&raw)?;
    ensure!(
        f.stream == "article_capture" && f.producer == PRODUCER && f.generation == GENERATION,
        "not an owner HTML capture"
    );
    let c: Capture = serde_json::from_value(f.payload["capture"].clone())?;
    validate_name(&c.origin.capture)?;
    ensure!(
        c.origin.observed_ms > 0
            && c.origin.editorial_order.is_none_or(|n| n > 0)
            && c.uid == uid
            && c.article == article_id(&f.account, &c.origin.publisher, &c.origin.publication)?
            && anchor(&["page:1", &c.article, &c.origin.capture]) == c.uid
            && f.record == c.article
            && f.observed == c.origin.observed_ms,
        "inconsistent article capture"
    );
    let resources = f.payload["resources"]["items"]
        .as_array()
        .context("missing capture inventory")?;
    ensure!(
        resources.len()
            == c.image_count
                .checked_add(2 + usize::from(c.container_hash.is_some()))
                .context("invalid image count")?
            && resources[0]["slot"] == "html"
            && resources[0]["hash"] == c.raw_hash
            && resources[1]["slot"] == "document"
            && resources[1]["hash"] == c.document_hash,
        "capture does not match its declared originals"
    );
    if let Some(hash) = &c.container_hash {
        crate::model::validate_hash(hash)?;
        let container = &resources[2 + c.image_count];
        ensure!(
            container["slot"] == "mhtml" && container["hash"] == *hash,
            "container declaration mismatch"
        );
    }
    Ok((f, c))
}

impl Archive {
    pub fn capture_html(&mut self, origin: Origin, raw: &[u8]) -> Result<Capture> {
        self.capture_page(origin, raw, None)
    }

    fn capture_page(
        &mut self,
        origin: Origin,
        raw: &[u8],
        mut package: Option<&mut package::Input<'_>>,
    ) -> Result<Capture> {
        let account = self.identity().account.clone();
        let article = article_id(&account, &origin.publisher, &origin.publication)?;
        validate_name(&origin.capture)?;
        ensure!(
            origin.observed_ms > 0 && origin.editorial_order.is_none_or(|n| n > 0),
            "expected positive capture time and editorial order"
        );
        let uid = anchor(&["page:1", &article, &origin.capture]);
        let evidence = match (&origin.push_uid, origin.item) {
            (None, None) => Value::Null,
            (Some(id), Some(index)) => {
                let f = Fact::parse(&self.raw(id)?.context("unknown push")?)?;
                ensure!(f.stream == "received_push", "expected a received push");
                let parsed = push::parse(
                    f.payload["xml"]
                        .as_str()
                        .context("missing push XML")?
                        .as_bytes(),
                )?;
                let item = parsed
                    .candidates
                    .get(index)
                    .context("no such push position")?;
                ensure!(
                    item.status == push::CandidateStatus::Article && item.url.is_some(),
                    "not an unambiguous article position"
                );
                json!({"paths":item.evidence_paths,"url":item.url,"origin":item.origin})
            }
            _ => anyhow::bail!("provide push UID and item together"),
        };
        ensure!(
            !raw.is_empty() && raw.len() <= article::MAX_INPUT_BYTES,
            "empty or oversized HTML"
        );
        let raw_hash = sha256_hex(raw);
        let existing = self
            .db
            .prepare_cached("SELECT 1 FROM facts WHERE uid=?")?
            .exists([&uid])?;
        if existing && package.is_none() {
            let (_, previous) = capture_fact(self, &uid)?;
            ensure!(
                previous.container_hash.is_none()
                    && previous.raw_hash == raw_hash
                    && previous.origin == origin,
                "capture identity already used for different evidence"
            );
            self.put_object(raw)?;
            if self.object(&previous.document_hash).is_err() {
                let encoded = serde_json::to_vec(&article::extract(raw)?)?;
                ensure!(
                    sha256_hex(&encoded) == previous.document_hash,
                    "original representation unavailable with this parser"
                );
                self.put_object(encoded.as_slice())?;
            }
            return Ok(previous);
        }
        let container_hash = package.as_ref().map(|p| sha256_hex(p.raw));
        let doc = article::extract(raw)?;
        let encoded = serde_json::to_vec(&doc)?;
        ensure!(
            encoded.len() as u64 <= MAX_DOCUMENT_BYTES,
            "oversized document representation"
        );
        let document_hash = sha256_hex(&encoded);
        let mut items = vec![
            object(&raw_hash, "html", raw.len()),
            object(&document_hash, "document", encoded.len()),
        ];
        for image in &doc.images {
            items.push(json!({"node":image.node_id.as_deref().unwrap_or("body"),"slot":image.slot,"role":"illustration","representation":"source"}));
        }
        let package_evidence = if let Some(input) = package.as_mut() {
            input.match_images(&doc);
            for (item, position) in items.iter_mut().skip(2).zip(&input.positions) {
                if let Some(idx) = position.part.map(|n| n - 1) {
                    if let Some(hash) = input.originals.get(&idx) {
                        item["hash"] = json!(hash);
                        item["bytes"] = json!(input.parsed.parts[idx].bytes.len());
                    }
                }
            }
            items.push(object(
                container_hash.as_deref().context("missing container")?,
                "mhtml",
                input.raw.len(),
            ));
            Some(
                json!({"profile":"mhtml-1","parts":input.parsed.parts.len(),"positions":input.positions}),
            )
        } else {
            None
        };
        let cap = Capture {
            uid: uid.clone(),
            article: article.clone(),
            origin,
            raw_hash,
            document_hash,
            container_hash,
            completeness: doc.completeness,
            image_count: doc.images.len(),
        };
        let mut payload = json!({"capture":cap,"push_evidence":evidence,"parser":doc.parser_version,"kind":doc.kind,"resources":{"version":1,"complete":doc.inventory_complete,"items":items}});
        if let Some(e) = package_evidence {
            payload["package"] = e;
        }
        if existing {
            let (fact, _) = capture_fact(self, &uid)?;
            ensure!(
                fact.payload == payload,
                "capture identity already used for different evidence"
            );
        } else {
            // One declaration commits the container, both representations and
            // every required occurrence before any newly extracted bytes.
            let last:i64=self.db.query_row("SELECT coalesce(max(version),0) FROM facts WHERE producer=? AND generation=? AND stream='article_capture' AND record=?",params![PRODUCER,GENERATION,article],|r|r.get(0))?;
            let fact = Fact {
                account,
                uid,
                producer: PRODUCER.into(),
                generation: GENERATION.into(),
                stream: "article_capture".into(),
                record: article,
                version: last.checked_add(1).context("capture version overflow")?,
                observed: cap.origin.observed_ms,
                payload,
            };
            self.append(&[serde_json::to_vec(&fact)?])?;
        }
        if let Some(input) = package {
            self.put_object(input.raw)?;
            for idx in input.originals.keys() {
                self.put_object(input.parsed.parts[*idx].bytes.as_slice())?;
            }
        }
        self.put_object(raw)?;
        self.put_object(encoded.as_slice())?;
        Ok(cap)
    }

    /// Never re-fetch or silently reparse a page on reads or restore.
    pub fn read_capture(&self, uid: &str) -> Result<Document> {
        let (fact, cap) = capture_fact(self, uid)?;
        let mut raw = Vec::new();
        self.object(&cap.document_hash)?
            .take(MAX_DOCUMENT_BYTES + 1)
            .read_to_end(&mut raw)?;
        ensure!(
            raw.len() as u64 <= MAX_DOCUMENT_BYTES && sha256_hex(&raw) == cap.document_hash,
            "damaged document representation"
        );
        let doc: Document = serde_json::from_slice(&raw)?;
        ensure!(
            doc.parser_version == fact.payload["parser"]
                && doc.images.len() == cap.image_count
                && doc.completeness == cap.completeness
                && fact.payload["resources"]["complete"] == doc.inventory_complete
                && doc
                    .images
                    .iter()
                    .enumerate()
                    .all(
                        |(i, item)| fact.payload["resources"]["items"][i + 2]["slot"] == item.slot
                    ),
            "capture representation mismatch"
        );
        Ok(doc)
    }

    /// A decoder never resolves a missing illustration by going online.
    pub fn reading(&self, uid: &str) -> Result<Reading> {
        let document = self.read_capture(uid)?;
        let (fact, cap) = capture_fact(self, uid)?;
        let mut resources_available = fact.payload["resources"]["complete"] == true
            && self.object(&cap.raw_hash).is_ok()
            && cap
                .container_hash
                .as_deref()
                .is_none_or(|h| self.object(h).is_ok());
        let mut illustrations = Vec::with_capacity(document.images.len());
        for image in &document.images {
            let state = self.illustration_state(uid, &image.slot)?;
            resources_available &= state.status == "available";
            illustrations.push(state);
        }
        Ok(Reading {
            document,
            illustrations,
            resources_available,
        })
    }

    fn slot_binding(&self, uid: &str, slot: &str) -> Result<SlotBinding> {
        // A direct package declaration and a late manual claim have equal
        // standing. A disagreement must hide both rather than favoring one.
        let mut stmt = self.db.prepare_cached(
            "SELECT b.digest FROM resource_bindings e JOIN blob_identities b USING(blob_id)
             WHERE e.owner_uid=?1 AND e.slot=?2
             UNION SELECT b.digest FROM facts f JOIN resource_declarations d ON d.owner_seq=f.seq
             JOIN blob_identities b ON b.blob_id=d.expected_blob WHERE f.uid=?1 AND d.slot=?2 LIMIT 2",
        )?;
        let mut rows = stmt.query(params![uid, slot])?;
        let first = rows
            .next()?
            .map(|r| r.get::<_, Vec<u8>>(0))
            .transpose()?
            .map(hex::encode);
        if rows.next()?.is_some() {
            Ok(SlotBinding::Conflict)
        } else {
            Ok(match first {
                None => SlotBinding::Unbound,
                Some(h) => SlotBinding::Unique(h),
            })
        }
    }

    fn illustration_state(&self, uid: &str, slot: &str) -> Result<IllustrationState> {
        let (status, hash) = match self.slot_binding(uid, slot)? {
            SlotBinding::Conflict => ("conflict", None),
            SlotBinding::Unbound => ("unbound", None),
            SlotBinding::Unique(h) => {
                let status = if self.object(&h).is_ok() {
                    "available"
                } else {
                    "unavailable"
                };
                (status, Some(h))
            }
        };
        Ok(IllustrationState {
            slot: slot.to_owned(),
            status,
            hash,
        })
    }

    /// An explicit owner assertion ties a supplied original to one occurrence.
    /// Never substitute another position, even if the source URLs are equal.
    pub fn bind_illustration(
        &mut self,
        capture: &str,
        slot: &str,
        observed_ms: i64,
        bytes: &[u8],
    ) -> Result<String> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_IMAGE_BYTES,
            "empty or oversized illustration"
        );
        let doc = self.read_capture(capture)?;
        ensure!(
            doc.images.iter().any(|i| i.slot == slot),
            "unknown illustration position"
        );
        // Decode under explicit resource limits before a position can be closed.
        // The original bytes, not a re-encoding, are published after validation.
        decode_image(bytes)?;
        let hash = sha256_hex(bytes);
        ensure!(observed_ms > 0, "expected positive evidence time");
        let uid = anchor(&[
            "illustration:1",
            capture,
            slot,
            &hash,
            &observed_ms.to_string(),
        ]);
        let fact = Fact {
            uid: uid.clone(),
            account: self.identity().account.clone(),
            producer: PRODUCER.into(),
            generation: GENERATION.into(),
            stream: "resource_binding".into(),
            record: uid,
            version: 1,
            observed: observed_ms,
            payload: json!({"owner":capture,"slot":slot,"hash":hash}),
        };
        self.append(&[serde_json::to_vec(&fact)?])?;
        self.put_object(bytes)?;
        Ok(hash)
    }

    pub fn article_history(&self, publisher: &str, publication: &str) -> Result<History> {
        let article = article_id(&self.identity().account, publisher, publication)?;
        let mut stmt=self.db.prepare("SELECT uid FROM facts WHERE producer=? AND generation=? AND stream='article_capture' AND record=? LIMIT 4097")?;
        let mut rows = stmt.query(params![PRODUCER, GENERATION, article])?;
        let mut captures = vec![];
        while let Some(row) = rows.next()? {
            ensure!(captures.len() < 4096, "history exceeds 4096 captures");
            let (_, capture) = capture_fact(self, row.get_ref(0)?.as_str()?)?;
            captures.push(capture);
        }
        captures.sort_by(|a, b| {
            (a.origin.editorial_order, &a.uid).cmp(&(b.origin.editorial_order, &b.uid))
        });
        let highest_order = captures
            .iter()
            .filter_map(|c| {
                (c.completeness == Completeness::Extracted && c.origin.attested_full)
                    .then_some(c.origin.editorial_order)
                    .flatten()
            })
            .max();
        let (selected, conflict) = match highest_order {
            None => (None, false),
            Some(order) => {
                let top: Vec<&Capture> = captures
                    .iter()
                    .filter(|c| {
                        c.completeness == Completeness::Extracted
                            && c.origin.attested_full
                            && c.origin.editorial_order == Some(order)
                    })
                    .collect();
                self.resolve_order_group(&top)?
            }
        };
        Ok(History {
            article,
            captures,
            selected,
            conflict,
        })
    }

    fn bound_image_slots(
        &self,
        cap: &Capture,
        doc: Option<&Document>,
    ) -> Result<Option<Vec<(String, String)>>> {
        let mut bound_slots = Vec::with_capacity(cap.image_count);
        if let Some(doc) = doc {
            for img in &doc.images {
                let SlotBinding::Unique(digest) = self.slot_binding(&cap.uid, &img.slot)? else {
                    return Ok(None);
                };
                bound_slots.push((img.slot.clone(), digest));
            }
        } else {
            let (fact, _) = capture_fact(self, &cap.uid)?;
            let items = fact.payload["resources"]["items"]
                .as_array()
                .context("missing capture inventory")?;
            for item in &items[2..2 + cap.image_count] {
                let slot = item["slot"].as_str().context("missing illustration slot")?;
                let SlotBinding::Unique(digest) = self.slot_binding(&cap.uid, slot)? else {
                    return Ok(None);
                };
                bound_slots.push((slot.to_owned(), digest));
            }
        }
        Ok(Some(bound_slots))
    }

    fn resolve_order_group(&self, top: &[&Capture]) -> Result<(Option<String>, bool)> {
        let Some(&single) = top.first() else {
            return Ok((None, false));
        };
        if top.len() == 1 {
            // Do not silently demote a known newer revision when its bytes disappear.
            let available =
                self.object(&single.raw_hash).is_ok() && self.object(&single.document_hash).is_ok();
            return Ok((available.then(|| single.uid.clone()), false));
        }

        // Same editorial order with multiple captures: compare canonical body
        // structure and every required illustration's evidenced digest instead
        // of raw container or page-chrome hashes. Unknown or conflicting slots
        // never merge and resources are never spliced across captures.
        let mut expected_slots: Option<Vec<(String, String)>> = None;
        let mut expected_revision: Option<CanonicalRevision> = None;
        let mut unverifiable = false;
        for &cap in top {
            let doc = if self.object(&cap.document_hash).is_ok() {
                Some(self.read_capture(&cap.uid)?)
            } else {
                unverifiable = true;
                None
            };
            let Some(bound_slots) = self.bound_image_slots(cap, doc.as_ref())? else {
                return Ok((None, true));
            };
            match &expected_slots {
                None => expected_slots = Some(bound_slots.clone()),
                Some(prev) if prev != &bound_slots => return Ok((None, true)),
                Some(_) => {}
            }
            if let Some(doc) = doc {
                let revision = canonical_revision(doc, &bound_slots)?;
                match &expected_revision {
                    None => expected_revision = Some(revision),
                    Some(prev) if prev != &revision => return Ok((None, true)),
                    Some(_) => {}
                }
            }
        }
        if unverifiable {
            return Ok((None, false));
        }
        let selected = top
            .iter()
            .rev()
            .find(|c| self.object(&c.raw_hash).is_ok() && self.object(&c.document_hash).is_ok())
            .map(|c| c.uid.clone());
        Ok((selected, false))
    }
}

fn decode_image(bytes: &[u8]) -> Result<&'static str> {
    let mut image = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    image.limits(limits);
    let mime = match image.format() {
        Some(image::ImageFormat::Png) => "image/png",
        Some(image::ImageFormat::Jpeg) => "image/jpeg",
        Some(image::ImageFormat::WebP) => "image/webp",
        _ => anyhow::bail!("unsupported illustration format"),
    };
    image
        .decode()
        .context("invalid, oversized or unsupported illustration")?;
    Ok(mime)
}

impl crate::archive::ArchiveReader {
    pub fn article_index(&self) -> Result<crate::article_search::ArticleSearch> {
        crate::article_search::ArticleSearch::open(&self.0)
    }

    /// The browser receives text and position metadata, not source link targets.
    pub fn article_read(&self, uid: &str) -> Result<Value> {
        let (_, cap) = capture_fact(&self.0, uid)?;
        let mut reading = self.0.reading(uid)?;
        let history = self
            .0
            .article_history(&cap.origin.publisher, &cap.origin.publication)?;
        reading.document.hints = Default::default();
        for node in &mut reading.document.nodes {
            node.links.clear()
        }
        for image in &mut reading.document.images {
            image.url = None;
            image.source = None;
            image.alternates.clear();
        }
        let mut view = serde_json::to_value(reading)?;
        view["history"] = serde_json::to_value(history)?;
        Ok(view)
    }

    /// Never treat a content address as permission to read an arbitrary object.
    pub fn article_image(
        &self,
        uid: &str,
        slot: &str,
        hash: &str,
    ) -> Result<(&'static str, Vec<u8>)> {
        let doc = self.0.read_capture(uid)?;
        ensure!(
            doc.images.iter().any(|i| i.slot == slot),
            "unknown illustration position"
        );
        let state = self.0.illustration_state(uid, slot)?;
        ensure!(
            state.status == "available" && state.hash.as_deref() == Some(hash),
            "unavailable illustration"
        );
        let mut data = Vec::new();
        self.object(hash)?
            .take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        ensure!(
            data.len() <= MAX_IMAGE_BYTES && sha256_hex(&data) == hash,
            "damaged illustration"
        );
        Ok((decode_image(&data)?, data))
    }
}
