//! Independent V2 contact name search and full-reading typo picker.
//!
//! Indexes catalog name assertions into a dedicated, replaceable in-memory Tantivy
//! index with separate literal and phonetic candidate lanes, strict single-path
//! alignment verification, scope/authorization enforcement, and deterministic ranking.

mod fold;
pub mod readings;
mod verify;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::Column;
use tantivy::query::{BooleanQuery, FuzzyTermQuery, Occur, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Schema, FAST, STORED, STRING};
use tantivy::{
    DocId, Index, IndexReader, ReloadPolicy, Score, SegmentOrdinal, SegmentReader, TantivyDocument,
    Term,
};

use fold::{
    adjacent_pairs, collect_path_pairs, compile_reading_paths, normalize_literal,
    parse_phonetic_query, parse_suggest_query, segment_name_units,
};
use verify::{
    alias_permitted, resolve_permitted_label, subject_type_for_kind, verify_exact, verify_suggest,
    CompiledAlias, VerifiedExact, VerifiedSuggest,
};

/// Explicit upper bound on collected Tantivy candidate assertions per lane.
/// High enough to avoid premature top-K truncation on large indexes while bounding
/// pathological worst-case work.
const MAX_CANDIDATE_ASSERTIONS: usize = 250_000;

/// Single-threaded in-memory Tantivy writer budget (bytes).
const IN_RAM_WRITER_BUDGET_BYTES: usize = 15_000_000;

/// One catalog name assertion with optional caller-supplied aligned readings.
///
/// Empty `readings` is permitted and yields a literal-only searchable assertion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    pub handle: String,
    pub kind: String,
    pub scope: String,
    pub period: String,
    pub name: String,
    pub readings: Vec<String>,
}

/// Scope, subject kind, history policy, and exclusion options for contact lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Options {
    pub scope: String,
    pub kind: String,
    pub past: bool,
    pub exclude: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            scope: "global".to_string(),
            kind: "person".to_string(),
            past: true,
            exclude: Vec::new(),
        }
    }
}

/// Ranked contact match with permitted display label and match provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Match {
    /// Stable typed subject handle.
    pub handle: String,
    /// Permitted display label within the requested scope/kind/policy.
    pub label: String,
    /// Period of `label` (`"now"` or `"past"`), distinguishing historic-only labels.
    pub label_period: String,
    /// Original alias text that satisfied the query.
    pub matched_name: String,
    /// Name assertion kind (`"remark"`, `"nick"`, `"member"`, `"group"`, ...).
    pub kind: String,
    /// Scope of the matched assertion (`"global"` or room identifier).
    pub scope: String,
    /// Validity period of the matched assertion (`"now"` or `"past"`).
    pub period: String,
    /// Match provenance (`"literal_exact"`, `"literal_substring"`, `"phonetic_full"`,
    /// `"phonetic_mixed"`, `"phonetic_initials"`, or `"reading_typo"`).
    pub reason: String,
    /// Matched aligned reading when phonetic or typo matching produced the hit.
    pub matched_reading: Option<String>,
    /// Inclusive-exclusive UTF-8 byte spans `(start, end)` highlighted in `matched_name`.
    pub spans: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
struct NameFields {
    alias_id: Field,
    handle: Field,
    scope: Field,
    subject_type: Field,
    kind: Field,
    period: Field,
    lit_char: Field,
    lit_exact: Field,
    lit_pair: Field,
    phon_pair: Field,
    full_reading: Field,
    initials: Field,
}

/// Replaceable in-memory Tantivy contact name index.
pub struct Names {
    _index: Index,
    reader: IndexReader,
    fields: NameFields,
    aliases: Vec<CompiledAlias>,
    by_handle: HashMap<String, Vec<usize>>,
}

