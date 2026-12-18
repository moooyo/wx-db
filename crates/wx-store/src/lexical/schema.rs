//! Tantivy schema definition, validation, commit metadata payload, and document construction.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tantivy::schema::{
    Field, IndexRecordOption, NumericOptions, Schema, TextFieldIndexing, TextOptions, Type,
};
use tantivy::TantivyDocument;

use super::analyzer::{
    analyze_passage, pair_pre_tokenized, unit_pre_tokenized, ANALYZER_VERSION, MAX_PASSAGES_PER_DOC,
};
use super::Document;

/// Schema version committed into index metadata (v3 adds indexed+fast `kind_mask` for single-pass kind faceting).
pub const SCHEMA_VERSION: u32 = 3;

pub const FIELD_ROOT_KEY: &str = "root_key";
pub const FIELD_SEARCH_VERSION: &str = "search_version";
pub const FIELD_ROOM_ORD: &str = "room_ord";
pub const FIELD_SENDER_ORD: &str = "sender_ord";
pub const FIELD_EVENT_TIME: &str = "event_time";
pub const FIELD_TIMELINE_ORDER: &str = "timeline_order";
pub const FIELD_HAS_IMAGE: &str = "has_image";
pub const FIELD_KIND_MASK: &str = "kind_mask";

/// Supported passage source kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    Body = 0,
    Ocr = 1,
    Forward = 2,
    Voice = 3,
    File = 4,
}

impl SourceKind {
    pub const ALL: [SourceKind; 5] = [
        SourceKind::Body,
        SourceKind::Ocr,
        SourceKind::Forward,
        SourceKind::Voice,
        SourceKind::File,
    ];

    /// Parses a source kind string strictly. Unknown kinds are rejected explicitly.
    pub fn parse(kind: &str) -> Result<Self> {
        match kind {
            "body" => Ok(SourceKind::Body),
            "ocr" => Ok(SourceKind::Ocr),
            "forward" => Ok(SourceKind::Forward),
            "voice" => Ok(SourceKind::Voice),
            "file" => Ok(SourceKind::File),
            other => bail!(
                "unsupported passage kind {other:?}; expected one of: body, ocr, forward, voice, file"
            ),
        }
    }

    pub const fn pair_field_name(self) -> &'static str {
        match self {
            SourceKind::Body => "body_pair",
            SourceKind::Ocr => "ocr_pair",
            SourceKind::Forward => "forward_pair",
            SourceKind::Voice => "voice_pair",
            SourceKind::File => "file_pair",
        }
    }

    pub const fn unit_field_name(self) -> &'static str {
        match self {
            SourceKind::Body => "body_unit",
            SourceKind::Ocr => "ocr_unit",
            SourceKind::Forward => "forward_unit",
            SourceKind::Voice => "voice_unit",
            SourceKind::File => "file_unit",
        }
    }
}

/// Authoritative commit metadata stored inside Tantivy's commit payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommitMeta {
    pub epoch: String,
    pub seq: u64,
    pub schema_version: u32,
    pub analyzer_version: String,
    /// Highest `root_key` ever committed to this index generation, persisted atomically inside
    /// Tantivy's commit payload so pure appends strictly above this watermark can skip per-doc
    /// `delete_term` tombstones without risking duplicates on crash replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_root_key: Option<u64>,
}

impl CommitMeta {
    pub fn with_max_root_key(epoch: String, seq: u64, max_root_key: Option<u64>) -> Self {
        Self {
            epoch,
            seq,
            schema_version: SCHEMA_VERSION,
            analyzer_version: ANALYZER_VERSION.to_string(),
            max_root_key,
        }
    }

