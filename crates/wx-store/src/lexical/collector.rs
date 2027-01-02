//! Custom Tantivy collectors for exact per-room/sender/month facets and deterministic bounded
//! top-K retrieval in both chronological and BM25 relevance orders.
//!
//! Both ordering modes share a single `FacetCollector<M: OrderMode>` implementation:
//! - `ChronologicalFacetCollector` disables BM25 scoring (`requires_scoring() == false`) and
//!   orders descending by `(event_time, timeline_order, root_key)`.
//! - `RelevanceFacetCollector` scores positive text clauses (`requires_scoring() == true`) and
//!   orders descending by `(score, event_time, timeline_order, root_key)`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::ops::BitXor;

use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::Column;
use tantivy::{DocId, Score, SegmentOrdinal, SegmentReader, TantivyError};

use super::schema::{
    FIELD_EVENT_TIME, FIELD_KIND_MASK, FIELD_ROOM_ORD, FIELD_ROOT_KEY, FIELD_SEARCH_VERSION,
    FIELD_SENDER_ORD, FIELD_TIMELINE_ORDER,
};
use super::{Hit, Results};

/// Clamp a client timezone offset in minutes to `[-840, 840]` (UTC-14..UTC+14)
/// and convert it to seconds.
#[inline]
pub(crate) fn clamp_tz_secs(tz_offset_mins: i32) -> i64 {
    i64::from(tz_offset_mins.clamp(-840, 840)) * 60
}

/// Convert Unix seconds shifted by `tz_secs` to an integer civil day key (days since 1970-01-01).
/// Rejects the `i64::MIN` unknown-timestamp sentinel and out-of-range Gregorian timestamps.
#[inline]
pub(crate) fn unix_secs_to_day_key(ts: i64, tz_secs: i64) -> Option<i32> {
    if ts == i64::MIN {
        return None;
    }
    let local = ts.saturating_add(tz_secs);
    if !(-62_135_596_800..=253_402_300_799).contains(&local) {
        return None;
    }
    Some(local.div_euclid(86_400) as i32)
}

/// Convert days since Unix epoch (1970-01-01) to Gregorian `(year, month, day)`.
/// Uses Howard Hinnant's civil-from-days algorithm (exact across Gregorian calendar).
#[inline]
pub(crate) fn civil_from_day_key(day_num: i32) -> (i32, u32, u32) {
    let z = i64::from(day_num) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m, d)
}

/// Convert Unix seconds shifted by `tz_secs` to a `YYYY-MM` integer key for month histogram faceting.
#[inline]
pub(crate) fn unix_secs_to_month_key_with_tz(ts: i64, tz_secs: i64) -> Option<i32> {
    let day_num = unix_secs_to_day_key(ts, tz_secs)?;
    let (year, month, _) = civil_from_day_key(day_num);
    Some(year * 12 + (month as i32 - 1))
}

/// Convert Unix seconds to UTC `YYYY-MM` key for month histogram faceting.
#[allow(dead_code)]
#[inline]
pub(crate) fn unix_secs_to_month_key(ts: i64) -> Option<i32> {
    unix_secs_to_month_key_with_tz(ts, 0)
}

#[inline]
pub(crate) fn format_month_key(ym: i32) -> String {
    let year = ym.div_euclid(12);
    let month = ym.rem_euclid(12) + 1;
    format!("{year:04}-{month:02}")
}

#[inline]
pub(crate) fn format_day_key(day_num: i32) -> String {
    let (year, month, day) = civil_from_day_key(day_num);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Bitmask flags controlling which facet dimensions a collector computes.
pub(crate) const FACET_NONE: u8 = 0;
pub(crate) const FACET_ROOM: u8 = 1;
pub(crate) const FACET_SENDER: u8 = 2;
pub(crate) const FACET_MONTH: u8 = 4;
pub(crate) const FACET_KIND: u8 = 8;
pub(crate) const FACET_DAY: u8 = 16;
pub(crate) const FACET_ALL: u8 =
    FACET_ROOM | FACET_SENDER | FACET_MONTH | FACET_KIND | FACET_DAY;

/// Fast non-cryptographic hasher for `u64`/`i32` facet keys.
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

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.write_u64(i as u64);
    }
}

