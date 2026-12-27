//! In-memory singleflight caches and invalidation helpers on `WebState`.
use super::*;

const MEDIA_SENDERS_CACHE_CAP: usize = 256;
const ARTICLE_HTML_LRU_CAP: usize = 64;
const SEARCH_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(5);
const TANTIVY_FLUSH_DIRTY_THRESHOLD: usize = 200;

#[cfg(feature = "ledger")]
pub(super) struct CachedLedger {
    fingerprint: (i64, i64, i64),
    report: Arc<wx_ledger::Report>,
}

pub(super) type ContactDisplayMap = HashMap<String, (String, Option<String>)>;

/// Zero-copy view of `ContactIndex::display_map()` so handlers share the single `ContactIndex`
/// cache instead of maintaining a redundant second `contacts` full-table cache.
pub(super) struct ContactDisplayRef(Arc<ContactIndex>);

impl std::ops::Deref for ContactDisplayRef {
    type Target = ContactDisplayMap;
    fn deref(&self) -> &Self::Target {
        self.0.display_map()
    }
}

pub(super) type CachedMediaSenders = (i64, i64, Arc<crate::db::RoomMediaSendersPage>);

type ArticleHtmlLruEntry = ((i64, i64), (String, usize));

/// Small in-memory LRU cache for sanitized offline article HTML `(article_id, updated_ms) -> (safe_html, missing_images)`.
pub(super) struct ArticleHtmlLru {
    entries: Mutex<VecDeque<ArticleHtmlLruEntry>>,
}

impl ArticleHtmlLru {
    pub(super) fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(ARTICLE_HTML_LRU_CAP)),
        }
    }

    pub(super) fn get(&self, key: (i64, i64)) -> Option<(String, usize)> {
        let mut guard = self.entries.lock().expect("article_html_cache lock");
        let pos = guard.iter().position(|(k, _)| *k == key)?;
        let item = guard.remove(pos)?;
        let val = item.1.clone();
        guard.push_back(item);
        Some(val)
    }

    pub(super) fn put(&self, key: (i64, i64), safe_html: String, missing_images: usize) {
        let mut guard = self.entries.lock().expect("article_html_cache lock");
        if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
            guard.remove(pos);
        } else if guard.len() >= ARTICLE_HTML_LRU_CAP {
            guard.pop_front();
        }
        guard.push_back((key, (safe_html, missing_images)));
    }
}

pub(super) struct CachedTransferEntry {
    pub(super) row: crate::db::TransferRow,
    pub(super) direction: &'static str,
    pub(super) payer_is_self: bool,
    pub(super) receiver_is_self: bool,
    pub(super) amount_cents: Option<i64>,
    pub(super) currency: String,
    pub(super) room_title: Option<String>,
    pub(super) payer_name: Option<String>,
    pub(super) receiver_name: Option<String>,
    pub(super) counterpart_name: Option<String>,
    pub(super) status_text: String,
    /// Precomputed lowercase haystack across room, payer, receiver, counterpart, memo, and amount.
    pub(super) search_haystack: String,
}

pub(super) struct CachedTransfers {
    fingerprint: (i64, i64),
    contact_ms: i64,
    self_wxid: Option<String>,
    entries: Arc<Vec<CachedTransferEntry>>,
}

impl WebState {
    pub(super) fn should_flush_search_now(&self, added_records: usize, force_flush: bool) -> bool {
        if added_records == 0 {
            return false;
        }
        let pending = self
            .dirty_pending
            .fetch_add(added_records, Ordering::AcqRel)
            + added_records;
        if force_flush
            || self.search_flush_interval.is_zero()
            || pending >= TANTIVY_FLUSH_DIRTY_THRESHOLD
        {
            return true;
        }
        let last = self
            .last_search_flush
            .lock()
            .expect("last_search_flush lock");
        last.elapsed() >= self.search_flush_interval
    }

    pub(super) fn mark_search_flushed(&self) {
        self.dirty_pending.store(0, Ordering::Release);
        *self
            .last_search_flush
            .lock()
            .expect("last_search_flush lock") = Instant::now();
    }