impl Names {
    /// Build a fresh in-memory Tantivy name index from the supplied catalog assertions.
    pub fn build(aliases: Vec<Alias>) -> Result<Self> {
        let mut schema_builder = Schema::builder();
        let fields = NameFields {
            alias_id: schema_builder.add_u64_field("alias_id", FAST | STORED),
            handle: schema_builder.add_text_field("handle", STRING),
            scope: schema_builder.add_text_field("scope", STRING),
            subject_type: schema_builder.add_text_field("subject_type", STRING),
            kind: schema_builder.add_text_field("kind", STRING),
            period: schema_builder.add_text_field("period", STRING),
            lit_char: schema_builder.add_text_field("lit_char", STRING),
            lit_exact: schema_builder.add_text_field("lit_exact", STRING),
            lit_pair: schema_builder.add_text_field("lit_pair", STRING),
            phon_pair: schema_builder.add_text_field("phon_pair", STRING),
            full_reading: schema_builder.add_text_field("full_reading", STRING),
            initials: schema_builder.add_text_field("initials", STRING),
        };
        let schema = schema_builder.build();
        let index = Index::create_in_ram(schema);
        let mut writer =
            index.writer_with_num_threads::<TantivyDocument>(1, IN_RAM_WRITER_BUDGET_BYTES)?;

        let mut compiled_aliases = Vec::with_capacity(aliases.len());
        let mut by_handle: HashMap<String, Vec<usize>> = HashMap::new();

        for (alias_id, alias) in aliases.into_iter().enumerate() {
            let subject_type = subject_type_for_kind(&alias.kind).to_string();
            let lit_chars = normalize_literal(&alias.name);
            let units = segment_name_units(&alias.name);
            let paths = compile_reading_paths(&units, &alias.readings);

            let mut doc = TantivyDocument::new();
            doc.add_u64(fields.alias_id, alias_id as u64);
            doc.add_text(fields.handle, &alias.handle);
            doc.add_text(fields.scope, &alias.scope);
            doc.add_text(fields.subject_type, &subject_type);
            doc.add_text(fields.kind, &alias.kind);
            doc.add_text(fields.period, &alias.period);

            let plain_lit: Vec<char> = lit_chars.iter().map(|&(c, _, _)| c).collect();
            if !plain_lit.is_empty() {
                let exact_str: String = plain_lit.iter().collect();
                doc.add_text(fields.lit_exact, &exact_str);

                let unique_chars: BTreeSet<char> = plain_lit.iter().copied().collect();
                let mut ch_buf = [0u8; 4];
                for ch in unique_chars {
                    doc.add_text(fields.lit_char, ch.encode_utf8(&mut ch_buf));
                }

                for pair in adjacent_pairs(&plain_lit) {
                    doc.add_text(fields.lit_pair, &pair);
                }
            }

            let mut phon_pairs = BTreeSet::new();
            let mut full_readings = BTreeSet::new();
            let mut initial_keys = BTreeSet::new();

            for path in &paths {
                collect_path_pairs(path, &mut phon_pairs);
                if let Some(ref key) = path.full_reading_key {
                    full_readings.insert(key.clone());
                }
                let mut init_str = String::new();
                for unit in &path.units {
                    if let Some(&first) = unit
                        .syllable_chars
                        .first()
                        .or_else(|| unit.phon_chars.first())
                    {
                        init_str.push(first);
                    }
                }
                if init_str.chars().count() >= 2 {
                    initial_keys.insert(init_str);
                }
            }

            for pair in phon_pairs {
                doc.add_text(fields.phon_pair, &pair);
            }
            for full in full_readings {
                doc.add_text(fields.full_reading, &full);
            }
            for init in initial_keys {
                doc.add_text(fields.initials, &init);
            }

            writer.add_document(doc)?;

            by_handle
                .entry(alias.handle.clone())
                .or_default()
                .push(alias_id);
            compiled_aliases.push(CompiledAlias {
                alias_id,
                alias,
                subject_type,
                lit_chars,
                paths,
            });
        }

        writer.commit()?;

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            _index: index,
            reader,
            fields,
            aliases: compiled_aliases,
            by_handle,
        })
    }

    /// Run exact literal and aligned phonetic contact search under `options`.
    pub fn search(&self, text: &str, options: &Options) -> Result<Vec<Match>> {
        if text.trim().is_empty() || self.aliases.is_empty() {
            return Ok(Vec::new());
        }

        let q_lit: Vec<char> = normalize_literal(text).into_iter().map(|t| t.0).collect();
        let q_phon = parse_phonetic_query(text);

        if q_lit.is_empty() && q_phon.is_none() {
            return Ok(Vec::new());
        }

        let searcher = self.reader.searcher();
        let mut candidate_ids = BTreeSet::new();

        // Lane 1: literal candidates.
        if q_lit.len() == 1 {
            let mut ch_buf = [0u8; 4];
            let term =
                Term::from_field_text(self.fields.lit_char, q_lit[0].encode_utf8(&mut ch_buf));
            let query = self.scoped_query(options, vec![term]);
            for id in searcher.search(&query, &AliasIdCollector::new(MAX_CANDIDATE_ASSERTIONS))? {
                candidate_ids.insert(id);
            }
        } else if q_lit.len() >= 2 {
            let pairs = adjacent_pairs(&q_lit);
            if let Some(selected) =
                self.select_rarest_pairs(&searcher, self.fields.lit_pair, &pairs)?
            {
                let query = self.scoped_query(options, selected);
                for id in
                    searcher.search(&query, &AliasIdCollector::new(MAX_CANDIDATE_ASSERTIONS))?
                {
                    candidate_ids.insert(id);
                }
            }
        }

        // Lane 2: phonetic candidates (only for >= 2-char phonetic queries).
        if let Some(ref pq) = q_phon {
            let pairs = adjacent_pairs(&pq.chars);
            if pairs.is_empty() {
                // Defensive complete eligible fallback if no necessary pair exists.
                let query = self.scoped_query(options, Vec::new());
                for id in
                    searcher.search(&query, &AliasIdCollector::new(MAX_CANDIDATE_ASSERTIONS))?
                {
                    candidate_ids.insert(id);
                }
            } else if let Some(selected) =
                self.select_rarest_pairs(&searcher, self.fields.phon_pair, &pairs)?
            {
                let query = self.scoped_query(options, selected);
                for id in
                    searcher.search(&query, &AliasIdCollector::new(MAX_CANDIDATE_ASSERTIONS))?
                {
                    candidate_ids.insert(id);
                }
            }
        }

        // Exact verification and per-handle alias collapse.
        let mut best_by_handle: BTreeMap<String, VerifiedExact> = BTreeMap::new();
        for alias_id in candidate_ids {
            let Some(compiled) = self.aliases.get(alias_id) else {
                continue;
            };
            if !alias_permitted(compiled, options) {
                continue;
            }
            if let Some(hit) = verify_exact(compiled, &q_lit, q_phon.as_ref()) {
                let handle = compiled.alias.handle.clone();
                let replace = match best_by_handle.get(&handle) {
                    None => true,
                    Some(prev) => hit.rank < prev.rank,
                };
                if replace {
                    best_by_handle.insert(handle, hit);
                }
            }
        }

        let mut winners: Vec<VerifiedExact> = best_by_handle.into_values().collect();
        winners.sort_by(|a, b| a.rank.cmp(&b.rank));

        let mut results = Vec::with_capacity(winners.len());
        for hit in winners {
            let compiled = &self.aliases[hit.alias_id];
            let (label, label_period) =
                self.display_label(&compiled.alias.handle, options, compiled);
            results.push(Match {
                handle: compiled.alias.handle.clone(),
                label,
                label_period,
                matched_name: compiled.alias.name.clone(),
                kind: compiled.alias.kind.clone(),
                scope: compiled.alias.scope.clone(),
                period: compiled.alias.period.clone(),
                reason: hit.reason.to_string(),
                matched_reading: hit.matched_reading,
                spans: hit.spans,
            });
        }

        Ok(results)
    }

    /// Explicit full-reading typo picker (`suggest-v1`).
    ///
    /// Runs exact search first and returns empty if any permitted exact match exists.
    /// Otherwise accepts only a compact 5..=32 ASCII-letter full-spelling attempt
    /// (with no explicit boundaries) and searches untokenized complete readings with
    /// edit distance 1 (allowing adjacent transpositions), verified on a single path.
    pub fn suggest(&self, text: &str, options: &Options) -> Result<Vec<Match>> {
        if self.aliases.is_empty() {
            return Ok(Vec::new());
        }

        // Suppress typo suggestions when any permitted subject already has an exact
        // literal, full-reading, or pure-initials match. Mixed full+initial matches
        // (such as `laozhangshif` matching `lao zhang shi` + initial `f` of `fu`)
        // do not suppress the explicit full-reading typo picker.
        let has_exact_suppressor = self
            .search(text, options)?
            .iter()
            .any(|m| m.reason != "phonetic_mixed");
        if has_exact_suppressor {
            return Ok(Vec::new());
        }

        let Some(q_suggest) = parse_suggest_query(text) else {
            return Ok(Vec::new());
        };

        let searcher = self.reader.searcher();
        let fuzzy_term = Term::from_field_text(self.fields.full_reading, &q_suggest);
        let fuzzy_query = FuzzyTermQuery::new(fuzzy_term, 1, true);

        let mut clauses = self.scope_clauses(options);
        clauses.push((Occur::Must, Box::new(fuzzy_query)));
        let query = BooleanQuery::new(clauses);

        let candidate_ids =
            searcher.search(&query, &AliasIdCollector::new(MAX_CANDIDATE_ASSERTIONS))?;

        let mut best_by_handle: BTreeMap<String, VerifiedSuggest> = BTreeMap::new();
        for alias_id in candidate_ids {
            let Some(compiled) = self.aliases.get(alias_id) else {
                continue;
            };
            if !alias_permitted(compiled, options) {
                continue;
            }
            if let Some(hit) = verify_suggest(compiled, &q_suggest) {
                let handle = compiled.alias.handle.clone();
                let replace = match best_by_handle.get(&handle) {
                    None => true,
                    Some(prev) => hit.rank < prev.rank,
                };
                if replace {
                    best_by_handle.insert(handle, hit);
                }
            }
        }

        let mut winners: Vec<VerifiedSuggest> = best_by_handle.into_values().collect();
        winners.sort_by(|a, b| a.rank.cmp(&b.rank));

        let mut results = Vec::with_capacity(winners.len());
        for hit in winners {
            let compiled = &self.aliases[hit.alias_id];
            let (label, label_period) =
                self.display_label(&compiled.alias.handle, options, compiled);
            results.push(Match {
                handle: compiled.alias.handle.clone(),
                label,
                label_period,
                matched_name: compiled.alias.name.clone(),
                kind: compiled.alias.kind.clone(),
                scope: compiled.alias.scope.clone(),
                period: compiled.alias.period.clone(),
                reason: "reading_typo".to_string(),
                matched_reading: Some(hit.matched_reading),
                spans: vec![(0, compiled.alias.name.len())],
            });
        }

        Ok(results)
    }

    fn display_label(
        &self,
        handle: &str,
        options: &Options,
        fallback: &CompiledAlias,
    ) -> (String, String) {
        if let Some(ids) = self.by_handle.get(handle) {
            if let Some(resolved) = resolve_permitted_label(&self.aliases, ids, options) {
                return resolved;
            }
        }
        (fallback.alias.name.clone(), fallback.alias.period.clone())
    }

    fn scope_clauses(&self, options: &Options) -> Vec<(Occur, Box<dyn Query>)> {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            Vec::with_capacity(3 + options.exclude.len());

        let scope_term = Term::from_field_text(self.fields.scope, &options.scope);
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(scope_term, IndexRecordOption::Basic)),
        ));

        let kind_term = match options.kind.as_str() {
            "person" | "group" | "member" => {
                Term::from_field_text(self.fields.subject_type, &options.kind)
            }
            _ => Term::from_field_text(self.fields.kind, &options.kind),
        };
        clauses.push((
            Occur::Must,
            Box::new(TermQuery::new(kind_term, IndexRecordOption::Basic)),
        ));

        if !options.past {
            let now_term = Term::from_field_text(self.fields.period, "now");
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(now_term, IndexRecordOption::Basic)),
            ));
        }

        for excluded in &options.exclude {
            let handle_term = Term::from_field_text(self.fields.handle, excluded);
            clauses.push((
                Occur::MustNot,
                Box::new(TermQuery::new(handle_term, IndexRecordOption::Basic)),
            ));
        }

        clauses
    }

    fn scoped_query(&self, options: &Options, extra_must: Vec<Term>) -> BooleanQuery {
        let mut clauses = self.scope_clauses(options);
        for term in extra_must {
            clauses.push((
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
            ));
        }
        BooleanQuery::new(clauses)
    }

    /// Choose up to two lowest-document-frequency necessary pair terms.
    /// Returns `Ok(None)` immediately if any necessary pair has zero documents.
    fn select_rarest_pairs(
        &self,
        searcher: &tantivy::Searcher,
        field: Field,
        pairs: &[String],
    ) -> Result<Option<Vec<Term>>> {
        let mut ranked: Vec<(u64, Term)> = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let term = Term::from_field_text(field, pair);
            let df = searcher.doc_freq(&term)?;
            if df == 0 {
                return Ok(None);
            }
            ranked.push((df, term));
        }
        ranked.sort_by_key(|(df, _)| *df);
        let chosen = ranked.into_iter().take(2).map(|(_, t)| t).collect();
        Ok(Some(chosen))
    }
}