/// Per-segment exact room counter (single-room fast path or FxHash sparse map).
enum RoomCounter {
    Single {
        room: u64,
        count: u32,
    },
    Sparse {
        counts: HashMap<u64, u32, BuildFxHasher>,
    },
}

impl RoomCounter {
    fn new(fixed_room: Option<u64>) -> Self {
        match fixed_room {
            Some(room) => RoomCounter::Single { room, count: 0 },
            None => RoomCounter::Sparse {
                counts: HashMap::with_hasher(BuildFxHasher),
            },
        }
    }

    #[inline]
    fn record(&mut self, doc: DocId, room_col: &Column<u64>) {
        match self {
            RoomCounter::Single { count, .. } => {
                *count += 1;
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
            RoomCounter::Sparse { counts } => counts
                .into_iter()
                .filter(|&(_, c)| c > 0)
                .map(|(r, c)| (r, u64::from(c)))
                .collect(),
        }
    }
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

fn merge_i32_map(
    target: &mut BTreeMap<i32, usize>,
    pairs: Vec<(i32, u64)>,
) -> tantivy::Result<()> {
    for (k, count) in pairs {
        let count_usize = usize::try_from(count).map_err(|_| {
            TantivyError::InternalError("day facet count overflowed usize".to_string())
        })?;
        let entry = target.entry(k).or_insert(0);
        *entry = entry
            .checked_add(count_usize)
            .ok_or_else(|| TantivyError::InternalError("day facet count overflow".to_string()))?;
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

#[derive(Debug, Clone, Copy)]
pub struct OrderedScore(f32);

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
pub struct RankedCandidate<S: Copy + Ord> {
    score: S,
    time: i64,
    order: i64,
    key: u64,
    doc: DocId,
}

impl<S: Copy + Ord> Ord for RankedCandidate<S> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| self.time.cmp(&other.time))
            .then_with(|| self.order.cmp(&other.order))
            .then_with(|| self.key.cmp(&other.key))
    }
}

impl<S: Copy + Ord> PartialOrd for RankedCandidate<S> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RankedWinner<S: Copy + Ord> {
    score: S,
    time: i64,
    order: i64,
    key: u64,
    version: u64,
}

/// Strategy parameterizing ranking, cursor filtering, and cursor formatting for `FacetCollector`.
pub trait OrderMode: Copy + Sync + Send + 'static {
    type ScoreKey: Copy + Ord + Send + Sync + 'static;
    type Boundary: Copy + Send + Sync + 'static;

    const REQUIRES_SCORING: bool;

    fn score_key(score: Score) -> Self::ScoreKey;
    /// Quick pre-check using only `(score_key, time)` before reading `order`/`key` fast fields.
    /// Returns `Some(true)` if definitely rejected (>= boundary), `Some(false)` if definitely
    /// eligible (< boundary), or `None` when `order`/`key` tie-breakers must be inspected.
    fn boundary_quick_reject(
        boundary: Self::Boundary,
        score: Self::ScoreKey,
        time: i64,
    ) -> Option<bool>;
    fn boundary_rejects_full(
        boundary: Self::Boundary,
        score: Self::ScoreKey,
        time: i64,
        order: i64,
        key: u64,
    ) -> bool;
    fn format_cursor(w: &RankedWinner<Self::ScoreKey>) -> String;
}

#[derive(Clone, Copy)]
pub struct ChronoMode;

impl OrderMode for ChronoMode {
    type ScoreKey = ();
    type Boundary = (i64, i64, u64);

    const REQUIRES_SCORING: bool = false;

    #[inline]
    fn score_key(_score: Score) {}

    #[inline]
    fn boundary_quick_reject(boundary: Self::Boundary, _score: (), time: i64) -> Option<bool> {
        match time.cmp(&boundary.0) {
            Ordering::Greater => Some(true),
            Ordering::Less => Some(false),
            Ordering::Equal => None,
        }
    }

    #[inline]
    fn boundary_rejects_full(
        boundary: Self::Boundary,
        _score: (),
        time: i64,
        order: i64,
        key: u64,
    ) -> bool {
        (time, order, key) >= boundary
    }

    fn format_cursor(w: &RankedWinner<()>) -> String {
        format!("c:{}:{}:{}", w.time, w.order, w.key)
    }
}

#[derive(Clone, Copy)]
pub struct RelevanceMode;

impl OrderMode for RelevanceMode {
    type ScoreKey = OrderedScore;
    type Boundary = (u32, i64, i64, u64);

