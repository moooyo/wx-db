//! Explicit, caller-approved phrase alternatives. Nothing here is an exact-query fallback.
use crate::search::{Filter, Match, Search};
use crate::Catalog;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
pub struct Alternative {
    pub phrase: String,
    pub examples: Vec<Match>,
}
fn eligible(s: &str) -> bool {
    (3..=12).contains(&s.chars().count())
        && s.chars()
            .all(|c| matches!(c,'\u{3400}'..='\u{4dbf}'|'\u{4e00}'..='\u{9fff}'))
}

/// The old positive clause becomes a negative predicate over the full reader, not merely the first page.
/// Keep any existing negative clauses in the same field scope.
pub fn alternatives(
    search: &Search,
    catalog: &Catalog,
    filter: &Filter,
    reviewed: &[(String, String)],
) -> Result<Vec<Alternative>> {
    let term = &filter.text;
    if filter.cursor.is_some() || !eligible(term) {
        return Ok(vec![]);
    }
    let mut proposals = BTreeSet::new();
    for (a, b) in reviewed {
        ensure!(
            eligible(a)
                && eligible(b)
                && a.chars().count() == b.chars().count()
                && a.chars().zip(b.chars()).filter(|(x, y)| x != y).count() == 1,
            "invalid phrase pair"
        );
        if term == a {
            proposals.insert(b);
        } else if term == b {
            proposals.insert(a);
        }
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for alt in proposals.into_iter().take(3) {
        if seen.len() >= 5 {
            break;
        }
        let remaining = 5 - seen.len();
        let f = Filter {
            text: alt.clone(),
            exclude: Some(match &filter.exclude {
                Some(s) => format!("{s} {term}"),
                None => term.clone(),
            }),
            limit: 5,
            ..filter.clone()
        };
        let hits = search.run(catalog, &f)?.hits;
        let examples: Vec<_> = hits
            .into_iter()
            .filter(|h| seen.insert(h.root.handle.clone()))
            .take(remaining)
            .collect();
        if !examples.is_empty() {
            out.push(Alternative {
                phrase: alt.clone(),
                examples,
            });
        }
    }
    Ok(out)
}
