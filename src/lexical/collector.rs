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
    FIELD_EVENT_TIME, FIELD_ROOM_ORD, FIELD_ROOT_KEY, FIELD_SEARCH_VERSION, FIELD_SENDER_ORD,
    FIELD_TIMELINE_ORDER,
};
use super::{Hit, Results};

/// Convert Unix seconds to UTC `YYYY-MM` key for month histogram faceting.
/// Uses Howard Hinnant's civil-from-days algorithm (exact across Gregorian calendar).
#[inline]
pub(crate) fn unix_secs_to_month_key(ts: i64) -> Option<i32> {
    if ts == i64::MIN || !(-62_135_596_800..=253_402_300_799).contains(&ts) {
        return None;
    }
    let days = ts.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    Some(year * 12 + (m - 1))
}

#[inline]
fn format_month_key(ym: i32) -> String {
    let year = ym.div_euclid(12);
    let month = ym.rem_euclid(12) + 1;
    format!("{year:04}-{month:02}")
}

/// Default per-query memory budget for dense per-segment room counter arrays (256 KiB).
pub const DEFAULT_DENSE_BUDGET_BYTES: usize = 256 * 1024;

/// Bitmask flags controlling which facet dimensions a collector computes.
pub(crate) const FACET_NONE: u8 = 0;
pub(crate) const FACET_ROOM: u8 = 1;
pub(crate) const FACET_SENDER: u8 = 2;
pub(crate) const FACET_MONTH: u8 = 4;
pub(crate) const FACET_ALL: u8 = FACET_ROOM | FACET_SENDER | FACET_MONTH;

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

fn merge_u64_map(
    target: &mut BTreeMap<u64, usize>,
    pairs: Vec<(u64, u64)>,
) -> tantivy::Result<()> {
    for (k, count) in pairs {
        let count_usize = usize::try_from(count).map_err(|_| {
            TantivyError::InternalError("facet count overflowed usize".to_string())
        })?;
        let entry = target.entry(k).or_insert(0);
        *entry = entry
            .checked_add(count_usize)
            .ok_or_else(|| TantivyError::InternalError("facet count overflow".to_string()))?;
    }
    Ok(())
}

fn merge_month_map(
    target: &mut BTreeMap<String, usize>,
    pairs: Vec<(i32, u64)>,
) -> tantivy::Result<()> {
    for (ym, count) in pairs {
        let count_usize = usize::try_from(count).map_err(|_| {
            TantivyError::InternalError("month facet count overflowed usize".to_string())
        })?;
        let key = format_month_key(ym);
        let entry = target.entry(key).or_insert(0);
        *entry = entry
            .checked_add(count_usize)
            .ok_or_else(|| TantivyError::InternalError("month facet count overflow".to_string()))?;
    }
    Ok(())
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
    merge_u64_map(facets, room_pairs)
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
    eligible_total: u64,
    room_pairs: Vec<(u64, u64)>,
    sender_pairs: Vec<(u64, u64)>,
    month_pairs: Vec<(i32, u64)>,
    winners: Vec<ChronoWinner>,
}

/// No-score collector returning exact totals, requested room/sender/month facets, and deterministic
/// chronological top-K hits ordered descending by `(event_time, timeline_order, root_key)`.
pub struct ChronologicalFacetCollector {
    pub before_key: Option<(i64, i64, u64)>,
    pub facet_mask: u8,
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
            facet_mask: FACET_ALL,
            limit,
            fixed_room,
            max_dense_slots: max_dense_slots_for_query(dense_budget_bytes, num_segments),
        }
    }
}

pub struct ChronologicalSegmentCollector {
    before_key: Option<(i64, i64, u64)>,
    limit: usize,
    want_month: bool,
    room_col: Option<Column<u64>>,
    sender_col: Option<Column<u64>>,
    time_col: Option<Column<i64>>,
    order_col: Column<i64>,
    key_col: Column<u64>,
    version_col: Column<u64>,
    counter: Option<RoomCounter>,
    sender_counts: HashMap<u64, u32, BuildFxHasher>,
    month_counts: HashMap<i32, u32, BuildFxHasher>,
    total: u64,
    eligible_total: u64,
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
        let want_room = (self.facet_mask & FACET_ROOM) != 0;
        let want_sender = (self.facet_mask & FACET_SENDER) != 0;
        let want_month = (self.facet_mask & FACET_MONTH) != 0;

        let (room_col, counter) = if want_room {
            let col = ff.u64(FIELD_ROOM_ORD)?;
            let ctr = RoomCounter::new(
                self.fixed_room,
                &col,
                reader.num_docs() > 0,
                self.max_dense_slots,
            );
            (Some(col), Some(ctr))
        } else {
            (None, None)
        };
        let sender_col = if want_sender {
            Some(ff.u64(FIELD_SENDER_ORD)?)
        } else {
            None
        };
        let time_col = if want_month || self.limit > 0 {
            Some(ff.i64(FIELD_EVENT_TIME)?)
        } else {
            None
        };
        let order_col = ff.i64(FIELD_TIMELINE_ORDER)?;
        let key_col = ff.u64(FIELD_ROOT_KEY)?;
        let version_col = ff.u64(FIELD_SEARCH_VERSION)?;