    const REQUIRES_SCORING: bool = true;

    #[inline]
    fn score_key(score: Score) -> OrderedScore {
        OrderedScore(score)
    }

    #[inline]
    fn boundary_quick_reject(
        boundary: Self::Boundary,
        score: OrderedScore,
        time: i64,
    ) -> Option<bool> {
        let b_score = OrderedScore(f32::from_bits(boundary.0));
        match score.cmp(&b_score).then_with(|| time.cmp(&boundary.1)) {
            Ordering::Greater => Some(true),
            Ordering::Less => Some(false),
            Ordering::Equal => None,
        }
    }

    #[inline]
    fn boundary_rejects_full(
        boundary: Self::Boundary,
        score: OrderedScore,
        time: i64,
        order: i64,
        key: u64,
    ) -> bool {
        let b_score = OrderedScore(f32::from_bits(boundary.0));
        score
            .cmp(&b_score)
            .then_with(|| time.cmp(&boundary.1))
            .then_with(|| order.cmp(&boundary.2))
            .then_with(|| key.cmp(&boundary.3))
            != Ordering::Less
    }

    fn format_cursor(w: &RankedWinner<OrderedScore>) -> String {
        format!(
            "r:{:08x}:{}:{}:{}",
            w.score.canonical().to_bits(),
            w.time,
            w.order,
            w.key
        )
    }
}

pub struct SegmentFruit<M: OrderMode> {
    total: u64,
    eligible_total: u64,
    room_pairs: Vec<(u64, u64)>,
    sender_pairs: Vec<(u64, u64)>,
    month_pairs: Vec<(i32, u64)>,
    day_pairs: Vec<(i32, u64)>,
    single_kind_counts: [u64; 5],
    multi_kind_mask: u8,
    winners: Vec<RankedWinner<M::ScoreKey>>,
}

/// Hard upper bound on per-query top-K items retained by `FacetCollector`.
const MAX_COLLECTOR_LIMIT: usize = 10_000;

/// Cap on initial heap / winner-buffer pre-allocation so large `limit` values cannot
/// trigger upfront capacity-overflow panics or OOM aborts on small segments.
const MAX_COLLECTOR_PREALLOC_CAPACITY: usize = 4_096;

/// Unified exact-facet + deterministic bounded top-K collector parameterized by [`OrderMode`].
pub struct FacetCollector<M: OrderMode> {
    pub boundary: Option<M::Boundary>,
    pub facet_mask: u8,
    pub tz_offset_mins: i32,
    limit: usize,
    fixed_room: Option<u64>,
}

pub type ChronologicalFacetCollector = FacetCollector<ChronoMode>;
pub type RelevanceFacetCollector = FacetCollector<RelevanceMode>;

impl<M: OrderMode> FacetCollector<M> {
    pub fn new(limit: usize, fixed_room: Option<u64>) -> Self {
        Self {
            boundary: None,
            facet_mask: FACET_ALL,
            tz_offset_mins: 0,
            limit: limit.min(MAX_COLLECTOR_LIMIT),
            fixed_room,
        }
    }
}

pub struct FacetSegmentCollector<M: OrderMode> {
    boundary: Option<M::Boundary>,
    limit: usize,
    want_month: bool,
    want_day: bool,
    tz_secs: i64,
    room_col: Option<Column<u64>>,
    sender_col: Option<Column<u64>>,
    time_col: Option<Column<i64>>,
    kind_mask_col: Option<Column<u64>>,
    order_col: Column<i64>,
    key_col: Column<u64>,
    version_col: Column<u64>,
    counter: Option<RoomCounter>,
    sender_counts: HashMap<u64, u32, BuildFxHasher>,
    month_counts: HashMap<i32, u32, BuildFxHasher>,
    day_counts: HashMap<i32, u32, BuildFxHasher>,
    single_kind_counts: [u64; 5],
    multi_kind_mask: u8,
    total: u64,
    eligible_total: u64,
    heap: BinaryHeap<Reverse<RankedCandidate<M::ScoreKey>>>,
}