/// Fast-field collector that retrieves `alias_id` values up to an explicit cap without
/// loading stored documents or applying a small top-K before verification.
struct AliasIdCollector {
    limit: usize,
}

impl AliasIdCollector {
    fn new(limit: usize) -> Self {
        Self { limit }
    }
}

struct AliasIdSegmentCollector {
    column: Column<u64>,
    ids: Vec<usize>,
    limit: usize,
}

impl Collector for AliasIdCollector {
    type Fruit = Vec<usize>;
    type Child = AliasIdSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let column = segment.fast_fields().u64("alias_id")?;
        Ok(AliasIdSegmentCollector {
            column,
            ids: Vec::new(),
            limit: self.limit,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut merged = Vec::new();
        for fruit in segment_fruits {
            if merged.len() >= self.limit {
                break;
            }
            let remaining = self.limit - merged.len();
            merged.extend(fruit.into_iter().take(remaining));
        }
        Ok(merged)
    }
}

impl SegmentCollector for AliasIdSegmentCollector {
    type Fruit = Vec<usize>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if self.ids.len() >= self.limit {
            return;
        }
        if let Some(id) = self.column.first(doc) {
            self.ids.push(id as usize);
        }
    }

    fn harvest(self) -> Self::Fruit {
        self.ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value as JsonValue;

    const CONTACT_FIXTURE_JSON: &str = include_str!("../docs/contact-search-fixtures.json");
    const FUZZY_FIXTURE_JSON: &str = include_str!("../docs/fuzzy-search-fixtures.json");

    fn parse_fixture_aliases(doc: &JsonValue) -> Vec<Alias> {
        doc["names"]
            .as_array()
            .expect("fixture names array")
            .iter()
            .map(|row| {
                let arr = row.as_array().expect("name row");
                Alias {
                    handle: arr[0].as_str().unwrap().to_string(),
                    kind: arr[1].as_str().unwrap().to_string(),
                    scope: arr[2].as_str().unwrap().to_string(),
                    period: arr[3].as_str().unwrap().to_string(),
                    name: arr[4].as_str().unwrap().to_string(),
                    readings: arr[5]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_string())
                        .collect(),
                }
            })
            .collect()
    }