        Ok(ChronologicalSegmentCollector {
            before_key: self.before_key,
            limit: self.limit,
            want_month,
            room_col,
            sender_col,
            time_col,
            order_col,
            key_col,
            version_col,
            counter,
            sender_counts: HashMap::with_hasher(BuildFxHasher),
            month_counts: HashMap::with_hasher(BuildFxHasher),
            total: 0,
            eligible_total: 0,
            heap: BinaryHeap::with_capacity(self.limit),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<ChronoSegmentFruit>) -> tantivy::Result<Results> {
        let mut total = 0usize;
        let mut eligible_total = 0u64;
        let mut facets = BTreeMap::new();
        let mut sender_facets = BTreeMap::new();
        let mut month_facets = BTreeMap::new();
        let mut all_winners = Vec::with_capacity(self.limit.saturating_mul(segment_fruits.len()));

        for fruit in segment_fruits {
            eligible_total = eligible_total.saturating_add(fruit.eligible_total);
            merge_facets(&mut total, &mut facets, fruit.total, fruit.room_pairs)?;
            merge_u64_map(&mut sender_facets, fruit.sender_pairs)?;
            merge_month_map(&mut month_facets, fruit.month_pairs)?;
            all_winners.extend(fruit.winners);
        }

        all_winners.sort_unstable_by(|a, b| {
            b.time
                .cmp(&a.time)
                .then_with(|| b.order.cmp(&a.order))
                .then_with(|| b.key.cmp(&a.key))
        });
        all_winners.truncate(self.limit);

        let next_cursor = if self.limit > 0 && eligible_total > all_winners.len() as u64 {
            all_winners
                .last()
                .map(|w| format!("c:{}:{}:{}", w.time, w.order, w.key))
        } else {
            None
        };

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
            sender_facets,
            month_facets,
            hits,
            next_cursor,
        })
    }
}

impl SegmentCollector for ChronologicalSegmentCollector {
    type Fruit = ChronoSegmentFruit;

    #[inline]
    fn collect(&mut self, doc: DocId, _score: Score) {
        self.total += 1;
        if let (Some(counter), Some(room_col)) = (&mut self.counter, &self.room_col) {
            counter.record(doc, room_col);
        }
        if let Some(sender_col) = &self.sender_col {
            if let Some(sender) = sender_col.first(doc) {
                *self.sender_counts.entry(sender).or_insert(0) += 1;
            }
        }
        let time = if let Some(time_col) = &self.time_col {
            let t = time_col.first(doc).unwrap_or(i64::MIN);
            if self.want_month {
                if let Some(ym) = unix_secs_to_month_key(t) {
                    *self.month_counts.entry(ym).or_insert(0) += 1;
                }
            }
            t
        } else {
            i64::MIN
        };

        if self.limit == 0 {
            return;
        }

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
        self.eligible_total += 1;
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
            eligible_total: self.eligible_total,
            room_pairs: self
                .counter
                .map(RoomCounter::into_pairs)
                .unwrap_or_default(),
            sender_pairs: self
                .sender_counts
                .into_iter()
                .map(|(k, c)| (k, u64::from(c)))
                .collect(),
            month_pairs: self
                .month_counts
                .into_iter()
                .map(|(k, c)| (k, u64::from(c)))
                .collect(),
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
    eligible_total: u64,
    room_pairs: Vec<(u64, u64)>,
    sender_pairs: Vec<(u64, u64)>,
    month_pairs: Vec<(i32, u64)>,
    winners: Vec<RelWinner>,
}

/// Relevance collector returning exact totals, requested room/sender/month facets, and top-K hits ordered
/// descending by `(score, event_time, timeline_order, root_key)`.
pub struct RelevanceFacetCollector {
    pub before_rel: Option<(u32, i64, i64, u64)>,
    pub facet_mask: u8,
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
            before_rel: None,
            facet_mask: FACET_ALL,
            limit,
            fixed_room,
            max_dense_slots: max_dense_slots_for_query(dense_budget_bytes, num_segments),
        }
    }
}

pub struct RelevanceSegmentCollector {
    before_rel: Option<(OrderedScore, i64, i64, u64)>,
    limit: usize,
    want_month: bool,
    room_col: Option<Column<u64>>,
    sender_col: Option<Column<u64>>,
    time_col: Option<Column<i64>>,
    order_col: Column<i64>,
    key_col: Column<u64>,
    version_col: Column<u64>,
    counter: Option<RoomCounter>,
    sender_counts: HashMap<u64, u32, BuildFxHasher>,
    month_counts: HashMap<i32, u32, BuildFxHasher>,
    total: u64,
    eligible_total: u64,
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
        let want_room = (self.facet_mask & FACET_ROOM) != 0;
        let want_sender = (self.facet_mask & FACET_SENDER) != 0;
        let want_month = (self.facet_mask & FACET_MONTH) != 0;