    pub fn validate(&self, expected_epoch: &str) -> Result<()> {
        if self.epoch != expected_epoch {
            bail!(
                "lexical index epoch mismatch: index has {:?}, expected {:?}",
                self.epoch,
                expected_epoch
            );
        }
        if self.schema_version != SCHEMA_VERSION {
            bail!(
                "lexical index schema version mismatch: index has {}, expected {}",
                self.schema_version,
                SCHEMA_VERSION
            );
        }
        if self.analyzer_version != ANALYZER_VERSION {
            bail!(
                "lexical index analyzer version mismatch: index has {:?}, expected {:?}",
                self.analyzer_version,
                ANALYZER_VERSION
            );
        }
        Ok(())
    }
}

/// Resolved Tantivy field handles for hot-path indexing and querying.
#[derive(Debug, Clone, Copy)]
pub struct SchemaFields {
    pub root_key: Field,
    pub search_version: Field,
    pub room_ord: Field,
    pub sender_ord: Field,
    pub event_time: Field,
    pub timeline_order: Field,
    pub has_image: Field,
    pub kind_mask: Field,
    pub pair_fields: [Field; 5],
    pub unit_fields: [Field; 5],
}

impl SchemaFields {
    #[inline]
    pub fn pair(self, kind: SourceKind) -> Field {
        self.pair_fields[kind as usize]
    }

    #[inline]
    pub fn unit(self, kind: SourceKind) -> Field {
        self.unit_fields[kind as usize]
    }
}

fn pair_text_options() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_index_option(IndexRecordOption::WithFreqsAndPositions)
            .set_fieldnorms(true),
    )
}

fn unit_text_options() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("raw")
            .set_index_option(IndexRecordOption::Basic)
            .set_fieldnorms(false),
    )
}

/// Builds the canonical V3 lexical schema and returns its resolved field handles.
pub fn build_schema() -> (Schema, SchemaFields) {
    let mut builder = Schema::builder();

    let root_key = builder.add_u64_field(
        FIELD_ROOT_KEY,
        NumericOptions::default().set_indexed().set_fast(),
    );
    let search_version =
        builder.add_u64_field(FIELD_SEARCH_VERSION, NumericOptions::default().set_fast());
    let room_ord = builder.add_u64_field(
        FIELD_ROOM_ORD,
        NumericOptions::default().set_indexed().set_fast(),
    );
    let sender_ord = builder.add_u64_field(
        FIELD_SENDER_ORD,
        NumericOptions::default().set_indexed().set_fast(),
    );
    let event_time = builder.add_i64_field(FIELD_EVENT_TIME, NumericOptions::default().set_fast());
    let timeline_order =
        builder.add_i64_field(FIELD_TIMELINE_ORDER, NumericOptions::default().set_fast());
    let has_image = builder.add_u64_field(FIELD_HAS_IMAGE, NumericOptions::default().set_indexed());
    let kind_mask = builder.add_u64_field(
        FIELD_KIND_MASK,
        NumericOptions::default().set_indexed().set_fast(),
    );

    let mut pair_fields = [root_key; 5];
    let mut unit_fields = [root_key; 5];
    for kind in SourceKind::ALL {
        pair_fields[kind as usize] =
            builder.add_text_field(kind.pair_field_name(), pair_text_options());
        unit_fields[kind as usize] =
            builder.add_text_field(kind.unit_field_name(), unit_text_options());
    }

    let schema = builder.build();
    let fields = SchemaFields {
        root_key,
        search_version,
        room_ord,
        sender_ord,
        event_time,
        timeline_order,
        has_image,
        kind_mask,
        pair_fields,
        unit_fields,
    };
    (schema, fields)
}