impl<M: OrderMode> Collector for FacetCollector<M> {
    type Fruit = Results;
    type Child = FacetSegmentCollector<M>;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let ff = reader.fast_fields();
        let want_room = (self.facet_mask & FACET_ROOM) != 0;
        let want_sender = (self.facet_mask & FACET_SENDER) != 0;
        let want_month = (self.facet_mask & FACET_MONTH) != 0;
        let want_day = (self.facet_mask & FACET_DAY) != 0;
        let want_kind = (self.facet_mask & FACET_KIND) != 0;

        let (room_col, counter) = if want_room {
            (Some(ff.u64(FIELD_ROOM_ORD)?), Some(RoomCounter::new(self.fixed_room)))
        } else {
            (None, None)
        };
        let sender_col = if want_sender {
            Some(ff.u64(FIELD_SENDER_ORD)?)
        } else {
            None
        };
        let time_col = if want_month || want_day || self.limit > 0 {
            Some(ff.i64(FIELD_EVENT_TIME)?)
        } else {
            None
        };
        let kind_mask_col = if want_kind {
            Some(ff.u64(FIELD_KIND_MASK)?)
        } else {
            None
        };

        let prealloc = self
            .limit
            .min(reader.num_docs() as usize)
            .min(MAX_COLLECTOR_PREALLOC_CAPACITY);

        Ok(FacetSegmentCollector {
            boundary: self.boundary,
            limit: self.limit,
            want_month,
            want_day,
            tz_secs: clamp_tz_secs(self.tz_offset_mins),
            room_col,
            sender_col,
            time_col,
            kind_mask_col,
            order_col: ff.i64(FIELD_TIMELINE_ORDER)?,
            key_col: ff.u64(FIELD_ROOT_KEY)?,
            version_col: ff.u64(FIELD_SEARCH_VERSION)?,
            counter,
            sender_counts: HashMap::with_hasher(BuildFxHasher),
            month_counts: HashMap::with_hasher(BuildFxHasher),
            day_counts: HashMap::with_hasher(BuildFxHasher),
            single_kind_counts: [0; 5],
            multi_kind_mask: 0,
            total: 0,
            eligible_total: 0,
            heap: BinaryHeap::with_capacity(prealloc),
        })
    }

    fn requires_scoring(&self) -> bool {
        M::REQUIRES_SCORING
    }

    fn merge_fruits(&self, segment_fruits: Vec<SegmentFruit<M>>) -> tantivy::Result<Results> {
        let want_month = (self.facet_mask & FACET_MONTH) != 0;
        let want_day = (self.facet_mask & FACET_DAY) != 0;
        let mut total = 0usize;
        let mut eligible_total = 0u64;
        let mut facets = BTreeMap::new();
        let mut sender_facets = BTreeMap::new();
        let mut month_facets = BTreeMap::new();
        let mut day_facets = BTreeMap::new();
        let mut merged_day_counts: BTreeMap<i32, usize> = BTreeMap::new();
        let mut single_kind_counts = [0u64; 5];
        let mut multi_kind_mask = 0u8;
        let total_winners: usize = segment_fruits
            .iter()
            .fold(0usize, |acc, f| acc.saturating_add(f.winners.len()));
        let mut all_winners =
            Vec::with_capacity(total_winners.min(MAX_COLLECTOR_PREALLOC_CAPACITY));

        for fruit in segment_fruits {
            eligible_total = eligible_total.saturating_add(fruit.eligible_total);
            merge_facets(&mut total, &mut facets, fruit.total, fruit.room_pairs)?;
            merge_u64_map(&mut sender_facets, fruit.sender_pairs)?;
            if want_day {
                merge_i32_map(&mut merged_day_counts, fruit.day_pairs)?;
            } else if want_month {
                merge_month_map(&mut month_facets, fruit.month_pairs)?;
            }
            for (dst, src) in single_kind_counts.iter_mut().zip(fruit.single_kind_counts) {
                *dst = dst.saturating_add(src);
            }
            multi_kind_mask |= fruit.multi_kind_mask;
            all_winners.extend(fruit.winners);
        }

        if want_day {
            let mut month_totals: BTreeMap<(i32, u32), usize> = BTreeMap::new();
            for (day_num, count) in merged_day_counts {
                let (year, month, day) = civil_from_day_key(day_num);
                day_facets.insert(format!("{year:04}-{month:02}-{day:02}"), count);
                if want_month {
                    let entry = month_totals.entry((year, month)).or_insert(0);
                    *entry = entry.checked_add(count).ok_or_else(|| {
                        TantivyError::InternalError("month facet count overflow".to_string())
                    })?;
                }
            }
            if want_month {
                for ((year, month), count) in month_totals {
                    month_facets.insert(format!("{year:04}-{month:02}"), count);
                }
            }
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
            all_winners.last().map(M::format_cursor)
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
            day_facets,
            single_kind_counts,
            multi_kind_mask,
            hits,
            next_cursor,
        })
    }
}