        let (room_col, counter) = if want_room {
            let col = ff.u64(FIELD_ROOM_ORD)?;
            let ctr = RoomCounter::new(
                self.fixed_room,
                &col,
                reader.num_docs() > 0,
                self.max_dense_slots,
            );
            (Some(col), Some(ctr))
        } else {
            (None, None)
        };
        let sender_col = if want_sender {
            Some(ff.u64(FIELD_SENDER_ORD)?)
        } else {
            None
        };
        let time_col = if want_month || self.limit > 0 {
            Some(ff.i64(FIELD_EVENT_TIME)?)
        } else {
            None
        };
        let order_col = ff.i64(FIELD_TIMELINE_ORDER)?;
        let key_col = ff.u64(FIELD_ROOT_KEY)?;
        let version_col = ff.u64(FIELD_SEARCH_VERSION)?;

        Ok(RelevanceSegmentCollector {
            before_rel: self
                .before_rel
                .map(|(sb, t, o, k)| (OrderedScore(f32::from_bits(sb)), t, o, k)),
            limit: self.limit,
            want_month,
            room_col,
            sender_col,
            time_col,
            order_col,
            key_col,
            version_col,
            counter,
            sender_counts: HashMap::with_hasher(BuildFxHasher),
            month_counts: HashMap::with_hasher(BuildFxHasher),
            total: 0,
            eligible_total: 0,
            heap: BinaryHeap::with_capacity(self.limit),
        })
    }

    fn requires_scoring(&self) -> bool {
        true
    }

    fn merge_fruits(&self, segment_fruits: Vec<RelSegmentFruit>) -> tantivy::Result<Results> {
        let mut total = 0usize;
        let mut eligible_total = 0u64;
        let mut facets = BTreeMap::new();
        let mut sender_facets = BTreeMap::new();
        let mut month_facets = BTreeMap::new();
        let mut all_winners = Vec::with_capacity(self.limit.saturating_mul(segment_fruits.len()));

        for fruit in segment_fruits {
            eligible_total = eligible_total.saturating_add(fruit.eligible_total);
            merge_facets(&mut total, &mut facets, fruit.total, fruit.room_pairs)?;
            merge_u64_map(&mut sender_facets, fruit.sender_pairs)?;
            merge_month_map(&mut month_facets, fruit.month_pairs)?;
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

        let next_cursor = if self.limit > 0 && eligible_total > all_winners.len() as u64 {
            all_winners.last().map(|w| {
                format!(
                    "r:{}:{}:{}:{}",
                    w.score.canonical().to_bits(),
                    w.time,
                    w.order,
                    w.key
                )
            })
        } else {
            None
        };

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
            sender_facets,
            month_facets,
            hits,
            next_cursor,
        })
    }
}

impl SegmentCollector for RelevanceSegmentCollector {
    type Fruit = RelSegmentFruit;

    #[inline]
    fn collect(&mut self, doc: DocId, score: Score) {
        self.total += 1;
        if let (Some(counter), Some(room_col)) = (&mut self.counter, &self.room_col) {
            counter.record(doc, room_col);
        }
        if let Some(sender_col) = &self.sender_col {
            if let Some(sender) = sender_col.first(doc) {
                *self.sender_counts.entry(sender).or_insert(0) += 1;
            }
        }
        let time = if let Some(time_col) = &self.time_col {
            let t = time_col.first(doc).unwrap_or(i64::MIN);
            if self.want_month {
                if let Some(ym) = unix_secs_to_month_key(t) {
                    *self.month_counts.entry(ym).or_insert(0) += 1;
                }
            }
            t
        } else {
            i64::MIN
        };

        if self.limit == 0 {
            return;
        }

        let score = OrderedScore(score);
        if let Some((bs, bt, bo, bk)) = self.before_rel {
            match score.cmp(&bs) {
                Ordering::Greater => return,
                Ordering::Equal => {
                    let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                    let key = self.key_col.first(doc).unwrap_or(0);
                    if (time, order, key) >= (bt, bo, bk) {
                        return;
                    }
                }
                Ordering::Less => {}
            }
        }
        self.eligible_total += 1;
        if self.heap.len() < self.limit {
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
            eligible_total: self.eligible_total,
            room_pairs: self
                .counter
                .map(RoomCounter::into_pairs)
                .unwrap_or_default(),
            sender_pairs: self
                .sender_counts
                .into_iter()
                .map(|(k, c)| (k, u64::from(c)))
                .collect(),
            month_pairs: self
                .month_counts
                .into_iter()
                .map(|(k, c)| (k, u64::from(c)))
                .collect(),
            winners,
        }
    }
}
