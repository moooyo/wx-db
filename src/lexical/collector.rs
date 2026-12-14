//! Custom Tantivy collectors for exact per-room facets and deterministic bounded top-K retrieval.
//!
//! - `ChronologicalFacetCollector` disables BM25 scoring (`requires_scoring() == false`) and orders
//!   descending by `(event_time, timeline_order, root_key)`.
//! - `RelevanceFacetCollector` scores positive text clauses (`requires_scoring() == true`) and
//!   orders descending by `(score, event_time, timeline_order, root_key)`.
//! - Room facet counting adapts automatically per segment between single-room, dense `Vec<u32>`,
//!   and sparse `HashMap<u64, u32>` counters within a checked per-query memory budget.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::ops::BitXor;

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::Column;
use tantivy::{DocId, Score, SegmentOrdinal, SegmentReader, TantivyError};

use super::schema::{
    FIELD_EVENT_TIME, FIELD_ROOM_ORD, FIELD_ROOT_KEY, FIELD_SEARCH_VERSION, FIELD_TIMELINE_ORDER,
};
use super::{Hit, Results};

/// Default per-query memory budget for dense per-segment room counter arrays (256 KiB).
pub const DEFAULT_DENSE_BUDGET_BYTES: usize = 256 * 1024;

/// Hard cap on dense array slots per segment even if a caller passes a larger budget.
const MAX_DENSE_SLOTS_PER_SEGMENT: usize = 65_536;

/// Fast non-cryptographic hasher for `u64` room keys in sparse facet counters.
#[derive(Default, Clone, Copy)]
struct BuildFxHasher;

struct FxHasher {
    hash: u64,
}

impl BuildHasher for BuildFxHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher { hash: 0 }
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash = self
                .hash
                .rotate_left(5)
                .bitxor(u64::from(b))
                .wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.hash = self
            .hash
            .rotate_left(5)
            .bitxor(i)
            .wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

/// Adaptive per-segment exact room counter.
enum RoomCounter {
    Single {
        room: u64,
        count: u32,
    },
    Dense {
        base: u64,
        counts: Vec<u32>,
    },
    Sparse {
        counts: HashMap<u64, u32, BuildFxHasher>,
    },
}

impl RoomCounter {
    fn new(
        fixed_room: Option<u64>,
        room_col: &Column<u64>,
        segment_has_docs: bool,
        max_dense_slots: usize,
    ) -> Self {
        if let Some(room) = fixed_room {
            return RoomCounter::Single { room, count: 0 };
        }
        if !segment_has_docs || max_dense_slots == 0 {
            return RoomCounter::Sparse {
                counts: HashMap::with_hasher(BuildFxHasher),
            };
        }

        let min = room_col.min_value();
        let max = room_col.max_value();
        if let Some(span) = max.checked_sub(min).and_then(|d| d.checked_add(1)) {
            if span <= max_dense_slots as u64 {
                return RoomCounter::Dense {
                    base: min,
                    counts: vec![0u32; span as usize],
                };
            }
        }

        RoomCounter::Sparse {
            counts: HashMap::with_hasher(BuildFxHasher),
        }
    }

    #[inline]
    fn record(&mut self, doc: DocId, room_col: &Column<u64>) {
        match self {
            RoomCounter::Single { count, .. } => {
                *count += 1;
            }
            RoomCounter::Dense { base, counts } => {
                if let Some(room) = room_col.first(doc) {
                    if let Some(idx) = room.checked_sub(*base) {
                        if let Some(slot) = counts.get_mut(idx as usize) {
                            *slot += 1;
                        }
                    }
                }
            }
            RoomCounter::Sparse { counts } => {
                if let Some(room) = room_col.first(doc) {
                    *counts.entry(room).or_insert(0) += 1;
                }
            }
        }
    }

    fn into_pairs(self) -> Vec<(u64, u64)> {
        match self {
            RoomCounter::Single { room, count } => {
                if count > 0 {
                    vec![(room, u64::from(count))]
                } else {
                    Vec::new()
                }
            }
            RoomCounter::Dense { base, counts } => {
                let mut pairs = Vec::new();
                for (offset, count) in counts.into_iter().enumerate() {
                    if count > 0 {
                        pairs.push((base + offset as u64, u64::from(count)));
                    }
                }
                pairs
            }
            RoomCounter::Sparse { counts } => counts
                .into_iter()
                .filter(|&(_, c)| c > 0)
                .map(|(r, c)| (r, u64::from(c)))
                .collect(),
        }
    }
}