    fn parse_fixture_options(defaults: &JsonValue, overrides: &JsonValue) -> Options {
        let mut opt = Options {
            scope: defaults["scope"].as_str().unwrap().to_string(),
            kind: defaults["kind"].as_str().unwrap().to_string(),
            past: defaults["past"].as_bool().unwrap(),
            exclude: defaults["exclude"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect(),
        };
        if let Some(obj) = overrides.as_object() {
            if let Some(v) = obj.get("scope").and_then(|v| v.as_str()) {
                opt.scope = v.to_string();
            }
            if let Some(v) = obj.get("kind").and_then(|v| v.as_str()) {
                opt.kind = v.to_string();
            }
            if let Some(v) = obj.get("past").and_then(|v| v.as_bool()) {
                opt.past = v;
            }
            if let Some(arr) = obj.get("exclude").and_then(|v| v.as_array()) {
                opt.exclude = arr
                    .iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect();
            }
        }
        opt
    }

    /// Independent exhaustive oracle scanning every alias without Tantivy candidate pruning.
    fn exhaustive_exact_search(names: &Names, text: &str, options: &Options) -> Vec<Match> {
        if text.trim().is_empty() {
            return Vec::new();
        }
        let q_lit: Vec<char> = normalize_literal(text).into_iter().map(|t| t.0).collect();
        let q_phon = parse_phonetic_query(text);

        let mut best_by_handle: BTreeMap<String, VerifiedExact> = BTreeMap::new();
        for compiled in &names.aliases {
            if !alias_permitted(compiled, options) {
                continue;
            }
            if let Some(hit) = verify_exact(compiled, &q_lit, q_phon.as_ref()) {
                let handle = compiled.alias.handle.clone();
                let replace = match best_by_handle.get(&handle) {
                    None => true,
                    Some(prev) => hit.rank < prev.rank,
                };
                if replace {
                    best_by_handle.insert(handle, hit);
                }
            }
        }

        let mut winners: Vec<VerifiedExact> = best_by_handle.into_values().collect();
        winners.sort_by(|a, b| a.rank.cmp(&b.rank));
        winners
            .into_iter()
            .map(|hit| {
                let compiled = &names.aliases[hit.alias_id];
                let (label, label_period) =
                    names.display_label(&compiled.alias.handle, options, compiled);
                Match {
                    handle: compiled.alias.handle.clone(),
                    label,
                    label_period,
                    matched_name: compiled.alias.name.clone(),
                    kind: compiled.alias.kind.clone(),
                    scope: compiled.alias.scope.clone(),
                    period: compiled.alias.period.clone(),
                    reason: hit.reason.to_string(),
                    matched_reading: hit.matched_reading,
                    spans: hit.spans,
                }
            })
            .collect()
    }

    /// Independent exhaustive oracle for full-reading OSA-1 typo suggestions.
    fn exhaustive_suggest(names: &Names, text: &str, options: &Options) -> Vec<Match> {
        if exhaustive_exact_search(names, text, options)
            .iter()
            .any(|m| m.reason != "phonetic_mixed")
        {
            return Vec::new();
        }
        let Some(q_suggest) = parse_suggest_query(text) else {
            return Vec::new();
        };
        let mut best_by_handle: BTreeMap<String, VerifiedSuggest> = BTreeMap::new();
        for compiled in &names.aliases {
            if !alias_permitted(compiled, options) {
                continue;
            }
            if let Some(hit) = verify_suggest(compiled, &q_suggest) {
                let handle = compiled.alias.handle.clone();
                let replace = match best_by_handle.get(&handle) {
                    None => true,
                    Some(prev) => hit.rank < prev.rank,
                };
                if replace {
                    best_by_handle.insert(handle, hit);
                }
            }
        }
        let mut winners: Vec<VerifiedSuggest> = best_by_handle.into_values().collect();
        winners.sort_by(|a, b| a.rank.cmp(&b.rank));
        winners
            .into_iter()
            .map(|hit| {
                let compiled = &names.aliases[hit.alias_id];
                let (label, label_period) =
                    names.display_label(&compiled.alias.handle, options, compiled);
                Match {
                    handle: compiled.alias.handle.clone(),
                    label,
                    label_period,
                    matched_name: compiled.alias.name.clone(),
                    kind: compiled.alias.kind.clone(),
                    scope: compiled.alias.scope.clone(),
                    period: compiled.alias.period.clone(),
                    reason: "reading_typo".to_string(),
                    matched_reading: Some(hit.matched_reading),
                    spans: vec![(0, compiled.alias.name.len())],
                }
            })
            .collect()
    }

    #[test]
    fn options_default_contract() {
        let opt = Options::default();
        assert_eq!(opt.scope, "global");
        assert_eq!(opt.kind, "person");
        assert!(opt.past);
        assert!(opt.exclude.is_empty());
    }

    #[test]
    fn contact_search_fixture_all_51_cases_and_differential_oracle() {
        let doc: JsonValue = serde_json::from_str(CONTACT_FIXTURE_JSON).unwrap();
        let aliases = parse_fixture_aliases(&doc);
        assert_eq!(aliases.len(), 30);

        let names = Names::build(aliases).unwrap();
        let defaults = &doc["defaults"];
        let cases = doc["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 51);

        for (idx, case) in cases.iter().enumerate() {
            let arr = case.as_array().unwrap();
            let query = arr[0].as_str().unwrap();
            let options = parse_fixture_options(defaults, &arr[1]);
            let expected: Vec<String> = arr[2]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();

            let actual = names.search(query, &options).unwrap();
            let actual_handles: Vec<String> = actual.iter().map(|m| m.handle.clone()).collect();
            assert_eq!(
                actual_handles, expected,
                "contact fixture case #{idx} failed for query={query:?} options={options:?}"
            );

            // Differential oracle check (P03): Tantivy candidates + verifier must match exhaustive scan.
            let oracle = exhaustive_exact_search(&names, query, &options);
            assert_eq!(
                actual, oracle,
                "differential mismatch on case #{idx} query={query:?}"
            );

            // Verify every returned highlight span slices valid UTF-8 inside `matched_name`.
            for m in &actual {
                assert!(!m.spans.is_empty(), "empty spans for {m:?}");
                for &(s, e) in &m.spans {
                    assert!(s < e && e <= m.matched_name.len());
                    assert!(m.matched_name.is_char_boundary(s));
                    assert!(m.matched_name.is_char_boundary(e));
                }
            }
        }
    }

    #[test]
    fn fuzzy_contact_fixture_all_23_cases_and_differential_oracle() {
        let contact_doc: JsonValue = serde_json::from_str(CONTACT_FIXTURE_JSON).unwrap();
        let fuzzy_doc: JsonValue = serde_json::from_str(FUZZY_FIXTURE_JSON).unwrap();

        let aliases = parse_fixture_aliases(&contact_doc);
        let names = Names::build(aliases).unwrap();
        let defaults = &contact_doc["defaults"];
        let cases = fuzzy_doc["contact_cases"].as_array().unwrap();
        assert_eq!(cases.len(), 23);

        for (idx, case) in cases.iter().enumerate() {
            let arr = case.as_array().unwrap();
            let input = arr[0].as_str().unwrap();
            let overrides = &arr[1];
            let expected: Vec<String> = arr[2]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();

            // Non-picker contexts such as `from:`/`in:` must not invoke typo rewriting.
            let is_disallowed_context = overrides
                .get("context")
                .and_then(|v| v.as_str())
                .map(|c| matches!(c, "from" | "in"))
                .unwrap_or(false);

            let options = parse_fixture_options(defaults, overrides);
            let actual = if is_disallowed_context {
                Vec::new()
            } else {
                names.suggest(input, &options).unwrap()
            };
            let actual_handles: Vec<String> = actual.iter().map(|m| m.handle.clone()).collect();
            assert_eq!(
                actual_handles, expected,
                "fuzzy contact case #{idx} failed for input={input:?} overrides={overrides:?}"
            );

            if !is_disallowed_context {
                let oracle = exhaustive_suggest(&names, input, &options);
                assert_eq!(
                    actual, oracle,
                    "fuzzy differential mismatch on case #{idx} input={input:?}"
                );
                for m in &actual {
                    assert_eq!(m.reason, "reading_typo");
                    assert!(m.matched_reading.is_some());
                }
            }
        }
    }

    #[test]
    fn unicode_nfc_nfd_diacritics_boundaries_and_highlight_spans() {
        let contact_doc: JsonValue = serde_json::from_str(CONTACT_FIXTURE_JSON).unwrap();
        let names = Names::build(parse_fixture_aliases(&contact_doc)).unwrap();
        let opt = parse_fixture_options(&contact_doc["defaults"], &serde_json::json!({}));

        // NFD decomposed `lǚjìng`: l + u + U+0308 + U+030C + j + i + U+0300 + n + g
        let nfd_lvjing = "lu\u{0308}\u{030C}ji\u{0300}ng";
        let hits = names.search(nfd_lvjing, &opt).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].handle, "p10");
        assert_eq!(hits[0].matched_name, "吕静");
        assert_eq!(
            &hits[0].matched_name[hits[0].spans[0].0..hits[0].spans[0].1],
            "吕静"
        );

        // NFD decomposed `xī ān` and curly apostrophe `xi’an` both select only 西安 (p12), not 先 (p13).
        let nfd_xian = "xi\u{0304} a\u{0304}n";
        assert_eq!(
            names
                .search(nfd_xian, &opt)
                .unwrap()
                .iter()
                .map(|m| m.handle.as_str())
                .collect::<Vec<_>>(),
            vec!["p12"]
        );
        assert_eq!(
            names
                .search("xi\u{2019}an", &opt)
                .unwrap()
                .iter()
                .map(|m| m.handle.as_str())
                .collect::<Vec<_>>(),
            vec!["p12"]
        );

        // Full-width `ｌｕ：ｊｉｎｇ` maps to `lvjing` -> p10.
        assert_eq!(
            names
                .search("ｌｕ：ｊｉｎｇ", &opt)
                .unwrap()
                .iter()
                .map(|m| m.handle.as_str())
                .collect::<Vec<_>>(),
            vec!["p10"]
        );

        // NFD typo query `lǚjìgn` -> suggests 吕静 (p10).
        let nfd_typo = "lu\u{0308}\u{030C}ji\u{0300}gn";
        let sug = names.suggest(nfd_typo, &opt).unwrap();
        assert_eq!(
            sug.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(),
            vec!["p10"]
        );

        // Exact original UTF-8 highlight spans on partial, mixed, and historical aliases.
        let zhuangxiu = names.search("zhuangxiu", &opt).unwrap();
        assert_eq!(zhuangxiu[0].handle, "p01");
        assert_eq!(zhuangxiu[0].label, "张明-装修");
        assert_eq!(zhuangxiu[0].label_period, "now");
        assert_eq!(
            &zhuangxiu[0].matched_name[zhuangxiu[0].spans[0].0..zhuangxiu[0].spans[0].1],
            "装修"
        );

        let laozhang = names.search("laozhang", &opt).unwrap();
        assert_eq!(laozhang[0].handle, "p01");
        assert_eq!(laozhang[0].label, "张明-装修");
        assert_eq!(laozhang[0].label_period, "now");
        assert_eq!(laozhang[0].matched_name, "老张师傅");
        assert_eq!(laozhang[0].period, "past");
        assert_eq!(
            &laozhang[0].matched_name[laozhang[0].spans[0].0..laozhang[0].spans[0].1],
            "老张"
        );

        let mixed = names.search("tom王2h", &opt).unwrap();
        assert_eq!(mixed[0].handle, "p14");
        assert_eq!(mixed[0].reason, "phonetic_mixed");
        assert_eq!(
            &mixed[0].matched_name[mixed[0].spans[0].0..mixed[0].spans[0].1],
            "Tom王2号"
        );

        let lit_sub = names.search("z", &opt).unwrap();
        assert_eq!(lit_sub[0].handle, "p05");
        assert_eq!(lit_sub[0].reason, "literal_substring");
        assert_eq!(
            &lit_sub[0].matched_name[lit_sub[0].spans[0].0..lit_sub[0].spans[0].1],
            "Z"
        );
    }

