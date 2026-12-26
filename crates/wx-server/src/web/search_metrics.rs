//! In-memory timing for the owner-facing message search endpoint.
use std::{collections::VecDeque, sync::Mutex, time::Duration};

use axum::response::IntoResponse;

use super::{Arc, Json, Response, State, StatusCode, WebState};

const WINDOW_SIZE: usize = 256;

#[derive(Default)]
pub(super) struct SearchMetrics {
    timings: Mutex<[VecDeque<u64>; 2]>,
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
struct LatencySummary {
    samples: usize,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
}

impl SearchMetrics {
    pub(super) fn record(&self, facets: bool, elapsed: Duration) {
        let mut timings = self.timings.lock().expect("search metrics lock");
        let window = &mut timings[usize::from(facets)];
        if window.len() == WINDOW_SIZE {
            window.pop_front();
        }
        window.push_back(elapsed.as_micros() as u64);
    }

    pub(super) fn p50_ms(&self) -> Option<f64> {
        let [without_facets, with_facets] = self.summary();
        with_facets.p50_ms.or(without_facets.p50_ms)
    }

    fn summary(&self) -> [LatencySummary; 2] {
        let windows = self.timings.lock().expect("search metrics lock").clone();
        windows.map(|window| {
            let mut values: Vec<_> = window.into_iter().collect();
            if values.is_empty() {
                return LatencySummary::default();
            }
            values.sort_unstable();
            let n = values.len();
            let percentile = |p: usize| Some(values[(n * p).div_ceil(100) - 1] as f64 / 1000.0);
            LatencySummary {
                samples: n,
                p50_ms: percentile(50),
                p95_ms: percentile(95),
            }
        })
    }
}

pub(super) async fn api_admin_search_metrics(State(st): State<Arc<WebState>>) -> Response {
    // The currently published reader is shared with search; no index or SQLite opens are needed.
    let segments = st
        .search
        .read()
        .expect("search read lock")
        .as_ref()
        .map(|r| r.segment_stats());
    let [without_facets, with_facets] = st.search_metrics.summary();
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "segments": segments,
            "window_size": WINDOW_SIZE,
            "latency": {"without_facets": without_facets, "with_facets": with_facets},
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_latest_samples_per_mode_and_reports_nearest_rank_percentiles() {
        let metrics = SearchMetrics::default();
        assert_eq!(
            metrics.summary(),
            [LatencySummary::default(), LatencySummary::default()]
        );
        for i in 1..=300 {
            metrics.record(true, Duration::from_millis(i));
        }
        metrics.record(false, Duration::from_micros(1500));
        let [without, with] = metrics.summary();
        assert_eq!(
            without,
            LatencySummary {
                samples: 1,
                p50_ms: Some(1.5),
                p95_ms: Some(1.5)
            }
        );
        assert_eq!(
            with,
            LatencySummary {
                samples: 256,
                p50_ms: Some(172.0),
                p95_ms: Some(288.0)
            }
        );
    }
}
