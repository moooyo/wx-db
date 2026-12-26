import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { AlertTriangle } from 'lucide-preact';
import {
  ApiError,
  apiJson,
  apiPost,
  cachedApiJson,
  fmtShortDate,
  loadRecentSearches,
  monthToUnixRange,
  navigate,
  parseQueryInput,
  pushRecentSearch,
  qs,
  removeRecentSearch,
} from '../lib/api';
import { queryClient, useQuery } from '../lib/query';
import type {
  ArticleSearchResponse,
  BlobRefItem,
  ContextDrawerState,
  DirectoryResponse,
  LedgerEntriesResponse,
  LightboxMedia,
  MomentSearchResponse,
  RoomsPageResponse,
  SameImageDrawerState,
  SearchCountsResponse,
  SearchLedgerBundle,
  SearchModeValue,
  SearchOverviewResponse,
  ShowToastFn,
  TransfersResponse,
  WebMessageRow,
  WebSavedSearchRow,
  WebSearchHit,
  WebSearchResponse,
} from '../lib/ui-types';
import { EmptyState, LoadingState } from '../components/Motion';
import { Drawer } from '../components/Overlays';
import {
  SearchFilterBar,
  SearchLanding,
  type ActiveFilterToken,
} from './search/SearchFilterBar';
import { SEARCH_KINDS, SearchFacetsSidebar } from './search/SearchFacetsSidebar';
import { SearchOverview } from './search/SearchOverview';
import { SearchScopeResults, type PaginatedScope } from './search/SearchHitCards';
import { SearchDrawers } from './search/SearchDrawers';

function mergeHits<T extends { id: number }, R extends { hits: T[]; total: number }>(
  prev: R | null,
  more: R
): R {
  const seen = new Set((prev?.hits || []).map((h) => h.id));
  const fresh = (more.hits || []).filter((h) => !seen.has(h.id));
  const prevWithFacets = prev as (R & { facets?: unknown; facet_titles?: unknown }) | null;
  const moreWithFacets = more as R & { facets?: unknown; facet_titles?: unknown };
  return {
    ...(prev || {}),
    ...more,
    total: more.total || prev?.total || 0,
    ...(prevWithFacets?.facets || moreWithFacets.facets
      ? { facets: prevWithFacets?.facets || moreWithFacets.facets }
      : {}),
    ...(prevWithFacets?.facet_titles || moreWithFacets.facet_titles
      ? { facet_titles: prevWithFacets?.facet_titles || moreWithFacets.facet_titles }
      : {}),
    hits: [...(prev?.hits || []), ...fresh],
  } as R;
}