    pub(super) fn upload_lock(&self, sha256: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.upload_locks.lock().expect("upload_locks lock");
        if guard.len() > 512 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        guard
            .entry(sha256.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub(super) fn invalidate_enrich_coverage(&self) {
        if let Some(entry) = self
            .enrich_coverage_cache
            .write()
            .expect("enrich_coverage_cache write")
            .as_mut()
        {
            entry.1 = true;
        }
    }

    /// Compute `StatusSummary` using the separately cached 10-minute `enrich_coverage` tuple when
    /// fresh so routine status refreshes after text syncs complete in ~2ms instead of ~4.5s.
    pub(super) fn compute_status_summary(&self, db: &ArchiveDb) -> Result<crate::db::StatusSummary> {
        const ENRICH_COVERAGE_TTL: Duration = Duration::from_secs(600);
        let cached = {
            let guard = self
                .enrich_coverage_cache
                .read()
                .expect("enrich_coverage_cache read");
            guard
                .as_ref()
                .and_then(|(ts, dirty, cov)| (!dirty && ts.elapsed() < ENRICH_COVERAGE_TTL).then_some(*cov))
        };
        if cached.is_some() {
            return db.status_summary_with_enrich(cached);
        }
        let summary = db.status_summary_with_enrich(None)?;
        *self
            .enrich_coverage_cache
            .write()
            .expect("enrich_coverage_cache write") = Some((
            Instant::now(),
            false,
            (
                summary.ocr_done,
                summary.ocr_total,
                summary.voice_done,
                summary.voice_total,
            ),
        ));
        Ok(summary)
    }

    pub(super) fn spawn_status_refresh(self: &Arc<Self>) {
        if self.status_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let st = Arc::clone(self);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.status_refreshing.store(false, Ordering::Release);
            return;
        };
        handle.spawn(async move {
            let db_res = st.read_db().await;
            let res = match db_res {
                Ok(db) => {
                    let st_bg = Arc::clone(&st);
                    tokio::task::spawn_blocking(move || {
                        st_bg.refresh_search();
                        st_bg.compute_status_summary(&db)
                    })
                    .await
                }
                Err(e) => Ok(Err(e)),
            };
            if let Ok(Ok(v)) = res {
                *st.status_cache.write().expect("status_cache write") =
                    Some((Instant::now(), false, v));
            }
            st.status_refreshing.store(false, Ordering::Release);
        });
    }

    pub(super) fn invalidate_ord_maps(&self) {
        let mut guard = self
            .ord_maps_cache
            .write()
            .expect("ord_maps_cache write lock");
        guard.0 = -1;
        if guard.1.is_complete {
            let mut m = (*guard.1).clone();
            m.is_complete = false;
            guard.1 = Arc::new(m);
        }
    }

    /// Check SQLite `PRAGMA data_version` on a pooled read connection so mutations performed by
    /// external CLI processes (`enrich`, `fetch-articles`, `purge`, `reparse-messages`) invalidate
    /// in-memory caches immediately instead of waiting for TTL expiry.
    pub(super) fn sync_data_version(&self, db: &mut PooledReadDb) {
        if let Ok(dv) = db.data_version() {
            if dv != db.last_data_version {
                db.last_data_version = dv;
                if let Some(entry) = self.status_cache.write().expect("status_cache write").as_mut()
                {
                    entry.1 = true;
                }
                self.invalidate_enrich_coverage();
                self.invalidate_ord_maps();
            }
        }
    }

    pub(super) async fn after_write(self: &Arc<Self>, refresh_search: bool) {
        if let Some(entry) = self.status_cache.write().expect("status_cache write").as_mut() {
            entry.1 = true;
        }
        {
            let mut guard = self
                .self_wxid_cache
                .write()
                .expect("self_wxid_cache write lock");
            if guard.as_ref().is_some_and(|(_, confirmed)| !confirmed) {
                *guard = None;
            }
        }
        self.invalidate_ord_maps();
        if refresh_search {
            let st = Arc::clone(self);
            let _ = tokio::task::spawn_blocking(move || {
                st.force_refresh_search();
                st.force_refresh_vectors();
            })
            .await;
        }
    }

    pub(super) fn refresh_search(&self) {
        self.refresh_search_inner(false);
    }

    pub(super) fn force_refresh_search(&self) {
        self.refresh_search_inner(true);
    }

    pub(super) fn refresh_vectors(&self) {
        self.refresh_vectors_inner(false);
    }

    pub(super) fn force_refresh_vectors(&self) {
        self.refresh_vectors_inner(true);
    }

    fn refresh_vectors_inner(&self, force: bool) {
        if !force {
            let last = self
                .vectors_refreshed_at
                .lock()
                .expect("vectors_refreshed_at lock");
            if last.elapsed() < SEARCH_REFRESH_MIN_INTERVAL {
                return;
            }
        }
        let mut guard = self.vectors.write().expect("vectors write lock");
        match guard.as_mut() {
            Some(r) => {
                if r.refresh().is_err() {
                    *guard =
                        crate::vector::VectorReader::open_if_present(&self.paths, &self.archive_uid)
                            .ok()
                            .flatten();
                }
            }
            None => {
                *guard =
                    crate::vector::VectorReader::open_if_present(&self.paths, &self.archive_uid)
                        .ok()
                        .flatten();
            }
        }
        *self
            .vectors_refreshed_at
            .lock()
            .expect("vectors_refreshed_at lock") = Instant::now();
    }

    pub(super) fn vector_status(&self) -> serde_json::Value {
        self.refresh_vectors();
        let configured = self.embed_client.is_some();
        let guard = self.vectors.read().expect("vectors read lock");
        match guard.as_ref() {
            Some(vr) => {
                let s = vr.status();
                serde_json::json!({
                    "configured": configured,
                    "present": s.present,
                    "model": s.model,
                    "dims": s.dims,
                    "chunk_count": s.chunk_count,
                    "active_chunks": s.active_chunks,
                    "rooms_tracked": s.rooms_tracked,
                    "updated_ms": s.updated_ms,
                })
            }
            None => serde_json::json!({
                "configured": configured,
                "present": false,
                "model": self.embed_client.as_ref().map(|c| c.config().model.as_str()),
                "dims": self.embed_client.as_ref().map(|c| c.config().dims).unwrap_or(crate::vector::DEFAULT_EMBED_DIMS),
                "chunk_count": 0,
                "active_chunks": 0,
                "rooms_tracked": 0,
                "updated_ms": null,
            }),
        }
    }

    /// Encodes `text` into a query embedding when semantic hybrid search is active, a non-empty
    /// vector store exists, and the query contains unquoted terms. Gracefully returns `None` on
    /// timeout or endpoint outage so search falls back to Phase 1 Smart lexical seamlessly.
    pub(super) async fn embed_query_if_ready(
        &self,
        text: &str,
        mode: search::SearchMode,
        relevance: bool,
        same_image: bool,
    ) -> Option<Arc<Vec<f32>>> {
        if mode != search::SearchMode::Smart
            || !relevance
            || same_image
            || text.trim().is_empty()
            || !crate::lexical::query_has_unquoted_clauses(text)
        {
            return None;
        }
        let client = self.embed_client.as_ref()?;
        self.refresh_vectors();
        let has_chunks = self
            .vectors
            .read()
            .expect("vectors read lock")
            .as_ref()
            .is_some_and(|vr| vr.chunk_count() > 0);
        if !has_chunks {
            return None;
        }
        client.embed_query(text).await.ok()
    }

    fn refresh_search_inner(&self, force: bool) {
        if !force {
            let last = self
                .search_refreshed_at
                .lock()
                .expect("search_refreshed_at lock");
            if last.elapsed() < SEARCH_REFRESH_MIN_INTERVAL {
                return;
            }
        }
        let mut guard = self.search.write().expect("search write lock");
        match guard.as_mut() {
            Some(r) => {
                if r.refresh().is_err() {
                    *guard = SearchReader::open(&self.paths, &self.archive_uid).ok();
                }
            }
            None => {
                *guard = SearchReader::open(&self.paths, &self.archive_uid).ok();
            }
        }
        *self
            .search_refreshed_at
            .lock()
            .expect("search_refreshed_at lock") = Instant::now();
    }

    pub(super) fn contacts_latest_ms(db: &ArchiveDb) -> i64 {
        db.conn()
            .query_row(
                "SELECT COALESCE(MAX(updated_ms), 0) FROM contacts",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    pub(super) fn get_contacts(&self, db: &ArchiveDb, latest_ms: Option<i64>) -> Arc<ContactIndex> {
        let latest = latest_ms.unwrap_or_else(|| Self::contacts_latest_ms(db));
        {
            let guard = self.contacts.read().expect("contacts read lock");
            if guard.max_updated_ms() == latest {
                return Arc::clone(&guard);
            }
        }
        // Singleflight reload: serialize concurrent reloaders and re-check after acquiring lock.
        let _sf = self
            .contacts_refreshing
            .lock()
            .expect("contacts_refreshing lock");
        {
            let guard = self.contacts.read().expect("contacts read lock");
            if guard.max_updated_ms() == latest {
                return Arc::clone(&guard);
            }
        }
        if let Ok(reloaded) = ContactIndex::load(db.conn()) {
            let arc = Arc::new(reloaded);
            let mut guard = self.contacts.write().expect("contacts write lock");
            if arc.max_updated_ms() >= guard.max_updated_ms() {
                *guard = Arc::clone(&arc);
            }
            return Arc::clone(&guard);
        }
        Arc::clone(&self.contacts.read().expect("contacts read lock"))
    }

    pub(super) fn cached_room_media_senders(
        &self,
        db: &ArchiveDb,
        room_id: &str,
        kind: &str,
    ) -> Result<Arc<crate::db::RoomMediaSendersPage>> {
        let canonical_kind = match kind {
            "article" => "link",
            other => other,
        };
        let room_last_ts = db.room_last_ts(room_id).unwrap_or(0);
        let contact_ms = Self::contacts_latest_ms(db);
        let key = (room_id.to_string(), canonical_kind.to_string());
        {
            let guard = self
                .media_senders_cache
                .read()
                .expect("media_senders_cache read");
            if let Some((cached_ts, cached_cms, page)) = guard.get(&key) {
                if *cached_ts == room_last_ts && *cached_cms == contact_ms {
                    return Ok(Arc::clone(page));
                }
            }
        }
        // Singleflight reload: serialize concurrent cache misses and re-check before querying DB.
        let _sf = self
            .media_senders_refreshing
            .lock()
            .expect("media_senders_refreshing lock");
        {
            let guard = self
                .media_senders_cache
                .read()
                .expect("media_senders_cache read");
            if let Some((cached_ts, cached_cms, page)) = guard.get(&key) {
                if *cached_ts == room_last_ts && *cached_cms == contact_ms {
                    return Ok(Arc::clone(page));
                }
            }
        }
        let fresh = Arc::new(db.list_room_media_senders(room_id, canonical_kind)?);
        let mut guard = self
            .media_senders_cache
            .write()
            .expect("media_senders_cache write");
        if guard.len() >= MEDIA_SENDERS_CACHE_CAP {
            guard.clear();
        }
        guard.insert(key, (room_last_ts, contact_ms, Arc::clone(&fresh)));
        Ok(fresh)
    }

    pub(super) fn cached_contact_display_map(&self, db: &ArchiveDb) -> ContactDisplayRef {
        ContactDisplayRef(self.get_contacts(db, None))
    }

    pub(super) fn cached_contact_display_map_at(&self, db: &ArchiveDb, latest: i64) -> ContactDisplayRef {
        ContactDisplayRef(self.get_contacts(db, Some(latest)))
    }

    pub(super) fn cached_ord_maps_at(&self, db: &ArchiveDb, latest: i64) -> Arc<search::OrdMaps> {
        {
            let guard = self
                .ord_maps_cache
                .read()
                .expect("ord_maps_cache read lock");
            if guard.0 == latest {
                return Arc::clone(&guard.1);
            }
        }
        let fresh = search::load_ord_maps_fast(db).unwrap_or_default();
        let mut guard = self
            .ord_maps_cache
            .write()
            .expect("ord_maps_cache write lock");
        if guard.0 == latest {
            return Arc::clone(&guard.1);
        }
        // Preserve previously-discovered non-contact ordinals when refreshing on a contacts update.
        let merged = if guard.1.is_complete {
            let mut m = (*guard.1).clone();
            m.room_map.extend(fresh.room_map);
            m.sender_map.extend(fresh.sender_map);
            Arc::new(m)
        } else {
            Arc::new(fresh)
        };
        *guard = (latest, Arc::clone(&merged));
        merged
    }

    pub(super) fn store_complete_ord_maps(&self, latest: i64, full: &search::OrdMaps) {
        let mut guard = self
            .ord_maps_cache
            .write()
            .expect("ord_maps_cache write lock");
        *guard = (latest, Arc::new(full.clone()));
    }

    pub(super) fn cached_self_wxid(&self, db: &ArchiveDb) -> Option<String> {
        {
            let guard = self
                .self_wxid_cache
                .read()
                .expect("self_wxid_cache read lock");
            if let Some((cached, _)) = guard.as_ref() {
                return cached.clone();
            }
        }
        let resolved = db.self_wxid();
        let confirmed = resolved
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id != db.meta().account.trim());
        let mut guard = self
            .self_wxid_cache
            .write()
            .expect("self_wxid_cache write lock");
        *guard = Some((resolved.clone(), confirmed));
        resolved
    }

    pub(super) fn cached_transfers(&self, db: &ArchiveDb) -> Result<Arc<Vec<CachedTransferEntry>>> {
        let contact_ms = Self::contacts_latest_ms(db);
        self.cached_transfers_at(db, contact_ms)
    }

    pub(super) fn cached_transfers_at(
        &self,
        db: &ArchiveDb,
        contact_ms: i64,
    ) -> Result<Arc<Vec<CachedTransferEntry>>> {
        let fp = db.transfers_fingerprint()?;
        let self_wxid = self.cached_self_wxid(db);
        {
            let guard = self
                .transfers_cache
                .read()
                .expect("transfers_cache read lock");
            if let Some(cached) = guard.as_ref() {
                if cached.fingerprint == fp
                    && cached.contact_ms == contact_ms
                    && cached.self_wxid == self_wxid
                {
                    return Ok(Arc::clone(&cached.entries));
                }
            }
        }
        // Singleflight reload: serialize concurrent rebuilds and re-check after acquiring lock.
        let _sf = self
            .transfers_refreshing
            .lock()
            .expect("transfers_refreshing lock");
        {
            let guard = self
                .transfers_cache
                .read()
                .expect("transfers_cache read lock");
            if let Some(cached) = guard.as_ref() {
                if cached.fingerprint == fp
                    && cached.contact_ms == contact_ms
                    && cached.self_wxid == self_wxid
                {
                    return Ok(Arc::clone(&cached.entries));
                }
            }
        }
        let rows = db.list_transfers(50_000)?;
        let cmap = self.cached_contact_display_map_at(db, contact_ms);
        let entries: Vec<CachedTransferEntry> = rows
            .into_iter()
            .map(|t| {
                let (direction, payer_is_self, receiver_is_self) = classify_transfer_direction(
                    &t.kind,
                    t.room_id.as_deref(),
                    t.payer.as_deref(),
                    t.receiver.as_deref(),
                    t.outgoing,
                    self_wxid.as_deref(),
                );
                let is_mine = direction == "out";
                let room_title = t.room_id.as_deref().map(|r| resolve_contact(&cmap, r).0);
                let payer_name = t.payer.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let receiver_name = t.receiver.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let status_text = if t.is_group_split {
                    "群收款".to_string()
                } else {
                    format_transfer_status(&t.kind, t.status_code)
                };
                let counterpart_name = if is_mine {
                    receiver_name.clone().or_else(|| room_title.clone())
                } else {
                    payer_name.clone().or_else(|| room_title.clone())
                };
                let (amount_cents, currency) = parse_amount_cents(t.amount.as_deref());

                // Precompute lowercase searchable text separated by NUL bytes so per-keystroke
                // filtering performs zero heap allocations.
                let mut hay = String::new();
                for s in [
                    room_title.as_deref(),
                    payer_name.as_deref(),
                    receiver_name.as_deref(),
                    counterpart_name.as_deref(),
                    t.memo.as_deref(),
                    t.amount.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !s.is_empty() {
                        if !hay.is_empty() {
                            hay.push('\0');
                        }
                        hay.push_str(&s.to_lowercase());
                    }
                }
                CachedTransferEntry {
                    row: t,
                    direction,
                    payer_is_self,
                    receiver_is_self,
                    amount_cents,
                    currency,
                    room_title,
                    payer_name,
                    receiver_name,
                    counterpart_name,
                    status_text,
                    search_haystack: hay,
                }
            })
            .collect();
        let fresh = Arc::new(entries);
        let mut guard = self
            .transfers_cache
            .write()
            .expect("transfers_cache write lock");
        *guard = Some(CachedTransfers {
            fingerprint: fp,
            contact_ms,
            self_wxid,
            entries: Arc::clone(&fresh),
        });
        Ok(fresh)
    }

    #[cfg(feature = "ledger")]
    pub(super) fn cached_ledger_report(&self, db: &ArchiveDb) -> Result<Arc<wx_ledger::Report>> {
        let fp = db.statements_fingerprint()?;
        {
            let guard = self.ledger_cache.read().expect("ledger_cache read lock");
            if let Some(c) = guard.as_ref() {
                if c.fingerprint == fp {
                    return Ok(Arc::clone(&c.report));
                }
            }
        }
        // Singleflight reload: serialize concurrent LedgerPage requests so reconciliation
        // executes once per statement fingerprint.
        let _sf = self
            .ledger_refreshing
            .lock()
            .expect("ledger_refreshing lock");
        {
            let guard = self.ledger_cache.read().expect("ledger_cache read lock");
            if let Some(c) = guard.as_ref() {
                if c.fingerprint == fp {
                    return Ok(Arc::clone(&c.report));
                }
            }
        }
        let rep = Arc::new(db.ledger_report()?);
        let mut guard = self.ledger_cache.write().expect("ledger_cache write lock");
        *guard = Some(CachedLedger {
            fingerprint: fp,
            report: Arc::clone(&rep),
        });
        Ok(rep)
    }
}