/// Validates an opened index schema and extracts field handles.
pub fn validate_schema(schema: &Schema) -> Result<SchemaFields> {
    let check_field =
        |name: &str, expected_type: Type, need_fast: bool, need_indexed: bool| -> Result<Field> {
            let field = schema.get_field(name).with_context(|| {
                format!("missing required field {name:?} in lexical index schema")
            })?;
            let entry = schema.get_field_entry(field);
            let ft = entry.field_type();
            if ft.value_type() != expected_type {
                bail!(
                    "field {name:?} has type {:?}, expected {:?}",
                    ft.value_type(),
                    expected_type
                );
            }
            if need_fast && !ft.is_fast() {
                bail!("field {name:?} must be a fast field");
            }
            if need_indexed && !ft.is_indexed() {
                bail!("field {name:?} must be indexed");
            }
            Ok(field)
        };

    let root_key = check_field(FIELD_ROOT_KEY, Type::U64, true, true)?;
    let search_version = check_field(FIELD_SEARCH_VERSION, Type::U64, true, false)?;
    let room_ord = check_field(FIELD_ROOM_ORD, Type::U64, true, true)?;
    let sender_ord = check_field(FIELD_SENDER_ORD, Type::U64, true, true)?;
    let event_time = check_field(FIELD_EVENT_TIME, Type::I64, true, false)?;
    let timeline_order = check_field(FIELD_TIMELINE_ORDER, Type::I64, true, false)?;
    let has_image = check_field(FIELD_HAS_IMAGE, Type::U64, false, true)?;
    let kind_mask = check_field(FIELD_KIND_MASK, Type::U64, true, true)?;

    let mut pair_fields = [root_key; 5];
    let mut unit_fields = [root_key; 5];
    for kind in SourceKind::ALL {
        pair_fields[kind as usize] = check_field(kind.pair_field_name(), Type::Str, false, true)?;
        unit_fields[kind as usize] = check_field(kind.unit_field_name(), Type::Str, false, true)?;
    }

    Ok(SchemaFields {
        root_key,
        search_version,
        room_ord,
        sender_ord,
        event_time,
        timeline_order,
        has_image,
        kind_mask,
        pair_fields,
        unit_fields,
    })
}

/// Validates and converts a logical root `Document` into a single `TantivyDocument`.
///
/// Each passage is added as an independent field value on `{kind}_pair` so zero-slop phrase
/// queries never cross passage boundaries.
pub fn build_tantivy_document(fields: &SchemaFields, doc: &Document) -> Result<TantivyDocument> {
    if doc.passages.len() > MAX_PASSAGES_PER_DOC {
        bail!(
            "document key={} has {} passages, exceeding budget {}",
            doc.key,
            doc.passages.len(),
            MAX_PASSAGES_PER_DOC
        );
    }

    let mut tdoc = TantivyDocument::default();
    tdoc.add_u64(fields.root_key, doc.key);
    tdoc.add_u64(fields.search_version, doc.version);
    tdoc.add_u64(fields.room_ord, doc.room);
    tdoc.add_u64(fields.sender_ord, doc.sender);
    tdoc.add_i64(fields.event_time, doc.time);
    tdoc.add_i64(fields.timeline_order, doc.order);
    if doc.has_image {
        tdoc.add_u64(fields.has_image, 1);
    }

    let mut units_by_kind: [Vec<String>; 5] = Default::default();
    let mut kind_mask: u64 = 0;

    for passage in &doc.passages {
        let kind = SourceKind::parse(&passage.kind)
            .with_context(|| format!("invalid passage kind in document key={}", doc.key))?;
        let analyzed = analyze_passage(&passage.text)
            .with_context(|| format!("failed to analyze passage in document key={}", doc.key))?;

        let has_pair = !analyzed.pair_tokens.is_empty();
        let has_unit = !analyzed.unit_terms.is_empty();
        if has_pair || has_unit {
            kind_mask |= 1u64 << (kind as u32);
        }

        if has_pair {
            tdoc.add_pre_tokenized_text(
                fields.pair(kind),
                pair_pre_tokenized(analyzed.pair_tokens),
            );
        }
        if has_unit {
            units_by_kind[kind as usize].extend(analyzed.unit_terms);
        }
    }

    tdoc.add_u64(fields.kind_mask, kind_mask);

    for kind in SourceKind::ALL {
        let terms = std::mem::take(&mut units_by_kind[kind as usize]);
        if !terms.is_empty() {
            tdoc.add_pre_tokenized_text(fields.unit(kind), unit_pre_tokenized(terms));
        }
    }

    Ok(tdoc)
}