fn max_dense_slots_for_query(dense_budget_bytes: usize, num_segments: usize) -> usize {
    let segs = num_segments.max(1);
    (dense_budget_bytes / std::mem::size_of::<u32>() / segs).min(MAX_DENSE_SLOTS_PER_SEGMENT)
}

fn merge_facets(
    total_acc: &mut usize,
    facets: &mut BTreeMap<u64, usize>,
    segment_total: u64,
    room_pairs: Vec<(u64, u64)>,
) -> tantivy::Result<()> {
    let seg_total_usize = usize::try_from(segment_total).map_err(|_| {
        TantivyError::InternalError("total match count overflowed usize".to_string())
    })?;
    *total_acc = total_acc
        .checked_add(seg_total_usize)
        .ok_or_else(|| TantivyError::InternalError("total match count overflow".to_string()))?;

    for (room, count) in room_pairs {
        let count_usize = usize::try_from(count).map_err(|_| {
            TantivyError::InternalError("room facet count overflowed usize".to_string())
        })?;
        let entry = facets.entry(room).or_insert(0);
        *entry = entry
            .checked_add(count_usize)
            .ok_or_else(|| TantivyError::InternalError("room facet count overflow".to_string()))?;
    }
    Ok(())
}

// ============================================================================
// Chronological collector (no scoring)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChronoCandidate {
    time: i64,
    order: i64,
    key: u64,
    doc: DocId,
}

impl Ord for ChronoCandidate {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.time
            .cmp(&other.time)
            .then_with(|| self.order.cmp(&other.order))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl PartialOrd for ChronoCandidate {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy)]
struct ChronoWinner {
    time: i64,
    order: i64,
    key: u64,
    version: u64,
}

pub struct ChronoSegmentFruit {
    total: u64,
    room_pairs: Vec<(u64, u64)>,
    winners: Vec<ChronoWinner>,
}

/// No-score collector returning exact totals, exact per-room facets, and deterministic
/// chronological top-K hits ordered descending by `(event_time, timeline_order, root_key)`.
pub struct ChronologicalFacetCollector {
    pub before_key: Option<(i64, i64, u64)>,
    limit: usize,
    fixed_room: Option<u64>,
    max_dense_slots: usize,
}

impl ChronologicalFacetCollector {
    pub fn new(
        limit: usize,
        fixed_room: Option<u64>,
        num_segments: usize,
        dense_budget_bytes: usize,
    ) -> Self {
        Self {
            before_key: None,
            limit,
            fixed_room,
            max_dense_slots: max_dense_slots_for_query(dense_budget_bytes, num_segments),
        }
    }
}

pub struct ChronologicalSegmentCollector {
    before_key: Option<(i64, i64, u64)>,
    limit: usize,
    room_col: Column<u64>,
    time_col: Column<i64>,
    order_col: Column<i64>,
    key_col: Column<u64>,
    version_col: Column<u64>,
    counter: RoomCounter,
    total: u64,
    heap: BinaryHeap<Reverse<ChronoCandidate>>,
}

impl Collector for ChronologicalFacetCollector {
    type Fruit = Results;
    type Child = ChronologicalSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let ff = reader.fast_fields();
        let room_col = ff.u64(FIELD_ROOM_ORD)?;
        let time_col = ff.i64(FIELD_EVENT_TIME)?;
        let order_col = ff.i64(FIELD_TIMELINE_ORDER)?;
        let key_col = ff.u64(FIELD_ROOT_KEY)?;
        let version_col = ff.u64(FIELD_SEARCH_VERSION)?;
        let counter = RoomCounter::new(
            self.fixed_room,
            &room_col,
            reader.num_docs() > 0,
            self.max_dense_slots,
        );