    #[test]
    fn scope_isolation_and_no_cross_scope_label_leakage() {
        let contact_doc: JsonValue = serde_json::from_str(CONTACT_FIXTURE_JSON).unwrap();
        let names = Names::build(parse_fixture_aliases(&contact_doc)).unwrap();

        // In room `west`, p01 only has a historical member alias `老队长`.
        // Its global current remark `张明-装修` must NEVER leak as `label`.
        let west_opt = Options {
            scope: "west".to_string(),
            kind: "member".to_string(),
            past: true,
            exclude: Vec::new(),
        };
        let west_hits = names.search("ldz", &west_opt).unwrap();
        assert_eq!(west_hits.len(), 1);
        assert_eq!(west_hits[0].handle, "p01");
        assert_eq!(west_hits[0].label, "老队长");
        assert_eq!(west_hits[0].label_period, "past");
        assert_eq!(west_hits[0].matched_name, "老队长");
        assert_eq!(west_hits[0].scope, "west");

        // Past-only global subject p22 must identify its display label as historical (`past`).
        let global_opt = Options {
            exclude: vec!["p25".to_string()],
            ..Options::default()
        };
        let hits = names.search("张明", &global_opt).unwrap();
        let p22 = hits.iter().find(|m| m.handle == "p22").unwrap();
        assert_eq!(p22.label, "张明");
        assert_eq!(p22.label_period, "past");

        // Excluding the only exact match (`p04` for `zhangmin`) must allow `suggest` to
        // propose `zhangming` rather than leaking the excluded subject's existence.
        let excl_p04 = Options {
            exclude: vec!["p04".to_string(), "p25".to_string()],
            ..Options::default()
        };
        assert!(names.search("zhangmin", &excl_p04).unwrap().is_empty());
        let sug = names.suggest("zhangmin", &excl_p04).unwrap();
        assert_eq!(
            sug.iter().map(|m| m.handle.as_str()).collect::<Vec<_>>(),
            vec!["p02", "p01", "p03", "p22"]
        );
    }