export function SearchPage({
  params,
  onOpenLightbox,
  showToast,
}: {
  params: URLSearchParams;
  onOpenLightbox: (media: LightboxMedia) => void;
  showToast: ShowToastFn;
}) {
  const urlQ = params.get('q') || '';
  const urlRoom = params.get('room') || '';
  const urlSender = params.get('sender') || '';
  const urlMonth = params.get('month') || '';
  const urlAfter = params.get('after') ? Number(params.get('after')) : null;
  const urlBefore = params.get('before') ? Number(params.get('before')) : null;
  const urlKind = params.get('kind') || '';
  const urlHasImage = params.get('has_image') === '1';
  const urlScope = params.get('scope') || 'all';
  const urlMode: SearchModeValue = params.get('mode') === 'exact' ? 'exact' : 'smart';
  const urlRelParam = params.get('relevance');

  const [inputVal, setInputVal] = useState(urlQ);
  const [isComposing, setIsComposing] = useState(false);
  const [focused, setFocused] = useState(false);
  const [counts, setCounts] = useState<SearchCountsResponse | null>(null);
  const [msgRes, setMsgRes] = useState<WebSearchResponse | null>(null);
  const [dirRes, setDirRes] = useState<DirectoryResponse>({ people: [], rooms: [] });
  const [imgRes, setImgRes] = useState<WebSearchResponse | null>(null);
  const [fileRes, setFileRes] = useState<WebSearchResponse | null>(null);
  const [momRes, setMomRes] = useState<MomentSearchResponse | null>(null);
  const [artRes, setArtRes] = useState<ArticleSearchResponse | null>(null);
  const [ledRes, setLedRes] = useState<SearchLedgerBundle | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadedScope, setLoadedScope] = useState<string | null>(null);
  const [loadingMoreScope, setLoadingMoreScope] = useState<PaginatedScope | null>(null);
  const [moreErrorScope, setMoreErrorScope] = useState<PaginatedScope | null>(null);
  const [indexUnavailable, setIndexUnavailable] = useState(false);

  const [recent, setRecent] = useState(loadRecentSearches);
  const [histYear, setHistYear] = useState(() => String(new Date().getFullYear()));
  const [ctxDrawer, setCtxDrawer] = useState<ContextDrawerState | null>(null);
  const [sameImgDrawer, setSameImgDrawer] = useState<SameImageDrawerState | null>(null);
  const [mobileFacetsOpen, setMobileFacetsOpen] = useState(false);

  const inputRef = useRef<HTMLInputElement>(null);
  const searchReqSeqRef = useRef(0);
  const loadingMoreRef = useRef(false);
  const loadMoreAbortRef = useRef<AbortController | null>(null);
  const ctxAbortRef = useRef<AbortController | null>(null);
  const ctxReqSeqRef = useRef(0);
  const sameImgAbortRef = useRef<AbortController | null>(null);
  const sameImgReqSeqRef = useRef(0);

  useEffect(() => {
    return () => {
      ctxAbortRef.current?.abort();
      sameImgAbortRef.current?.abort();
    };
  }, []);

  useEffect(() => {
    setInputVal(urlQ);
  }, [urlQ]);

  const savedQuery = useQuery<WebSavedSearchRow[]>(
    '/api/saved-searches',
    (signal) => apiJson<WebSavedSearchRow[]>('/api/saved-searches', { signal }).catch(() => []),
    { staleTimeMs: 30_000 }
  );
  const saved = savedQuery.data ?? [];

  // Lightweight room-title map so filter tokens and saved searches display Chinese room titles instead of raw IDs.
  const roomsLookupQuery = useQuery<RoomsPageResponse>(
    '/api/rooms?limit=300',
    (signal) =>
      apiJson<RoomsPageResponse>('/api/rooms?limit=300', { signal }).catch(() => ({
        items: [],
        next_cursor: null,
      })),
    { staleTimeMs: 60_000 }
  );

  // Global keyboard shortcuts: Cmd/Ctrl+K or / to focus, Esc to dismiss suggest panel
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        inputRef.current?.focus();
      } else if (
        e.key === '/' &&
        document.activeElement?.tagName !== 'INPUT' &&
        document.activeElement?.tagName !== 'TEXTAREA'
      ) {
        e.preventDefault();
        inputRef.current?.focus();
      } else if (e.key === 'Escape') {
        setFocused(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const updateUrl = (patch: Record<string, string | number>, { replace = false } = {}) => {
    const next: Record<string, string | number> = {
      q: urlQ,
      room: urlRoom,
      sender: urlSender,
      month: urlMonth,
      after: urlAfter || '',
      before: urlBefore || '',
      kind: urlKind,
      has_image: urlHasImage ? '1' : '',
      scope: urlScope,
      mode: urlMode === 'exact' ? 'exact' : '',
      relevance: urlRelParam || '',
      ...patch,
    };
    navigate(`/search${qs(next)}`, { replace });
  };

  const hasUrlCriteria = Boolean(
    urlQ.trim() ||
      urlRoom ||
      urlSender ||
      urlMonth ||
      urlAfter ||
      urlBefore ||
      urlKind ||
      urlHasImage
  );

  const hasCriteria = Boolean(
    inputVal.trim() ||
      urlRoom ||
      urlSender ||
      urlMonth ||
      urlAfter ||
      urlBefore ||
      urlKind ||
      urlHasImage
  );

  // Sync typed input into URL with 220ms debounce, paused during IME composition
  useEffect(() => {
    if (isComposing || inputVal === urlQ) return;
    const t = setTimeout(() => {
      updateUrl({ q: inputVal }, { replace: true });
    }, 220);
    return () => clearTimeout(t);
  }, [inputVal, isComposing, urlQ]);

  const commonParams = useMemo(() => {
    const { q: parsedQ, exclude } = parseQueryInput(urlQ);
    const monthBounds = monthToUnixRange(urlMonth);
    const after = urlAfter ?? monthBounds.after;
    const before = urlBefore ?? monthBounds.before;
    return {
      q: parsedQ,
      room: urlRoom,
      sender: urlSender,
      after,
      before,
      kind: urlKind,
      has_image: urlHasImage ? 'true' : '',
      exclude: exclude.join(' '),
      mode: urlMode,
    };
  }, [urlQ, urlRoom, urlSender, urlMonth, urlAfter, urlBefore, urlKind, urlHasImage, urlMode]);

  const hasUnquotedTerms = useMemo(() => {
    const stripped = commonParams.q.replace(/"[^"]*"/g, '').trim();
    return stripped.length > 0;
  }, [commonParams.q]);

  const urlRel =
    urlRelParam === '1'
      ? true
      : urlRelParam === '0'
        ? false
        : urlMode === 'smart' && hasUnquotedTerms;

  const relApiParam =
    urlRelParam === '1' ? 'true' : urlRelParam === '0' ? 'false' : '';

  // Fetch scope counts when viewing a non-'all' scope tab (via unified query layer)
  const countsUrl =
    hasUrlCriteria && urlScope !== 'all' ? `/api/search/counts${qs(commonParams)}` : null;
  const countsQuery = useQuery<SearchCountsResponse>(
    countsUrl,
    (signal) => apiJson<SearchCountsResponse>(countsUrl!, { signal }),
    { staleTimeMs: 30_000, enabled: Boolean(countsUrl) }
  );

  useEffect(() => {
    if (!hasUrlCriteria) {
      setCounts(null);
      return;
    }
    if (urlScope !== 'all' && countsQuery.data) {
      setCounts(countsQuery.data);
    }
  }, [hasUrlCriteria, urlScope, countsQuery.data]);

  useEffect(() => {
    if (countsQuery.error instanceof ApiError && countsQuery.error.status === 503) {
      setIndexUnavailable(true);
    }
  }, [countsQuery.error]);

  const buildImageSearchParams = () => {
    const hasTextQ = Boolean(commonParams.q.trim());
    return {
      ...commonParams,
      kind: hasTextQ ? 'ocr' : '',
      has_image: hasTextQ ? '' : 'true',
      limit: 30,
    };
  };

  // Execute active-scope search queries whenever URL parameters change
  useEffect(() => {
    if (loadMoreAbortRef.current) {
      loadMoreAbortRef.current.abort();
      loadMoreAbortRef.current = null;
    }
    if (!hasUrlCriteria) {
      setMsgRes(null);
      setLoadedScope(null);
      setIndexUnavailable(false);
      return;
    }

    let alive = true;
    const controller = new AbortController();
    const { signal } = controller;
    searchReqSeqRef.current += 1;
    loadingMoreRef.current = false;
    setLoadingMoreScope(null);
    setMoreErrorScope(null);
    setLoading(true);
    setIndexUnavailable(false);

    if (urlScope === 'all') {
      cachedApiJson<SearchOverviewResponse>(
        `/api/search/overview${qs({
          ...commonParams,
          relevance: relApiParam,
        })}`,
        { signal }
      )
        .then((ov) => {
          if (!alive || !ov) return;
          if (ov.counts) {
            queryClient.set(`/api/search/counts${qs(commonParams)}`, ov.counts);
          }
          setCounts(ov.counts || null);
          setMsgRes(ov.messages || null);
          setDirRes(ov.directory || { people: [], rooms: [] });
          setImgRes(ov.images || null);
          setFileRes(ov.files || null);
          setMomRes(ov.moments || null);
          setArtRes(ov.articles || null);
          setLedRes(ov.ledger || { transfers: [], entries: [] });
        })
        .catch((e) => {
          if (alive && e instanceof ApiError && e.status === 503) setIndexUnavailable(true);
        })
        .finally(() => {
          if (!alive) return;
          setLoadedScope('all');
          setLoading(false);
        });

      return () => {
        alive = false;
        controller.abort();
      };
    }

    const jobs: Array<Promise<unknown>> = [];
    if (urlScope === 'messages') {
      jobs.push(
        cachedApiJson<WebSearchResponse>(
          `/api/search${qs({
            ...commonParams,
            limit: 30,
            relevance: relApiParam,
          })}`,
          { signal }
        )
          .then((r) => {
            if (!alive) return;
            setMsgRes(r);
            const years = Object.keys(r?.facets?.month || {})
              .map((m) => m.slice(0, 4))
              .sort();
            if (years.length && !years.includes(histYear)) {
              setHistYear(years[years.length - 1]);
            }
          })
          .catch((e) => {
            if (alive && e instanceof ApiError && e.status === 503) setIndexUnavailable(true);
          })
      );
    }
    if (urlScope === 'contacts') {
      jobs.push(
        cachedApiJson<DirectoryResponse>(
          `/api/directory${qs({ q: commonParams.q, room: urlRoom, limit: 30 })}`,
          { signal }
        )
          .then((d) => alive && setDirRes(d || { people: [], rooms: [] }))
          .catch(() => {})
      );
    }
    if (urlScope === 'images') {
      jobs.push(
        cachedApiJson<WebSearchResponse>(`/api/search${qs(buildImageSearchParams())}`, { signal })
          .then((r) => alive && setImgRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'files') {
      jobs.push(
        cachedApiJson<WebSearchResponse>(
          `/api/search${qs({ ...commonParams, kind: 'file', limit: 30 })}`,
          { signal }
        )
          .then((r) => alive && setFileRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'moments') {
      jobs.push(
        cachedApiJson<MomentSearchResponse>(
          `/api/moments/search${qs({
            q: commonParams.q,
            author: urlSender,
            after: commonParams.after,
            before: commonParams.before,
            mode: urlMode,
            relevance: relApiParam,
            limit: 25,
          })}`,
          { signal }
        )
          .then((r) => alive && setMomRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'articles') {
      jobs.push(
        cachedApiJson<ArticleSearchResponse>(
          `/api/articles/search${qs({
            q: commonParams.q,
            after: commonParams.after,
            before: commonParams.before,
            mode: urlMode,
            relevance: relApiParam,
            limit: 25,
          })}`,
          { signal }
        )
          .then((r) => alive && setArtRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'ledger') {
      jobs.push(
        Promise.all([
          cachedApiJson<TransfersResponse>(
            `/api/transfers${qs({
              q: commonParams.q,
              after: commonParams.after,
              before: commonParams.before,
              limit: 20,
            })}`,
            { signal }
          ).catch(() => ({ items: [], next_cursor: null })),
          cachedApiJson<LedgerEntriesResponse>(
            `/api/ledger/entries${qs({
              q: commonParams.q,
              month: urlAfter || urlBefore ? '' : urlMonth,
              after: commonParams.after,
              before: commonParams.before,
              limit: 20,
            })}`,
            { signal }
          ).catch(() => ({ items: [], next_cursor: null })),
        ]).then(([tr, le]) => {
          if (alive) setLedRes({ transfers: tr.items || [], entries: le.items || [] });
        })
      );
    }

    Promise.all(jobs).finally(() => {
      if (!alive) return;
      setLoadedScope(urlScope);
      setLoading(false);
    });
    return () => {
      alive = false;
      controller.abort();
    };
  }, [
    hasUrlCriteria,
    commonParams,
    urlMonth,
    urlAfter,
    urlBefore,
    urlRoom,
    urlSender,
    urlScope,
    urlMode,
    relApiParam,
  ]);

  const commitRecent = () => {
    pushRecentSearch({
      q: inputVal.trim(),
      filters: {
        room: urlRoom,
        sender: urlSender,
        month: urlMonth,
        kind: urlKind,
        has_image: urlHasImage,
      },
    });
    setRecent(loadRecentSearches());
    setFocused(false);
  };

  const handleSaveSearch = async () => {
    const defaultName = inputVal.trim() || urlMonth || urlKind || '收藏的搜索';
    const name = window.prompt('保存搜索名称', defaultName);
    if (!name || !name.trim()) return;
    const { q: parsedQ, exclude } = parseQueryInput(inputVal);
    const mb = monthToUnixRange(urlMonth);
    const after = urlAfter ?? mb.after;
    const before = urlBefore ?? mb.before;
    try {
      await apiPost('/api/saved-searches', {
        name: name.trim(),
        q: parsedQ,
        filters: {
          room: urlRoom || null,
          sender: urlSender || null,
          kind: urlKind || null,
          after,
          before,
          has_image: urlHasImage || null,
          exclude,
        },
      });
      showToast('已保存搜索');
      queryClient.invalidate('/api/saved-searches');
    } catch (e) {
      showToast(`保存失败：${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const openSavedSearch = async (s: WebSavedSearchRow) => {
    await apiJson(`/api/saved-searches/${s.id}`, {
      method: 'PATCH',
      body: { last_seen_ts: Math.floor(Date.now() / 1000) },
    }).catch(() => {});
    queryClient.invalidate('/api/saved-searches');
    const f = s.filters || {};
    const qText = [s.q, ...(f.exclude || []).map((x) => `-${x}`)].filter(Boolean).join(' ');
    updateUrl({
      q: qText,
      room: f.room || '',
      sender: f.sender || '',
      month: '',
      after: f.after ?? '',
      before: f.before ?? '',
      kind: f.kind || '',
      has_image: f.has_image ? '1' : '',
      scope: 'messages',
    });
  };

  const deleteSavedSearch = async (id: number) => {
    try {
      await apiJson(`/api/saved-searches/${id}`, { method: 'DELETE' });
      queryClient.invalidate('/api/saved-searches');
      showToast('已删除保存的搜索');
    } catch (e) {
      showToast(`删除失败：${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const closeContextDrawer = () => {
    ctxReqSeqRef.current += 1;
    ctxAbortRef.current?.abort();
    ctxAbortRef.current = null;
    setCtxDrawer(null);
  };

  const closeSameImageDrawer = () => {
    sameImgReqSeqRef.current += 1;
    sameImgAbortRef.current?.abort();
    sameImgAbortRef.current = null;
    setSameImgDrawer(null);
  };

  const openContextDrawer = async (hit: WebSearchHit) => {
    const reqSeq = ++ctxReqSeqRef.current;
    ctxAbortRef.current?.abort();
    const controller = new AbortController();
    ctxAbortRef.current = controller;
    setCtxDrawer({ hit, rows: null });
    try {
      const rows = await apiJson<WebMessageRow[]>(
        `/api/messages/${hit.id}/context?before=2&after=2`,
        { signal: controller.signal }
      );
      if (reqSeq !== ctxReqSeqRef.current || controller.signal.aborted) return;
      setCtxDrawer({ hit, rows });
    } catch {
      if (reqSeq !== ctxReqSeqRef.current || controller.signal.aborted) return;
      setCtxDrawer({ hit, rows: [] });
    }
  };

  const openSameImageDrawer = async (sha256: string) => {
    const reqSeq = ++sameImgReqSeqRef.current;
    sameImgAbortRef.current?.abort();
    const controller = new AbortController();
    sameImgAbortRef.current = controller;
    setSameImgDrawer({ sha256, refs: null });
    try {
      const refs = await apiJson<BlobRefItem[]>(`/api/blobs/${sha256}/refs`, {
        signal: controller.signal,
      });
      if (reqSeq !== sameImgReqSeqRef.current || controller.signal.aborted) return;
      setSameImgDrawer({ sha256, refs });
    } catch {
      if (reqSeq !== sameImgReqSeqRef.current || controller.signal.aborted) return;
      setSameImgDrawer({ sha256, refs: [] });
    }
  };

  const loadMoreScope = async (scope: PaginatedScope) => {
    const currentRes =
      scope === 'messages'
        ? msgRes
        : scope === 'images'
          ? imgRes
          : scope === 'files'
            ? fileRes
            : scope === 'moments'
              ? momRes
              : artRes;
    if (!currentRes?.next_cursor || loading || loadingMoreRef.current) return;

    const reqSeq = searchReqSeqRef.current;
    loadingMoreRef.current = true;
    setLoadingMoreScope(scope);
    setMoreErrorScope(null);

    if (loadMoreAbortRef.current) loadMoreAbortRef.current.abort();
    const controller = new AbortController();
    loadMoreAbortRef.current = controller;
    const { signal } = controller;
    const cursor = currentRes.next_cursor;

    try {
      if (scope === 'messages') {
        const more = await apiJson<WebSearchResponse>(
          `/api/search${qs({
            ...commonParams,
            limit: 30,
            relevance: relApiParam,
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setMsgRes((prev) => mergeHits(prev, more));
      } else if (scope === 'images') {
        const more = await apiJson<WebSearchResponse>(
          `/api/search${qs({
            ...buildImageSearchParams(),
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setImgRes((prev) => mergeHits(prev, more));
      } else if (scope === 'files') {
        const more = await apiJson<WebSearchResponse>(
          `/api/search${qs({
            ...commonParams,
            kind: 'file',
            limit: 30,
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setFileRes((prev) => mergeHits(prev, more));
      } else if (scope === 'moments') {
        const more = await apiJson<MomentSearchResponse>(
          `/api/moments/search${qs({
            q: commonParams.q,
            author: urlSender,
            after: commonParams.after,
            before: commonParams.before,
            mode: urlMode,
            relevance: relApiParam,
            limit: 25,
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setMomRes((prev) => mergeHits(prev, more));
      } else {
        const more = await apiJson<ArticleSearchResponse>(
          `/api/articles/search${qs({
            q: commonParams.q,
            after: commonParams.after,
            before: commonParams.before,
            mode: urlMode,
            relevance: relApiParam,
            limit: 25,
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setArtRes((prev) => mergeHits(prev, more));
      }
    } catch (e) {
      if ((e as { name?: string })?.name !== 'AbortError' && reqSeq === searchReqSeqRef.current) {
        setMoreErrorScope(scope);
      }
    } finally {
      if (reqSeq === searchReqSeqRef.current) {
        loadingMoreRef.current = false;
        setLoadingMoreScope(null);
      }
    }
  };

  const facetTitles = useMemo<Record<string, string>>(() => {
    const map: Record<string, string> = {};
    for (const r of roomsLookupQuery.data?.items || []) {
      if (r.room_id && r.title) map[r.room_id] = r.title;
    }
    for (const r of dirRes.rooms) {
      if (r.room_id && r.title) map[r.room_id] = r.title;
    }
    for (const p of dirRes.people) {
      if (p.handle && p.display_name) map[p.handle] = p.display_name;
    }
    for (const h of [...(msgRes?.hits || []), ...(imgRes?.hits || []), ...(fileRes?.hits || [])]) {
      if (h.room_id && h.room_title) map[h.room_id] = h.room_title;
      if (h.sender && h.sender_name) map[h.sender] = h.sender_name;
    }
    Object.assign(map, msgRes?.facet_titles || {});
    return map;
  }, [roomsLookupQuery.data, dirRes, msgRes, imgRes, fileRes]);

  const mobileFilterCount =
    (urlKind ? 1 : 0) + (urlRoom ? 1 : 0) + (urlSender ? 1 : 0) + (urlHasImage ? 1 : 0);

  const tokens: ActiveFilterToken[] = [];
  if (urlRoom) tokens.push({ key: 'room', label: '在', value: facetTitles[urlRoom] || urlRoom });
  if (urlSender) {
    tokens.push({ key: 'sender', label: '来自', value: facetTitles[urlSender] || urlSender });
  }
  if (urlMonth) tokens.push({ key: 'month', label: '时间', value: urlMonth });
  if (urlAfter || urlBefore) {
    const aStr = urlAfter ? fmtShortDate(urlAfter) : '…';
    const bStr = urlBefore ? fmtShortDate(urlBefore - 1) : '…';
    tokens.push({ key: 'range', label: '日期', value: `${aStr} — ${bStr}` });
  }
  if (urlKind) {
    const kl = SEARCH_KINDS.find((k) => k.value === urlKind)?.label || urlKind;
    tokens.push({ key: 'kind', label: '类型', value: kl });
  }
  if (urlHasImage) tokens.push({ key: 'has_image', label: '筛选', value: '仅含图片' });

  const removeToken = (key: string) => {
    if (key === 'range') updateUrl({ after: '', before: '' });
    else updateUrl({ [key]: '' });
  };

  const monthFacets = msgRes?.facets?.month || {};
  const availYears = Array.from(
    new Set(Object.keys(monthFacets).map((k) => k.slice(0, 4)))
  ).sort();
  const monthsOfYear = Array.from({ length: 12 }, (_, i) => {
    const m = `${histYear}-${String(i + 1).padStart(2, '0')}`;
    return { ym: m, label: String(i + 1), count: monthFacets[m] || 0 };
  });

  const topRooms = Object.entries(msgRes?.facets?.room || {})
    .sort((a, b) => b[1] - a[1])
    .slice(0, 5);
  const topSenders = Object.entries(msgRes?.facets?.sender || {})
    .sort((a, b) => b[1] - a[1])
    .slice(0, 5);

  const isSaved = saved.some(
    (s) => s.q === parseQueryInput(urlQ).q && (s.filters?.room || '') === urlRoom
  );

  const hasActiveScopeData =
    urlScope === 'messages'
      ? Boolean(msgRes)
      : urlScope === 'contacts'
        ? dirRes.people.length > 0 || dirRes.rooms.length > 0
        : urlScope === 'images'
          ? Boolean(imgRes)
          : urlScope === 'files'
            ? Boolean(fileRes)
            : urlScope === 'moments'
              ? Boolean(momRes)
              : urlScope === 'articles'
                ? Boolean(artRes)
                : urlScope === 'ledger'
                  ? Boolean(ledRes)
                  : false;

  const showScopeLoading =
    loadedScope !== urlScope || (loading && (urlScope === 'all' || !hasActiveScopeData));

  return (
    <div class="page-scroll">
      <div class="page-inner">
        <SearchFilterBar
          inputRef={inputRef}
          inputVal={inputVal}
          isComposing={isComposing}
          focused={focused}
          hasCriteria={hasCriteria}
          showScopeTabs={hasCriteria && !indexUnavailable}
          isSaved={isSaved}
          urlAfter={urlAfter}
          urlBefore={urlBefore}
          urlScope={urlScope}
          urlMode={urlMode}
          counts={counts}
          tokens={tokens}
          dirRes={dirRes}
          topRooms={topRooms}
          facetTitles={facetTitles}
          recent={recent}
          onChangeInput={setInputVal}
          onChangeComposing={setIsComposing}
          onChangeFocused={setFocused}
          onChangeDateRange={({ after, before }) =>
            updateUrl({ month: '', after: after || '', before: before || '' })
          }
          onRemoveToken={removeToken}
          onClearAll={() => {
            setInputVal('');
            navigate('/search');
          }}
          onSaveSearch={() => void handleSaveSearch()}
          onCommitRecent={commitRecent}
          onUpdateUrl={(patch) => updateUrl(patch)}
          showMobileFilterBtn={urlScope === 'messages'}
          mobileFilterCount={mobileFilterCount}
          onOpenMobileFilters={() => setMobileFacetsOpen(true)}
        />

        {!hasCriteria ? (
          <SearchLanding
            recent={recent}
            saved={saved}
            roomTitleMap={facetTitles}
            onSelectRecent={(r) =>
              updateUrl({
                q: r.q || '',
                room: r.filters?.room || '',
                sender: r.filters?.sender || '',
                month: r.filters?.month || '',
                kind: r.filters?.kind || '',
              })
            }
            onRemoveRecent={(idx) => setRecent(removeRecentSearch(idx))}
            onOpenSaved={(s) => void openSavedSearch(s)}
            onDeleteSaved={(id) => void deleteSavedSearch(id)}
          />
        ) : indexUnavailable ? (
          <div class="card">
            <EmptyState
              icon={AlertTriangle}
              text="检索索引未就绪，请运行 wx-db rebuild 重建索引"
            />
          </div>
        ) : showScopeLoading ? (
          <LoadingState />
        ) : urlScope === 'all' ? (
          <SearchOverview
            loading={loading}
            urlQ={urlQ}
            dirRes={dirRes}
            msgRes={msgRes}
            imgRes={imgRes}
            fileRes={fileRes}
            artRes={artRes}
            momRes={momRes}
            ledRes={ledRes}
            ledgerTotal={counts?.ledger}
            onUpdateUrl={(patch) => updateUrl(patch)}
            onOpenContext={(hit) => void openContextDrawer(hit)}
          />
        ) : (
          <SearchScopeResults
            scope={urlScope}
            urlQ={urlQ}
            urlRoom={urlRoom}
            urlSender={urlSender}
            urlMonth={urlMonth}
            urlKind={urlKind}
            urlHasImage={urlHasImage}
            urlRel={urlRel}
            msgRes={msgRes}
            dirRes={dirRes}
            imgRes={imgRes}
            fileRes={fileRes}
            momRes={momRes}
            artRes={artRes}
            ledRes={ledRes}
            availYears={availYears}
            histYear={histYear}
            monthsOfYear={monthsOfYear}
            topRooms={topRooms}
            topSenders={topSenders}
            facetTitles={facetTitles}
            loadingMoreScope={loadingMoreScope}
            moreErrorScope={moreErrorScope}
            onSelectYear={setHistYear}
            onUpdateUrl={(patch) => updateUrl(patch)}
            onLoadMore={(sc) => void loadMoreScope(sc)}
            onOpenContext={(hit) => void openContextDrawer(hit)}
            onOpenSameImage={(sha) => void openSameImageDrawer(sha)}
            onOpenLightbox={onOpenLightbox}
          />
        )}
      </div>

      {mobileFacetsOpen && urlScope === 'messages' && (
        <Drawer
          title="筛选条件"
          subtitle={mobileFilterCount > 0 ? `已启用 ${mobileFilterCount} 项` : undefined}
          onClose={() => setMobileFacetsOpen(false)}
          footer={
            <button
              type="button"
              class="btn btn-primary press"
              onClick={() => setMobileFacetsOpen(false)}
            >
              完成
            </button>
          }
        >
          <SearchFacetsSidebar
            msgRes={msgRes}
            urlKind={urlKind}
            urlRoom={urlRoom}
            urlSender={urlSender}
            urlHasImage={urlHasImage}
            topRooms={topRooms}
            topSenders={topSenders}
            facetTitles={facetTitles}
            onSelectKind={(k) => updateUrl({ kind: k })}
            onToggleRoom={(rid) => updateUrl({ room: rid })}
            onToggleSender={(sid) => updateUrl({ sender: sid })}
            onToggleHasImage={() => updateUrl({ has_image: urlHasImage ? '' : '1' })}
          />
        </Drawer>
      )}

      <SearchDrawers
        urlQ={urlQ}
        ctxDrawer={ctxDrawer}
        sameImgDrawer={sameImgDrawer}
        onCloseCtx={closeContextDrawer}
        onCloseSameImg={closeSameImageDrawer}
      />
    </div>
  );
}