        Ok(ChronologicalSegmentCollector {
            before_key: self.before_key,
            limit: self.limit,
            room_col,
            time_col,
            order_col,
            key_col,
            version_col,
            counter,
            total: 0,
            heap: BinaryHeap::with_capacity(self.limit),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<ChronoSegmentFruit>) -> tantivy::Result<Results> {
        let mut total = 0usize;
        let mut facets = BTreeMap::new();
        let mut all_winners = Vec::with_capacity(self.limit.saturating_mul(segment_fruits.len()));

        for fruit in segment_fruits {
            merge_facets(&mut total, &mut facets, fruit.total, fruit.room_pairs)?;
            all_winners.extend(fruit.winners);
        }

        all_winners.sort_unstable_by(|a, b| {
            b.time
                .cmp(&a.time)
                .then_with(|| b.order.cmp(&a.order))
                .then_with(|| b.key.cmp(&a.key))
        });
        all_winners.truncate(self.limit);

        let hits = all_winners
            .into_iter()
            .map(|w| Hit {
                key: w.key,
                version: w.version,
            })
            .collect();

        Ok(Results {
            total,
            facets,
            hits,
        })
    }
}

impl SegmentCollector for ChronologicalSegmentCollector {
    type Fruit = ChronoSegmentFruit;

    #[inline]
    fn collect(&mut self, doc: DocId, _score: Score) {
        self.total += 1;
        self.counter.record(doc, &self.room_col);

        if self.limit == 0 {
            return;
        }

        let time = self.time_col.first(doc).unwrap_or(i64::MIN);
        // The continuation constrains winners, never the total or conversation histogram.
        if let Some(boundary) = self.before_key {
            if time > boundary.0 {
                return;
            }
            if time == boundary.0 {
                let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                let key = self.key_col.first(doc).unwrap_or(0);
                if (time, order, key) >= boundary {
                    return;
                }
            }
        }
        if self.heap.len() < self.limit {
            let order = self.order_col.first(doc).unwrap_or(i64::MIN);
            let key = self.key_col.first(doc).unwrap_or(0);
            self.heap.push(Reverse(ChronoCandidate {
                time,
                order,
                key,
                doc,
            }));
            return;
        }

        // Fast reject via immutable peek() so rejected docs never pay PeekMut's drop sift-down.
        let Some(&Reverse(worst)) = self.heap.peek() else {
            return;
        };
        if time < worst.time {
            return;
        }

        let order = self.order_col.first(doc).unwrap_or(i64::MIN);
        if time == worst.time && order < worst.order {
            return;
        }

        let key = self.key_col.first(doc).unwrap_or(0);
        if time == worst.time && order == worst.order && key <= worst.key {
            return;
        }

        if let Some(mut slot) = self.heap.peek_mut() {
            slot.0 = ChronoCandidate {
                time,
                order,
                key,
                doc,
            };
        }
    }

    fn harvest(self) -> ChronoSegmentFruit {
        let winners = self
            .heap
            .into_iter()
            .map(|Reverse(c)| ChronoWinner {
                time: c.time,
                order: c.order,
                key: c.key,
                version: self.version_col.first(c.doc).unwrap_or(0),
            })
            .collect();

        ChronoSegmentFruit {
            total: self.total,
            room_pairs: self.counter.into_pairs(),
            winners,
        }
    }
}

// ============================================================================
// Relevance collector (BM25 score + deterministic chronological tie-break)
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct OrderedScore(f32);

impl OrderedScore {
    #[inline]
    fn canonical(self) -> f32 {
        if self.0.is_nan() {
            f32::NEG_INFINITY
        } else {
            self.0
        }
    }
}

impl PartialEq for OrderedScore {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for OrderedScore {}

impl PartialOrd for OrderedScore {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedScore {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.canonical().total_cmp(&other.canonical())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RelCandidate {
    score: OrderedScore,
    time: i64,
    order: i64,
    key: u64,
    doc: DocId,
}

impl Ord for RelCandidate {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.time.cmp(&other.time))
            .then_with(|| self.order.cmp(&other.order))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl PartialOrd for RelCandidate {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy)]
struct RelWinner {
    score: OrderedScore,
    time: i64,
    order: i64,
    key: u64,
    version: u64,
}

pub struct RelSegmentFruit {
    total: u64,
    room_pairs: Vec<(u64, u64)>,
    winners: Vec<RelWinner>,
}

/// Relevance collector returning exact totals, exact per-room facets, and top-K hits ordered
/// descending by `(score, event_time, timeline_order, root_key)`.
pub struct RelevanceFacetCollector {
    limit: usize,
    fixed_room: Option<u64>,
    max_dense_slots: usize,
}

impl RelevanceFacetCollector {
    pub fn new(
        limit: usize,
        fixed_room: Option<u64>,
        num_segments: usize,
        dense_budget_bytes: usize,
    ) -> Self {
        Self {
            limit,
            fixed_room,
            max_dense_slots: max_dense_slots_for_query(dense_budget_bytes, num_segments),
        }
    }
}

pub struct RelevanceSegmentCollector {
    limit: usize,
    room_col: Column<u64>,
    time_col: Column<i64>,
    order_col: Column<i64>,
    key_col: Column<u64>,
    version_col: Column<u64>,
    counter: RoomCounter,
    total: u64,
    heap: BinaryHeap<Reverse<RelCandidate>>,
}

impl Collector for RelevanceFacetCollector {
    type Fruit = Results;
    type Child = RelevanceSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let ff = reader.fast_fields();
        let room_col = ff.u64(FIELD_ROOM_ORD)?;
        let time_col = ff.i64(FIELD_EVENT_TIME)?;
        let order_col = ff.i64(FIELD_TIMELINE_ORDER)?;
        let key_col = ff.u64(FIELD_ROOT_KEY)?;
        let version_col = ff.u64(FIELD_SEARCH_VERSION)?;
        let counter = RoomCounter::new(
            self.fixed_room,
            &room_col,
            reader.num_docs() > 0,
            self.max_dense_slots,
        );