    #[test]
    fn literal_only_empty_readings_unsupported_scripts_and_malformed_reading_fallback() {
        let aliases = vec![
            Alias {
                handle: "lit1".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "100%_Café😀さくら한글".into(),
                readings: Vec::new(), // Empty readings permitted (literal-only)
            },
            Alias {
                handle: "bad_read".into(),
                kind: "remark".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "张明".into(),
                readings: vec!["zhang".into()], // Misaligned token count; literal must still work
            },
            Alias {
                handle: "dup1".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "Alpha".into(),
                readings: Vec::new(),
            },
            Alias {
                handle: "dup1".into(),
                kind: "remark".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "Alpha".into(),
                readings: Vec::new(),
            },
        ];

        let names = Names::build(aliases).unwrap();
        let opt = Options::default();

        // Literal symbols `%` and `_`, emoji, Kana, Hangul, NFC/NFD Latin all work literally.
        assert_eq!(names.search("%_", &opt).unwrap()[0].handle, "lit1");
        assert_eq!(names.search("😀", &opt).unwrap()[0].handle, "lit1");
        assert_eq!(names.search("さくら", &opt).unwrap()[0].handle, "lit1");
        assert_eq!(names.search("한글", &opt).unwrap()[0].handle, "lit1");
        // NFD `Cafe\u{0301}` matches NFC `Café` literally with original UTF-8 byte spans.
        let cafe = names.search("cafe\u{0301}", &opt).unwrap();
        assert_eq!(cafe.len(), 1);
        assert_eq!(cafe[0].handle, "lit1");
        assert_eq!(
            &cafe[0].matched_name[cafe[0].spans[0].0..cafe[0].spans[0].1],
            "Café"
        );

        // Misaligned reading does not break literal search and does not produce bogus phonetic hits.
        assert_eq!(names.search("张明", &opt).unwrap()[0].handle, "bad_read");
        assert!(names.search("zhang", &opt).unwrap().is_empty());

        // Repeated aliases for same handle collapse to one Match using preferred kind (remark).
        let alpha = names.search("alpha", &opt).unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].handle, "dup1");
        assert_eq!(alpha[0].kind, "remark");
    }

    #[test]
    fn empty_index_and_replaceable_rebuild_isolation() {
        let empty = Names::build(Vec::new()).unwrap();
        assert!(empty
            .search("zhangming", &Options::default())
            .unwrap()
            .is_empty());
        assert!(empty
            .suggest("zhangmnig", &Options::default())
            .unwrap()
            .is_empty());

        let v1 = Names::build(vec![Alias {
            handle: "u1".into(),
            kind: "remark".into(),
            scope: "global".into(),
            period: "now".into(),
            name: "解晓东".into(),
            readings: vec!["jie xiao dong".into()],
        }])
        .unwrap();
        assert_eq!(
            v1.search("jiexiaodong", &Options::default()).unwrap().len(),
            1
        );
        assert!(v1
            .search("xiexiaodong", &Options::default())
            .unwrap()
            .is_empty());

        // Owner updates pronunciation override; rebuilt index cleanly replaces previous generation.
        let v2 = Names::build(vec![Alias {
            handle: "u1".into(),
            kind: "remark".into(),
            scope: "global".into(),
            period: "now".into(),
            name: "解晓东".into(),
            readings: vec!["xie xiao dong".into()],
        }])
        .unwrap();
        assert!(v2
            .search("jiexiaodong", &Options::default())
            .unwrap()
            .is_empty());
        assert_eq!(
            v2.search("xiexiaodong", &Options::default()).unwrap().len(),
            1
        );
        assert_eq!(
            v2.suggest("xiexiaodnog", &Options::default())
                .unwrap()
                .len(),
            1
        );
        // Old instance remains independently valid and isolated.
        assert_eq!(
            v1.search("jiexiaodong", &Options::default()).unwrap().len(),
            1
        );
    }

    #[test]
    fn suggest_length_bounds_separator_rejection_and_repeated_char_dp() {
        // 32-char reading vs 33-char reading.
        let r32_units = "阿".repeat(16);
        let r32_reading = vec!["ba"; 16].join(" "); // 32 ASCII letters
        let r33_units = "阿".repeat(11);
        let r33_reading = ["ban"; 11].join(" "); // 33 ASCII letters
        let r4_units = "西安";
        let r4_reading = "xi an"; // 4 ASCII letters
        let r5_units = "阿宝";
        let repeated_units = "阿".repeat(20);
        let repeated_reading = vec!["a"; 20].join(" ");

        let names = Names::build(vec![
            Alias {
                handle: "len32".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: r32_units,
                readings: vec![r32_reading],
            },
            Alias {
                handle: "len33".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: r33_units,
                readings: vec![r33_reading],
            },
            Alias {
                handle: "len4".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: r4_units.into(),
                readings: vec![r4_reading.into()],
            },
            Alias {
                handle: "len5".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: r5_units.into(),
                readings: vec!["an bao".into()],
            },
            Alias {
                handle: "rep20".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: repeated_units,
                readings: vec![repeated_reading],
            },
        ])
        .unwrap();

        let opt = Options::default();

        // 5-letter reading typo succeeds; 4-letter reading does not.
        assert_eq!(names.suggest("anboa", &opt).unwrap()[0].handle, "len5");
        assert!(names.suggest("xina", &opt).unwrap().is_empty());

        // 32-letter reading typo succeeds; 33-letter reading is out of bounds.
        let mut q32 = "ba".repeat(15);
        q32.push_str("ab"); // 1 swap, len 32
        assert_eq!(names.suggest(&q32, &opt).unwrap()[0].handle, "len32");

        let mut q33 = "ban".repeat(10);
        q33.push_str("bna"); // 1 swap, len 33
        assert!(names.suggest(&q33, &opt).unwrap().is_empty());

        // Explicit separator inside a >=5-letter typo must still be rejected.
        assert!(names.suggest("an'boa", &opt).unwrap().is_empty());
        assert!(names.suggest("an boa", &opt).unwrap().is_empty());

        // Worst-case repeated-character memoized DP completes cleanly.
        let rep_q = "a".repeat(20);
        let rep_hits = names.search(&rep_q, &opt).unwrap();
        assert_eq!(rep_hits.len(), 1);
        assert_eq!(rep_hits[0].handle, "rep20");
    }

    #[test]
    fn literal_and_initials_suppress_suggest_and_serde_roundtrip() {
        let aliases = vec![
            Alias {
                handle: "h_lit".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "Alice".into(),
                readings: Vec::new(),
            },
            Alias {
                handle: "h_near_lit".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "阿丽克".into(),
                readings: vec!["a li ke".into()],
            },
            Alias {
                handle: "h_init".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "张明王李赵".into(),
                readings: vec!["zhang ming wang li zhao".into()],
            },
            Alias {
                handle: "h_near_init".into(),
                kind: "nick".into(),
                scope: "global".into(),
                period: "now".into(),
                name: "周明".into(),
                readings: vec!["zmw lx".into()],
            },
        ];

        // Round-trip serde verification for public Alias and Options types.
        let aliases_json = serde_json::to_string(&aliases).unwrap();
        let decoded_aliases: Vec<Alias> = serde_json::from_str(&aliases_json).unwrap();
        assert_eq!(decoded_aliases, aliases);

        let opt = Options::default();
        let opt_json = serde_json::to_string(&opt).unwrap();
        let decoded_opt: Options = serde_json::from_str(&opt_json).unwrap();
        assert_eq!(decoded_opt, opt);

        let names = Names::build(decoded_aliases).unwrap();

        // Exact literal match `alice` suppresses suggesting `alike`.
        let exact_lit = names.search("alice", &opt).unwrap();
        assert_eq!(exact_lit.len(), 1);
        assert_eq!(exact_lit[0].handle, "h_lit");
        assert!(names.suggest("alice", &opt).unwrap().is_empty());

        // Exact pure-initials match `zmwlz` suppresses suggesting `zmwlx`.
        let exact_init = names.search("zmwlz", &opt).unwrap();
        assert_eq!(exact_init.len(), 1);
        assert_eq!(exact_init[0].handle, "h_init");
        assert_eq!(exact_init[0].reason, "phonetic_initials");
        assert!(names.suggest("zmwlz", &opt).unwrap().is_empty());

        // Match serializes cleanly with handle, label, and provenance.
        let serialized: JsonValue = serde_json::to_value(&exact_init[0]).unwrap();
        assert_eq!(serialized["handle"], "h_init");
        assert_eq!(serialized["label"], "张明王李赵");
        assert_eq!(serialized["reason"], "phonetic_initials");
    }
}