impl<M: OrderMode> SegmentCollector for FacetSegmentCollector<M> {
    type Fruit = SegmentFruit<M>;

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
        if let Some(kind_mask_col) = &self.kind_mask_col {
            if let Some(km) = kind_mask_col.first(doc) {
                let km = km & 0x1F;
                if km.count_ones() == 1 {
                    self.single_kind_counts[km.trailing_zeros() as usize] += 1;
                } else if km > 0 {
                    self.multi_kind_mask |= km as u8;
                }
            }
        }
        let time = if let Some(time_col) = &self.time_col {
            let t = time_col.first(doc).unwrap_or(i64::MIN);
            if self.want_day {
                if let Some(day_num) = unix_secs_to_day_key(t, self.tz_secs) {
                    *self.day_counts.entry(day_num).or_insert(0) += 1;
                }
            } else if self.want_month {
                if let Some(ym) = unix_secs_to_month_key_with_tz(t, self.tz_secs) {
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

        let sk = M::score_key(score);

        // Continuation constrains winners, never the total or facet histograms.
        if let Some(boundary) = self.boundary {
            match M::boundary_quick_reject(boundary, sk, time) {
                Some(true) => return,
                Some(false) => {}
                None => {
                    let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                    let key = self.key_col.first(doc).unwrap_or(0);
                    if M::boundary_rejects_full(boundary, sk, time, order, key) {
                        return;
                    }
                }
            }
        }

        self.eligible_total += 1;
        if self.heap.len() < self.limit {
            let order = self.order_col.first(doc).unwrap_or(i64::MIN);
            let key = self.key_col.first(doc).unwrap_or(0);
            self.heap.push(Reverse(RankedCandidate {
                score: sk,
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
        match sk.cmp(&worst.score).then_with(|| time.cmp(&worst.time)) {
            Ordering::Less => return,
            Ordering::Greater => {
                let order = self.order_col.first(doc).unwrap_or(i64::MIN);
                let key = self.key_col.first(doc).unwrap_or(0);
                if let Some(mut slot) = self.heap.peek_mut() {
                    slot.0 = RankedCandidate {
                        score: sk,
                        time,
                        order,
                        key,
                        doc,
                    };
                }
                return;
            }
            Ordering::Equal => {}
        }

        let order = self.order_col.first(doc).unwrap_or(i64::MIN);
        if order < worst.order {
            return;
        }
        let key = self.key_col.first(doc).unwrap_or(0);
        if order == worst.order && key <= worst.key {
            return;
        }

        if let Some(mut slot) = self.heap.peek_mut() {
            slot.0 = RankedCandidate {
                score: sk,
                time,
                order,
                key,
                doc,
            };
        }
    }

    fn harvest(self) -> SegmentFruit<M> {
        let winners = self
            .heap
            .into_iter()
            .map(|Reverse(c)| RankedWinner {
                score: c.score,
                time: c.time,
                order: c.order,
                key: c.key,
                version: self.version_col.first(c.doc).unwrap_or(0),
            })
            .collect();

        SegmentFruit {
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
            day_pairs: self
                .day_counts
                .into_iter()
                .map(|(k, c)| (k, u64::from(c)))
                .collect(),
            single_kind_counts: self.single_kind_counts,
            multi_kind_mask: self.multi_kind_mask,
            winners,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facet_collector_clamps_extreme_limit_without_oom_or_panic() {
        let chrono = ChronologicalFacetCollector::new(usize::MAX, None);
        assert_eq!(chrono.limit, MAX_COLLECTOR_LIMIT);
        let rel = RelevanceFacetCollector::new(usize::MAX, Some(42));
        assert_eq!(rel.limit, MAX_COLLECTOR_LIMIT);

        // Merging empty segment fruits with a clamped limit must never overflow capacity.
        let res = chrono.merge_fruits(Vec::new()).unwrap();
        assert_eq!(res.total, 0);
        assert!(res.hits.is_empty());
    }
}
