//! Quorum (`minimum_number_should_match`) query and pivot-skipping scorer for Tantivy 0.22.
//!
//! Matches any document satisfied by at least `min_match` of its child queries, summing matching
//! child BM25 scores and supporting fast `DocSet::seek` skipping across posting lists.

use tantivy::query::{
    BooleanQuery, EmptyQuery, EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

/// Constructs a query matching documents satisfied by at least `min_match` of `subqueries`.
///
/// Simplifies degenerate bounds to `EmptyQuery`, `BooleanQuery::union`, or
/// `BooleanQuery::intersection`.
pub(crate) fn min_should_match_query(
    subqueries: Vec<Box<dyn Query>>,
    min_match: usize,
) -> Box<dyn Query> {
    if subqueries.is_empty() || min_match > subqueries.len() {
        return Box::new(EmptyQuery);
    }
    if min_match <= 1 {
        return Box::new(BooleanQuery::union(subqueries));
    }
    if min_match == subqueries.len() {
        return Box::new(BooleanQuery::intersection(subqueries));
    }
    Box::new(MinShouldMatchQuery {
        subqueries,
        min_match,
    })
}

#[derive(Debug)]
struct MinShouldMatchQuery {
    subqueries: Vec<Box<dyn Query>>,
    min_match: usize,
}

impl Clone for MinShouldMatchQuery {
    fn clone(&self) -> Self {
        Self {
            subqueries: self.subqueries.iter().map(|q| q.box_clone()).collect(),
            min_match: self.min_match,
        }
    }
}

impl Query for MinShouldMatchQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let mut weights = Vec::with_capacity(self.subqueries.len());
        for q in &self.subqueries {
            weights.push(q.weight(enable_scoring)?);
        }
        Ok(Box::new(MinShouldMatchWeight {
            weights,
            min_match: self.min_match,
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        for q in &self.subqueries {
            q.query_terms(visitor);
        }
    }
}

struct MinShouldMatchWeight {
    weights: Vec<Box<dyn Weight>>,
    min_match: usize,
}

impl Weight for MinShouldMatchWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut scorers = Vec::with_capacity(self.weights.len());
        for w in &self.weights {
            let s = w.scorer(reader, 1.0)?;
            if s.doc() != TERMINATED {
                scorers.push(s);
            }
        }
        if scorers.len() < self.min_match {
            return Ok(Box::new(EmptyScorer));
        }
        let mut ms = MinShouldMatchScorer {
            scorers,
            min_match: self.min_match,
            boost,
            current_doc: 0,
        };
        if ms.align_to_quorum() == TERMINATED {
            return Ok(Box::new(EmptyScorer));
        }
        Ok(Box::new(ms))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut matched = Vec::new();
        let mut total: Score = 0.0;
        for w in &self.weights {
            if let Ok(exp) = w.explain(reader, doc) {
                total += exp.value();
                matched.push(exp);
            }
        }
        if matched.len() < self.min_match {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "Document {doc} matched {} clauses, fewer than minimum {}",
                matched.len(),
                self.min_match
            )));
        }
        let mut explanation = Explanation::new("MinShouldMatch", total);
        for sub in matched {
            explanation.add_detail(sub);
        }
        Ok(explanation)
    }
}

struct MinShouldMatchScorer {
    scorers: Vec<Box<dyn Scorer>>,
    min_match: usize,
    boost: Score,
    current_doc: DocId,
}

impl MinShouldMatchScorer {
    /// Pivot-skipping quorum alignment: advances sub-scorers until at least `min_match` stand on
    /// the same lowest `DocId`, or terminates when fewer than `min_match` active scorers remain.
    fn align_to_quorum(&mut self) -> DocId {
        loop {
            self.scorers.retain(|s| s.doc() != TERMINATED);
            if self.scorers.len() < self.min_match {
                self.current_doc = TERMINATED;
                return TERMINATED;
            }
            self.scorers.sort_unstable_by_key(|s| s.doc());
            let pivot = self.scorers[self.min_match - 1].doc();
            if pivot == TERMINATED {
                self.current_doc = TERMINATED;
                return TERMINATED;
            }
            if self.scorers[0].doc() == pivot {
                self.current_doc = pivot;
                return pivot;
            }
            for s in &mut self.scorers[..self.min_match - 1] {
                if s.doc() < pivot {
                    s.seek(pivot);
                }
            }
        }
    }
}

impl DocSet for MinShouldMatchScorer {
    fn advance(&mut self) -> DocId {
        if self.current_doc == TERMINATED {
            return TERMINATED;
        }
        let cur = self.current_doc;
        for s in &mut self.scorers {
            if s.doc() == cur {
                s.advance();
            } else {
                // `scorers` stays sorted by `doc()` after every `align_to_quorum`.
                break;
            }
        }
        self.align_to_quorum()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.current_doc == TERMINATED || target <= self.current_doc {
            return self.current_doc;
        }
        if target == TERMINATED {
            self.current_doc = TERMINATED;
            return TERMINATED;
        }
        for s in &mut self.scorers {
            if s.doc() < target {
                s.seek(target);
            }
        }
        self.align_to_quorum()
    }

    #[inline]
    fn doc(&self) -> DocId {
        self.current_doc
    }

    fn size_hint(&self) -> u32 {
        let total: u64 = self.scorers.iter().map(|s| u64::from(s.size_hint())).sum();
        (total / (self.min_match as u64)).min(u64::from(u32::MAX)) as u32
    }
}

impl Scorer for MinShouldMatchScorer {
    fn score(&mut self) -> Score {
        let cur = self.current_doc;
        if cur == TERMINATED {
            return 0.0;
        }
        let mut sum: Score = 0.0;
        for s in &mut self.scorers {
            if s.doc() == cur {
                sum += s.score();
            } else {
                break;
            }
        }
        sum * self.boost
    }
}