        Ok(RelevanceSegmentCollector {
            limit: self.limit,
            room_col,
            time_col,
            order_col,
            key_col,
            version_col,
            counter,
            total: 0,
            heap: BinaryHeap::with_capacity(self.limit),
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(&self, segment_fruits: Vec<RelSegmentFruit>) -> tantivy::Result<Results> {
        let mut total = 0usize;
        let mut facets = BTreeMap::new();
        let mut all_winners = Vec::with_capacity(self.limit.saturating_mul(segment_fruits.len()));

        for fruit in segment_fruits {
            merge_facets(&mut total, &mut facets, fruit.total, fruit.room_pairs)?;
            all_winners.extend(fruit.winners);
        }

        all_winners.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.time.cmp(&a.time))
                .then_with(|| b.order.cmp(&a.order))
                .then_with(|| b.key.cmp(&a.key))
        });
        all_winners.truncate(self.limit);

        let hits = all_winners
            .into_iter()
            .map(|w| Hit {
                key: w.key,
                version: w.version,
            })
            .collect();

        Ok(Results {
            total,
            facets,
            hits,
        })
    }
}

impl SegmentCollector for RelevanceSegmentCollector {
    type Fruit = RelSegmentFruit;

    #[inline]
    fn collect(&mut self, doc: DocId, score: Score) {
        self.total += 1;
        self.counter.record(doc, &self.room_col);

        if self.limit == 0 {
            return;
        }

        let score = OrderedScore(score);
        if self.heap.len() < self.limit {
            let time = self.time_col.first(doc).unwrap_or(i64::MIN);
            let order = self.order_col.first(doc).unwrap_or(i64::MIN);
            let key = self.key_col.first(doc).unwrap_or(0);
            self.heap.push(Reverse(RelCandidate {
                score,
                time,
                order,
                key,
                doc,
            }));
            return;
        }

        let Some(&Reverse(worst)) = self.heap.peek() else {
            return;
        };
        match score.cmp(&worst.score) {
            Ordering::Less => (),
            Ordering::Equal => {
                let time = self.time_col.first(doc).unwrap_or(i64::MIN);
                if time < worst.time {
                    return;
                }
                let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                if time == worst.time && order < worst.order {
                    return;
                }
                let key = self.key_col.first(doc).unwrap_or(0);
                if time == worst.time && order == worst.order && key <= worst.key {
                    return;
                }
                if let Some(mut slot) = self.heap.peek_mut() {
                    slot.0 = RelCandidate {
                        score,
                        time,
                        order,
                        key,
                        doc,
                    };
                }
            }
            Ordering::Greater => {
                let time = self.time_col.first(doc).unwrap_or(i64::MIN);
                let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                let key = self.key_col.first(doc).unwrap_or(0);
                if let Some(mut slot) = self.heap.peek_mut() {
                    slot.0 = RelCandidate {
                        score,
                        time,
                        order,
                        key,
                        doc,
                    };
                }
            }
        }
    }

    fn harvest(self) -> RelSegmentFruit {
        let winners = self
            .heap
            .into_iter()
            .map(|Reverse(c)| RelWinner {
                score: c.score,
                time: c.time,
                order: c.order,
                key: c.key,
                version: self.version_col.first(c.doc).unwrap_or(0),
            })
            .collect();

        RelSegmentFruit {
            total: self.total,
            room_pairs: self.counter.into_pairs(),
            winners,
        }
    }
}
