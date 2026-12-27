import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Bookmark, ListFilter, ReceiptText, Search, X } from 'lucide-preact';
import {
  apiFetch,
  apiJson,
  apiPost,
  blobUrl,
  currencySymbol,
  dayToLocalUnixStart,
  fmtBytes,
  fmtDate,
  fmtMinorMoney,
  fmtMonthLabel,
  loadRecentSearches,
  monthToUnixRange,
  navigate,
  parseQueryInput,
  pushRecentSearch,
  qs,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { queryClient, useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  ArticleHit,
  ArticleSearchResponse,
  DirectoryResponse,
  DirectoryRoom,
  LedgerEntriesResponse,
  LedgerEntry,
  LightboxMedia,
  MomentSearchResponse,
  RecentSearchEntry,
  SearchCountsResponse,
  SearchOverviewResponse,
  ShowToastFn,
  StructuredFacets,
  TagCountRow,
  TransfersResponse,
  WebMomentRow,
  WebSavedSearchRow,
  WebSearchHit,
  WebSearchResponse,
} from '../lib/ui-types';
import {
  Avatar,
  HighlightText,
  InfiniteScrollFooter,
  KindChip,
  LoadingState,
  SegmentedControl,
  type SegmentedItem,
} from '../components/Motion';
import { MonthBars, buildMonthRange } from '../components/MonthBars';
import { SearchPreviewPane, type PreviewTarget } from './search/SearchPreviewPane';

export interface SearchPageProps {
  params: URLSearchParams;
  onOpenLightbox: (media: LightboxMedia) => void;
  showToast: ShowToastFn;
}

type SearchScope =
  | 'all'
  | 'messages'
  | 'contacts'
  | 'images'
  | 'files'
  | 'moments'
  | 'articles'
  | 'ledger';

const ALL_KIND_KEYS = ['body', 'ocr', 'voice', 'forward', 'file'] as const;

const KIND_LABELS: Record<string, string> = {
  body: '正文',
  ocr: '图片文字',
  voice: '语音',
  forward: '合并转发',
  file: '文件',
  note: '备注',
};

function getRoomMemberCount(room: DirectoryRoom): number {
  return (room as DirectoryRoom & { member_count?: number }).member_count ?? 0;
}

function fmtLedgerAmount(entry: LedgerEntry): string {
  if (entry.amount?.minor != null) {
    return fmtMinorMoney(
      Math.abs(entry.amount.minor),
      entry.amount.scale ?? 2,
      entry.amount.currency || 'CNY'
    );
  }
  const raw = entry.amount_formatted || '';
  if (/^[¥$€£]|^HK\$/.test(raw)) return raw;
  return `${currencySymbol(entry.amount?.currency || 'CNY')}${raw}`;
}

interface SavedState {
  q: string;
  room: string | null;
  sender: string | null;
  kind: string | null;
  tag: string | null;
  month: string | null;
  from: string;
  to: string;
  hasImage: boolean;
  scope: SearchScope;
  relevance: boolean;
}

export function SearchPage({ params, onOpenLightbox, showToast }: SearchPageProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const filterBtnRef = useRef<HTMLButtonElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);

  const hasUrlParams = Boolean(
    params.get('q') ||
      params.get('room') ||
      params.get('sender') ||
      params.get('kind') ||
      params.get('tag') ||
      params.get('month')
  );
  const mem = !hasUrlParams ? getPageState<SavedState>('search:state') : undefined;

  const [qInput, setQInput] = useState(params.get('q') ?? mem?.q ?? '');
  const [debouncedQ, setDebouncedQ] = useState(qInput);
  const [room, setRoom] = useState<string | null>(params.get('room') ?? mem?.room ?? null);
  const [sender, setSender] = useState<string | null>(params.get('sender') ?? mem?.sender ?? null);
  const [kind, setKind] = useState<string | null>(params.get('kind') ?? mem?.kind ?? null);
  const [tag, setTag] = useState<string | null>(params.get('tag') ?? mem?.tag ?? null);
  const [month, setMonth] = useState<string | null>(params.get('month') ?? mem?.month ?? null);
  const [fromDate, setFromDate] = useState<string>(mem?.from ?? '');
  const [toDate, setToDate] = useState<string>(mem?.to ?? '');
  const [hasImage, setHasImage] = useState<boolean>(mem?.hasImage ?? false);
  const [scope, setScope] = useState<SearchScope>(
    (params.get('scope') as SearchScope) || mem?.scope || 'all'
  );
  const [relevance, setRelevance] = useState<boolean>(mem?.relevance ?? false);
  const [filterOpen, setFilterOpen] = useState(false);

  const [selected, setSelected] = useState<PreviewTarget | null>(null);
  const [previewClosed, setPreviewClosed] = useState(false);
  const [isNarrow, setIsNarrow] = useState<boolean>(
    typeof window !== 'undefined' ? window.innerWidth <= 1180 : false
  );
  const [isPhone, setIsPhone] = useState<boolean>(
    typeof window !== 'undefined' ? window.innerWidth <= 760 : false
  );
  const [recentList, setRecentList] = useState<RecentSearchEntry[]>(loadRecentSearches);

  const closeFilter = useCallback((restoreFocus = true) => {
    setFilterOpen(false);
    if (restoreFocus) {
      filterBtnRef.current?.focus({ preventScroll: true });
    }
  }, []);

  // Sync URL query params when navigated from Chat ("在此会话中检索" / "检索 TA 的消息")
  useEffect(() => {
    const uq = params.get('q');
    const ur = params.get('room');
    const us = params.get('sender');
    const uk = params.get('kind');
    const ut = params.get('tag');
    const um = params.get('month');
    const usc = params.get('scope') as SearchScope | null;
    if (uq !== null || ur !== null || us !== null || uk !== null || ut !== null || um !== null) {
      setQInput(uq ?? '');
      setDebouncedQ(uq ?? '');
      setRoom(ur);
      setSender(us);
      setKind(uk);
      setTag(ut);
      setMonth(um);
      if (usc) setScope(usc);
      setSelected(null);
      setPreviewClosed(false);
    }
  }, [params.toString()]);

  // Debounce text input cleanly (160ms)
  useEffect(() => {
    const t = window.setTimeout(() => setDebouncedQ(qInput), 160);
    return () => window.clearTimeout(t);
  }, [qInput]);

  // Persist search state in page memory
  useEffect(() => {
    savePageState<SavedState>('search:state', {
      q: qInput,
      room,
      sender,
      kind,
      tag,
      month,
      from: fromDate,
      to: toDate,
      hasImage,
      scope,
      relevance,
    });
  }, [qInput, room, sender, kind, tag, month, fromDate, toDate, hasImage, scope, relevance]);

  // Observe width <= 1180px (overlay preview) and <= 760px (12-month phone histogram)
  useEffect(() => {
    const el = rootRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const sync = () => {
      setIsNarrow(el.offsetWidth <= 1180);
      setIsPhone(el.offsetWidth <= 760);
    };
    sync();
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Restore scroll offset once
  const restoredScrollRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredScrollRef.current || !scrollRef.current) return;
    restoredScrollRef.current = true;
    const y = getSavedScroll('search:res');
    if (y > 0) scrollRef.current.scrollTop = y;
  }, []);

  const parsed = useMemo(() => parseQueryInput(debouncedQ), [debouncedQ]);
  const isActive = Boolean(
    parsed.q ||
      parsed.exclude.length > 0 ||
      room ||
      sender ||
      kind ||
      tag ||
      month ||
      fromDate ||
      toDate ||
      hasImage
  );

  // Auto-focus search input on mount when landing in idle state
  useEffect(() => {
    if (!isActive) {
      inputRef.current?.focus({ preventScroll: true });
    }
    // Intentionally run once on mount
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Domain visibility rules matching chat-only and sender filter scoping
  const hasChatOnlyFilter = Boolean(room || kind || hasImage);
  const hasSenderFilter = Boolean(sender);
  const hideContacts = hasChatOnlyFilter || hasSenderFilter || Boolean(tag);
  const hideMoments = hasChatOnlyFilter;
  const hideArticles = hasChatOnlyFilter || hasSenderFilter;
  const hideLedger = hasChatOnlyFilter || hasSenderFilter || Boolean(tag);

  // Record recent search when active text settles
  useEffect(() => {
    if (!parsed.q && !tag) return;
    const t = window.setTimeout(() => {
      pushRecentSearch({
        q: debouncedQ.trim(),
        filters: {
          room: room || undefined,
          sender: sender || undefined,
          month: month || undefined,
          kind: kind || undefined,
          tag: tag || undefined,
          has_image: hasImage || undefined,
        },
      });
      setRecentList(loadRecentSearches());
    }, 900);
    return () => window.clearTimeout(t);
  }, [debouncedQ, parsed.q, room, sender, month, kind, tag, hasImage]);

  // Compute time range bounds from month or fromDate/toDate
  const timeRange = useMemo(() => {
    if (month) return monthToUnixRange(month);
    const after = fromDate ? dayToLocalUnixStart(fromDate) : null;
    const beforeRaw = toDate ? dayToLocalUnixStart(toDate) : null;
    const before = beforeRaw != null ? beforeRaw + 86400 : null;
    return { after, before };
  }, [month, fromDate, toDate]);

  const commonParams = useMemo(
    () => ({
      q: parsed.q || undefined,
      exclude: parsed.exclude.length ? parsed.exclude.join(' ') : undefined,
      room: room || undefined,
      sender: sender || undefined,
      kind: kind || undefined,
      tag: tag || undefined,
      after: timeRange.after ?? undefined,
      before: timeRange.before ?? undefined,
      has_image: hasImage ? true : undefined,
      relevance: relevance ? 'true' : 'false',
    }),
    [parsed, room, sender, kind, tag, timeRange, hasImage, relevance]
  );

  // Landing data: Saved searches & Tags
  const { data: savedSearches } = useQuery<WebSavedSearchRow[]>(
    '/api/saved-searches',
    (signal) => apiJson<WebSavedSearchRow[]>('/api/saved-searches', { signal }),
    { staleTimeMs: 30_000 }
  );
  const { data: allTags } = useQuery<TagCountRow[]>(
    '/api/tags',
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }),
    { staleTimeMs: 30_000 }
  );

  // Always fetch overview when active (single round-trip for counts + top previews + month facets)
  const overviewUrl = isActive ? `/api/search/overview${qs(commonParams)}` : null;
  const { data: overview, loading: overviewLoading } = useQuery<SearchOverviewResponse>(
    overviewUrl,
    (signal) => apiJson<SearchOverviewResponse>(overviewUrl!, { signal }),
    { staleTimeMs: 20_000, keepPreviousData: true }
  );

  // Fetch faceted message search whenever active (powers filter panel counts + message month bars)
  const msgFacetsUrl = isActive
    ? `/api/search${qs({ ...commonParams, limit: 1, facets: true })}`
    : null;
  const { data: msgFacetsData, isFetching: msgFacetsFetching } = useQuery<WebSearchResponse>(
    msgFacetsUrl,
    (signal) => apiJson<WebSearchResponse>(msgFacetsUrl!, { signal }),
    { staleTimeMs: 20_000, keepPreviousData: true }
  );

  // Unfiltered base facets for current (q, exclude, tag) so filter rows stay frozen without jumping height
  const hasBaseTextOrTag = Boolean(parsed.q || parsed.exclude.length > 0 || tag);
  const baseFacetsUrl =
    isActive && hasBaseTextOrTag
      ? `/api/search${qs({
          q: parsed.q || undefined,
          exclude: parsed.exclude.length ? parsed.exclude.join(' ') : undefined,
          tag: tag || undefined,
          limit: 1,
          facets: true,
        })}`
      : null;
  const { data: baseFacetsData } = useQuery<WebSearchResponse>(
    baseFacetsUrl,
    (signal) => apiJson<WebSearchResponse>(baseFacetsUrl!, { signal }),
    { staleTimeMs: 20_000, keepPreviousData: true }
  );

  // For filter-only sessions (empty q and no tag, e.g. "只搜这里"), freeze the first settled facets
  const frozenFilterOnlyFacetsRef = useRef<StructuredFacets | null>(null);
  if (!isActive || hasBaseTextOrTag) {
    frozenFilterOnlyFacetsRef.current = null;
  } else if (!frozenFilterOnlyFacetsRef.current && !msgFacetsFetching && msgFacetsData?.facets) {
    frozenFilterOnlyFacetsRef.current = msgFacetsData.facets;
  }

  // Scope-specific paginated queries
  const msgPageKey =
    isActive && (scope === 'messages' || scope === 'images' || scope === 'files')
      ? `/api/search${qs({
          ...commonParams,
          kind:
            scope === 'images'
              ? parsed.q
                ? 'ocr'
                : undefined
              : scope === 'files'
                ? 'file'
                : commonParams.kind,
          has_image: scope === 'images' ? true : commonParams.has_image,
          limit: scope === 'images' ? 40 : 30,
          facets: scope === 'images' || scope === 'files' ? true : false,
        })}`
      : null;

  const msgInfinite = useInfiniteQuery<WebSearchResponse, WebSearchHit, string>({
    key: msgPageKey,
    enabled: Boolean(msgPageKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<WebSearchResponse>(
        `/api/search${qs({
          ...commonParams,
          kind:
            scope === 'images'
              ? parsed.q
                ? 'ocr'
                : undefined
              : scope === 'files'
                ? 'file'
                : commonParams.kind,
          has_image: scope === 'images' ? true : commonParams.has_image,
          limit: scope === 'images' ? 40 : 30,
          facets: cursor ? false : true,
          cursor: cursor ?? undefined,
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (h) => h.id,
  });

  const contactsUrl =
    isActive && scope === 'contacts' && !hideContacts
      ? `/api/directory${qs({ q: parsed.q || '', limit: 60 })}`
      : null;
  const { data: contactsFull } = useQuery<DirectoryResponse>(
    contactsUrl,
    (signal) => apiJson<DirectoryResponse>(contactsUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const momentsPageKey =
    isActive && scope === 'moments' && !hideMoments
      ? `/api/moments/search${qs({
          q: parsed.q || undefined,
          author: sender || undefined,
          tag: tag || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 30,
        })}`
      : null;
  const momentsInfinite = useInfiniteQuery<MomentSearchResponse, WebMomentRow, string>({
    key: momentsPageKey,
    enabled: Boolean(momentsPageKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<MomentSearchResponse>(
        `/api/moments/search${qs({
          q: parsed.q || undefined,
          author: sender || undefined,
          tag: tag || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          cursor: cursor ?? undefined,
          limit: 30,
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (m) => m.id,
  });

  const articlesPageKey =
    isActive && scope === 'articles' && !hideArticles
      ? `/api/articles/search${qs({
          q: parsed.q || undefined,
          tag: tag || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 30,
        })}`
      : null;
  const articlesInfinite = useInfiniteQuery<ArticleSearchResponse, ArticleHit, string>({
    key: articlesPageKey,
    enabled: Boolean(articlesPageKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<ArticleSearchResponse>(
        `/api/articles/search${qs({
          q: parsed.q || undefined,
          tag: tag || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          cursor: cursor ?? undefined,
          limit: 30,
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (a) => a.id,
  });

  const ledgerEntriesUrl =
    isActive && scope === 'ledger' && !hideLedger
      ? `/api/ledger/entries${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 100,
        })}`
      : null;
  const { data: ledgerEntriesFull } = useQuery<LedgerEntriesResponse>(
    ledgerEntriesUrl,
    (signal) => apiJson<LedgerEntriesResponse>(ledgerEntriesUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const transfersUrl =
    isActive && scope === 'ledger' && !hideLedger
      ? `/api/transfers${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 100,
        })}`
      : null;
  const { data: transfersFull } = useQuery<TransfersResponse>(
    transfersUrl,
    (signal) => apiJson<TransfersResponse>(transfersUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const rawCounts = overview?.counts;
  const counts: SearchCountsResponse = useMemo(
    () => ({
      messages: rawCounts?.messages || 0,
      contacts: hideContacts ? 0 : rawCounts?.contacts || 0,
      images: rawCounts?.images || 0,
      files: rawCounts?.files || 0,
      moments: hideMoments ? 0 : rawCounts?.moments || 0,
      articles: hideArticles ? 0 : rawCounts?.articles || 0,
      ledger: hideLedger ? 0 : rawCounts?.ledger || 0,
    }),
    [rawCounts, hideContacts, hideMoments, hideArticles, hideLedger]
  );

  const totalAll =
    (counts.messages || 0) +
    (counts.contacts || 0) +
    (counts.images || 0) +
    (counts.files || 0) +
    (counts.moments || 0) +
    (counts.articles || 0) +
    (counts.ledger || 0);

  const effectiveScope: SearchScope =
    scope === 'all' || (counts[scope] || 0) > 0 ? scope : 'all';

  const scopeItems: SegmentedItem<SearchScope>[] = useMemo(
    () => [
      { value: 'all', label: '全部', count: totalAll || null },
      { value: 'messages', label: '消息', count: counts.messages || null, disabled: !counts.messages },
      { value: 'contacts', label: '联系人', count: counts.contacts || null, disabled: !counts.contacts },
      { value: 'images', label: '图片', count: counts.images || null, disabled: !counts.images },
      { value: 'files', label: '文件', count: counts.files || null, disabled: !counts.files },
      { value: 'moments', label: '朋友圈', count: counts.moments || null, disabled: !counts.moments },
      { value: 'articles', label: '文章', count: counts.articles || null, disabled: !counts.articles },
      { value: 'ledger', label: '账单', count: counts.ledger || null, disabled: !counts.ledger },
    ],
    [counts, totalAll]
  );

  // Single consistent 12..24 month X-axis across all 8 scopes for the current query
  const monthAxis = useMemo(() => {
    const yms: string[] = [];
    const collect = (m: Record<string, number> | undefined | null) => {
      if (!m) return;
      for (const [k, v] of Object.entries(m)) {
        if (v > 0 && /^\d{4}-\d{2}$/.test(k)) yms.push(k);
      }
    };
    collect(msgFacetsData?.facets?.month);
    if (!hideMoments) collect(overview?.moments?.month_facets);
    if (!hideArticles) collect(overview?.articles?.month_facets);
    if (!hideLedger) collect(overview?.ledger?.month_facets);

    const now = new Date();
    const nowYm = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
    if (yms.length === 0) {
      return { earliestYm: null as string | null, endYm: nowYm };
    }
    yms.sort();
    const earliestYm = yms[0];
    const maxYm = yms[yms.length - 1];
    const toTotal = (ym: string) => Number(ym.slice(0, 4)) * 12 + (Number(ym.slice(5, 7)) - 1);
    const nowTotal = toTotal(nowYm);
    const maxTotal = toTotal(maxYm);
    const endYm = maxTotal > nowTotal || nowTotal - maxTotal >= 12 ? maxYm : nowYm;
    return { earliestYm, endYm };
  }, [
    msgFacetsData?.facets?.month,
    overview?.moments?.month_facets,
    overview?.articles?.month_facets,
    overview?.ledger?.month_facets,
    hideMoments,
    hideArticles,
    hideLedger,
  ]);

  // Build MonthBars dataset for active scope using the shared (earliestYm, endYm) X-axis
  const monthBarsData = useMemo(() => {
    const maxCols = isPhone ? 12 : 24;
    if (effectiveScope === 'contacts') {
      return buildMonthRange({}, monthAxis.earliestYm, monthAxis.endYm, maxCols);
    }
    const pick = (...maps: Array<Record<string, number> | undefined | null>) => {
      for (const m of maps) {
        if (m && Object.keys(m).length > 0) return m;
      }
      return null;
    };
    let map: Record<string, number> = {};
    if (effectiveScope === 'moments') {
      map = hideMoments
        ? {}
        : pick(momentsInfinite.firstPage?.month_facets, overview?.moments?.month_facets) || {};
    } else if (effectiveScope === 'articles') {
      if (hideArticles) {
        map = {};
      } else {
        const serverMap = pick(
          articlesInfinite.firstPage?.month_facets,
          overview?.articles?.month_facets
        );
        if (serverMap) {
          map = serverMap;
        } else {
          const hits = articlesInfinite.items.length
            ? articlesInfinite.items
            : overview?.articles?.hits || [];
          const bucketed: Record<string, number> = {};
          for (const a of hits) {
            if (!a.published_ts) continue;
            const d = new Date(a.published_ts * 1000);
            const ym = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
            bucketed[ym] = (bucketed[ym] || 0) + 1;
          }
          map = bucketed;
        }
      }
    } else if (effectiveScope === 'ledger') {
      map = hideLedger
        ? {}
        : pick(overview?.ledger?.month_facets, ledgerEntriesFull?.month_facets) || {};
    } else if (effectiveScope === 'images' || effectiveScope === 'files') {
      map = msgInfinite.firstPage
        ? msgInfinite.firstPage.facets?.month || {}
        : msgFacetsData?.facets?.month || {};
    } else {
      const msgMap = msgFacetsData?.facets?.month;
      if (msgMap && Object.keys(msgMap).length > 0) {
        map = msgMap;
      } else if (effectiveScope === 'all') {
        const merged: Record<string, number> = {};
        const add = (src: Record<string, number> | undefined | null) => {
          if (!src) return;
          for (const [k, v] of Object.entries(src)) {
            if (v > 0) merged[k] = (merged[k] || 0) + v;
          }
        };
        if (!hideMoments) add(overview?.moments?.month_facets);
        if (!hideArticles) add(overview?.articles?.month_facets);
        if (!hideLedger) add(overview?.ledger?.month_facets);
        map = merged;
      }
    }
    return buildMonthRange(map, monthAxis.earliestYm, monthAxis.endYm, maxCols);
  }, [
    isPhone,
    effectiveScope,
    monthAxis.earliestYm,
    monthAxis.endYm,
    hideMoments,
    hideArticles,
    hideLedger,
    momentsInfinite.firstPage?.month_facets,
    overview?.moments?.month_facets,
    articlesInfinite.firstPage?.month_facets,
    articlesInfinite.items,
    overview?.articles?.month_facets,
    overview?.articles?.hits,
    overview?.ledger?.month_facets,
    ledgerEntriesFull?.month_facets,
    msgInfinite.firstPage,
    msgFacetsData?.facets?.month,
  ]);

  // Assemble currently visible results per section in strict top-to-bottom order
  const showSec = (k: SearchScope) => effectiveScope === 'all' || effectiveScope === k;
  const peopleList =
    !hideContacts && showSec('contacts')
      ? (effectiveScope === 'contacts'
          ? contactsFull?.people
          : overview?.directory?.people?.slice(0, 3)) || []
      : [];
  const roomsList =
    !hideContacts && showSec('contacts')
      ? (effectiveScope === 'contacts'
          ? contactsFull?.rooms
          : overview?.directory?.rooms?.slice(0, 3)) || []
      : [];
  const msgHits = showSec('messages')
    ? (effectiveScope === 'messages'
        ? msgInfinite.items
        : overview?.messages?.hits?.slice(0, 6)) || []
    : [];
  const imgHits = showSec('images')
    ? (effectiveScope === 'images'
        ? msgInfinite.items
        : overview?.images?.hits?.slice(0, 4)) || []
    : [];
  const fileHits = showSec('files')
    ? (effectiveScope === 'files'
        ? msgInfinite.items
        : overview?.files?.hits?.slice(0, 3)) || []
    : [];
  const artHits = useMemo(() => {
    if (hideArticles || !showSec('articles')) return [];
    const raw =
      (effectiveScope === 'articles' ? articlesInfinite.items : overview?.articles?.hits) || [];
    const ordered = relevance
      ? raw
      : raw.slice().sort((a, b) => (b.published_ts ?? 0) - (a.published_ts ?? 0));
    return effectiveScope === 'articles' ? ordered : ordered.slice(0, 3);
  }, [hideArticles, effectiveScope, articlesInfinite.items, overview?.articles?.hits, relevance]);
  const momHits =
    !hideMoments && showSec('moments')
      ? (effectiveScope === 'moments'
          ? momentsInfinite.items
          : overview?.moments?.hits?.slice(0, 3)) || []
      : [];
  const ledgerEntryHits =
    !hideLedger && showSec('ledger')
      ? (effectiveScope === 'ledger'
          ? ledgerEntriesFull?.items
          : overview?.ledger?.entries?.slice(0, 3)) || []
      : [];
  const transferHits =
    !hideLedger && showSec('ledger')
      ? (effectiveScope === 'ledger'
          ? transfersFull?.items
          : overview?.ledger?.transfers?.slice(0, 3)) || []
      : [];

  // Room avatar lookup map passed to SearchPreviewPane for cross-room image refs
  const roomAvatars = useMemo(() => {
    const map: Record<string, string | null> = {};
    const addHit = (h: WebSearchHit) => {
      if (h.room_id && h.room_avatar) map[h.room_id] = h.room_avatar;
    };
    overview?.messages?.hits?.forEach(addHit);
    overview?.images?.hits?.forEach(addHit);
    overview?.files?.hits?.forEach(addHit);
    msgInfinite.items.forEach(addHit);
    overview?.directory?.rooms?.forEach((r) => {
      if (r.room_id && r.avatar_sha256) map[r.room_id] = r.avatar_sha256;
    });
    contactsFull?.rooms?.forEach((r) => {
      if (r.room_id && r.avatar_sha256) map[r.room_id] = r.avatar_sha256;
    });
    return map;
  }, [overview, msgInfinite.items, contactsFull?.rooms]);

  // Flat navigable list for ArrowUp / ArrowDown & default preview selection
  const navItems: PreviewTarget[] = useMemo(() => {
    const out: PreviewTarget[] = [];
    for (const p of peopleList) out.push({ kind: 'person', id: `p:${p.handle}`, person: p });
    for (const r of roomsList) out.push({ kind: 'room', id: `r:${r.room_id}`, room: r });
    for (const h of msgHits) out.push({ kind: 'msg', id: `m:${h.id}`, hit: h });
    for (const h of imgHits) {
      const sha = h.attachment?.blob_sha256 || h.attachment?.thumb_sha256 || '';
      if (sha) out.push({ kind: 'img', id: `i:${h.id}:${sha}`, hit: h, sha });
    }
    for (const h of fileHits) out.push({ kind: 'msg', id: `f:${h.id}`, hit: h });
    for (const a of artHits) out.push({ kind: 'art', id: `a:${a.id}`, art: a });
    for (const m of momHits) out.push({ kind: 'mom', id: `o:${m.id}`, moment: m });
    for (const e of ledgerEntryHits) out.push({ kind: 'entry', id: `e:${e.id}`, entry: e });
    for (const t of transferHits) out.push({ kind: 'transfer', id: `t:${t.transfer_id}`, transfer: t });
    return out;
  }, [
    peopleList,
    roomsList,
    msgHits,
    imgHits,
    fileHits,
    artHits,
    momHits,
    ledgerEntryHits,
    transferHits,
  ]);

  // Default preview follows active scope (auto-picks first message/non-person hit on desktop, never auto-opens on <=1180px!)
  const defaultPreview = useMemo(() => {
    if (!navItems.length) return null;
    if (effectiveScope === 'all') {
      return (
        navItems.find((x) => x.kind === 'msg') ||
        navItems.find((x) => x.kind !== 'person' && x.kind !== 'room') ||
        navItems[0]
      );
    }
    return navItems[0];
  }, [navItems, effectiveScope]);

  const effectivePreview: PreviewTarget | null = useMemo(() => {
    if (!isActive || previewClosed) return null;
    if (isNarrow && !selected) return null;
    if (selected && navItems.some((n) => n.id === selected.id)) return selected;
    return isNarrow ? null : defaultPreview;
  }, [isActive, previewClosed, isNarrow, selected, navItems, defaultPreview]);

  const openTargetPage = useCallback((t: PreviewTarget) => {
    if (t.kind === 'msg' || t.kind === 'img') {
      navigate(`/chat/${encodeURIComponent(t.hit.room_id)}?around=${t.hit.id}`);
    } else if (t.kind === 'person') {
      if (t.person.dm_room_id) navigate(`/chat/${encodeURIComponent(t.person.dm_room_id)}`);
      else navigate(`/search${qs({ sender: t.person.handle })}`);
    } else if (t.kind === 'room') {
      navigate(`/chat/${encodeURIComponent(t.room.room_id)}`);
    } else if (t.kind === 'art') {
      navigate(`/articles/${t.art.id}`);
    } else if (t.kind === 'mom') {
      navigate(`/moments?around=${t.moment.id}`);
    } else if (t.kind === 'entry') {
      navigate(`/ledger${qs({ month: `${new Date(t.entry.occurred_at * 1000).getFullYear()}-${String(new Date(t.entry.occurred_at * 1000).getMonth() + 1).padStart(2, '0')}`, highlight: String(t.entry.id) })}`);
    } else if (t.kind === 'transfer') {
      if (t.transfer.room_id && t.transfer.message_id) {
        navigate(`/chat/${encodeURIComponent(t.transfer.room_id)}?around=${t.transfer.message_id}`);
      } else {
        navigate(t.transfer.kind === 'red_envelope' ? '/ledger/red-packets' : '/ledger/transfers');
      }
    }
  }, []);

  const stepSelection = useCallback(
    (delta: number) => {
      if (!navItems.length) return;
      const curIdx = effectivePreview ? navItems.findIndex((n) => n.id === effectivePreview.id) : -1;
      const nextIdx =
        curIdx < 0
          ? delta > 0
            ? 0
            : navItems.length - 1
          : Math.max(0, Math.min(navItems.length - 1, curIdx + delta));
      const next = navItems[nextIdx];
      if (!next) return;
      setSelected(next);
      setPreviewClosed(false);
      requestAnimationFrame(() => {
        const sc = scrollRef.current;
        const el = sc?.querySelector<HTMLElement>(`[data-nav-id="${CSS.escape(next.id)}"]`);
        if (!sc || !el) return;
        const sb = sc.getBoundingClientRect();
        const eb = el.getBoundingClientRect();
        const topSafe = sb.top + 136;
        const botSafe = sb.bottom - 16;
        if (eb.top < topSafe) sc.scrollTop -= topSafe - eb.top;
        else if (eb.bottom > botSafe) sc.scrollTop += eb.bottom - botSafe;
        if (document.activeElement !== inputRef.current) {
          const focusable = el.matches('button') ? el : el.querySelector<HTMLElement>('.hit');
          focusable?.focus({ preventScroll: true });
        }
      });
    },
    [navItems, effectivePreview]
  );

  // Sticky title cache so room/sender tokens stay human-readable even when combined filters return 0 hits
  const facetTitleCacheRef = useRef<Record<string, string>>({});
  const facetTitles = useMemo(() => {
    if (baseFacetsData?.facet_titles) {
      Object.assign(facetTitleCacheRef.current, baseFacetsData.facet_titles);
    }
    if (msgFacetsData?.facet_titles) {
      Object.assign(facetTitleCacheRef.current, msgFacetsData.facet_titles);
    }
    return { ...facetTitleCacheRef.current };
  }, [baseFacetsData?.facet_titles, msgFacetsData?.facet_titles]);
  const tokens = useMemo(() => {
    const list: Array<{ key: string; label: string; remove: () => void }> = [];
    if (room) {
      list.push({
        key: 'room',
        label: facetTitles[room] || room,
        remove: () => setRoom(null),
      });
    }
    if (sender) {
      list.push({
        key: 'sender',
        label: `来自 ${facetTitles[sender] || sender}`,
        remove: () => setSender(null),
      });
    }
    if (tag) {
      list.push({ key: 'tag', label: `#${tag}`, remove: () => setTag(null) });
    }
    if (kind) {
      list.push({
        key: 'kind',
        label: KIND_LABELS[kind] || kind,
        remove: () => setKind(null),
      });
    }
    if (month) {
      list.push({ key: 'month', label: fmtMonthLabel(month), remove: () => setMonth(null) });
    }
    if (hasImage) {
      list.push({ key: 'img', label: '仅含图片', remove: () => setHasImage(false) });
    }
    if (fromDate) {
      const ts = dayToLocalUnixStart(fromDate);
      list.push({
        key: 'from',
        label: `${ts != null ? fmtDate(ts) : fromDate}起`,
        remove: () => setFromDate(''),
      });
    }
    if (toDate) {
      const ts = dayToLocalUnixStart(toDate);
      list.push({
        key: 'to',
        label: `至${ts != null ? fmtDate(ts) : toDate}`,
        remove: () => setToDate(''),
      });
    }
    return list;
  }, [room, sender, tag, kind, month, hasImage, fromDate, toDate, facetTitles]);

  const clearAll = () => {
    setQInput('');
    setDebouncedQ('');
    setRoom(null);
    setSender(null);
    setKind(null);
    setTag(null);
    setMonth(null);
    setFromDate('');
    setToDate('');
    setHasImage(false);
    setScope('all');
    setSelected(null);
    setFilterOpen(false);
    inputRef.current?.focus();
  };

  const handleSaveSearch = async () => {
    const label =
      qInput.trim() ||
      (tag ? `#${tag}` : room ? facetTitles[room] || room : sender ? facetTitles[sender] || sender : '检索');
    try {
      await apiPost('/api/saved-searches', {
        name: label,
        q: qInput.trim(),
        filters: {
          room: room || undefined,
          sender: sender || undefined,
          kind: kind || undefined,
          tag: tag || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          has_image: hasImage || undefined,
          exclude: parsed.exclude,
        },
      });
      queryClient.invalidate('/api/saved-searches');
      showToast('已保存');
    } catch {
      showToast('保存失败', 'error');
    }
  };

  const handleDeleteSaved = async (id: number) => {
    try {
      await apiFetch(`/api/saved-searches/${id}`, { method: 'DELETE' });
      queryClient.invalidate('/api/saved-searches');
    } catch {
      showToast('删除失败', 'error');
    }
  };

  // Build stable facet columns for the 4-col Filter Popover (keep zero-count rows in place with .nil)
  const facets = msgFacetsData?.facets;
  const candidateFacets = hasBaseTextOrTag
    ? baseFacetsData?.facets || facets
    : frozenFilterOnlyFacetsRef.current || facets;

  const kindFacetList = useMemo(() => {
    const baseMap = candidateFacets?.kind || {};
    const curMap = facets?.kind || {};
    return ALL_KIND_KEYS.filter(
      (k) => (baseMap[k] || 0) > 0 || (curMap[k] || 0) > 0 || kind === k
    ).map((k) => ({
      key: k,
      label: KIND_LABELS[k],
      count: curMap[k] || 0,
    }));
  }, [candidateFacets?.kind, facets?.kind, kind]);

  const roomFacetList = useMemo(() => {
    const baseMap = candidateFacets?.room || {};
    const curMap = facets?.room || {};
    const keys = Object.entries(baseMap)
      .filter(([, c]) => c > 0)
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .slice(0, 6)
      .map(([k]) => k);
    if (room && !keys.includes(room)) {
      keys.push(room);
    }
    return keys.map((k) => ({ key: k, label: facetTitles[k] || k, count: curMap[k] || 0 }));
  }, [candidateFacets?.room, facets?.room, facetTitles, room]);

  const senderFacetList = useMemo(() => {
    const baseMap = candidateFacets?.sender || {};
    const curMap = facets?.sender || {};
    const keys = Object.entries(baseMap)
      .filter(([, c]) => c > 0)
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .slice(0, 6)
      .map(([k]) => k);
    if (sender && !keys.includes(sender)) {
      keys.push(sender);
    }
    return keys.map((k) => ({ key: k, label: facetTitles[k] || k, count: curMap[k] || 0 }));
  }, [candidateFacets?.sender, facets?.sender, facetTitles, sender]);

  const isSelected = (id: string) => Boolean(effectivePreview && effectivePreview.id === id);

  return (
    <div
      ref={rootRef}
      class="wx solo"
      onKeyDown={(e) => {
        if (e.key === 'Escape') {
          if (filterOpen) {
            e.preventDefault();
            closeFilter(true);
          }
          return;
        }
        if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          inputRef.current?.focus();
          return;
        }
        if (!isActive || filterOpen || e.metaKey || e.ctrlKey || e.altKey || e.isComposing) {
          return;
        }
        const target = e.target as HTMLElement | null;
        if (
          (target?.tagName === 'INPUT' && (target as HTMLInputElement).type === 'date') ||
          target?.tagName === 'TEXTAREA' ||
          target?.tagName === 'SELECT' ||
          target?.isContentEditable ||
          target?.closest('.fpanel')
        ) {
          return;
        }
        if (e.key === 'ArrowDown') {
          e.preventDefault();
          stepSelection(1);
        } else if (e.key === 'ArrowUp') {
          e.preventDefault();
          stepSelection(-1);
        } else if (e.key === 'Enter' && effectivePreview) {
          const canOpenOnEnter =
            target === inputRef.current ||
            target === scrollRef.current ||
            Boolean(target?.closest('.hit, .pic')) ||
            !target?.closest('button, a, input, select, textarea');
          if (canOpenOnEnter) {
            e.preventDefault();
            openTargetPage(effectivePreview);
          }
        }
      }}
    >
      <div class="stage">
        <main class="main" aria-label="检索">
          <div
            ref={scrollRef}
            class={`scr flow ${isActive ? 'tall' : ''}`}
            tabIndex={0}
            aria-label="结果"
            onScroll={(e) => saveScroll('search:res', e.currentTarget.scrollTop)}
          >
            {!isActive ? (
              <div class="land">
                <section>
                  <h2>最近</h2>
                  {recentList.length === 0 ? (
                    <p class="meta" style={{ padding: '8px 10px' }}>
                      暂无最近检索
                    </p>
                  ) : (
                    recentList.slice(0, 8).map((r, i) => (
                      <button
                        key={i}
                        type="button"
                        class="fopt"
                        onClick={() => {
                          setQInput(r.q || '');
                          setDebouncedQ(r.q || '');
                          setRoom(r.filters?.room || null);
                          setSender(r.filters?.sender || null);
                          setKind(r.filters?.kind || null);
                          setTag(r.filters?.tag || null);
                          setMonth(r.filters?.month || null);
                          setHasImage(Boolean(r.filters?.has_image));
                        }}
                      >
                        <span class="truncate">
                          {r.q || (r.filters?.tag ? `#${r.filters.tag}` : '筛选检索')}
                        </span>
                      </button>
                    ))
                  )}
                </section>

                <section>
                  <h2>已保存</h2>
                  {!savedSearches || savedSearches.length === 0 ? (
                    <p class="meta" style={{ padding: '8px 10px' }}>
                      暂无已保存检索
                    </p>
                  ) : (
                    savedSearches.map((s) => (
                      <div key={s.id} class="row svd" style={{ gap: 0 }}>
                        <button
                          type="button"
                          class="fopt"
                          onClick={() => {
                            const toDateStr = (unixSec: number) => {
                              const d = new Date(unixSec * 1000);
                              return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
                            };
                            setQInput(s.q || '');
                            setDebouncedQ(s.q || '');
                            setRoom(s.filters?.room || null);
                            setSender(s.filters?.sender || null);
                            setKind(s.filters?.kind || null);
                            setTag(s.filters?.tag || null);
                            setMonth(null);
                            setFromDate(s.filters?.after ? toDateStr(s.filters.after) : '');
                            setToDate(
                              s.filters?.before ? toDateStr(s.filters.before - 86400) : ''
                            );
                            setHasImage(Boolean(s.filters?.has_image));
                            setSelected(null);
                            setPreviewClosed(false);
                            void apiJson(`/api/saved-searches/${s.id}`, {
                              method: 'PATCH',
                              body: { last_seen_ts: Math.floor(Date.now() / 1000) },
                            })
                              .then(() => queryClient.invalidate('/api/saved-searches'))
                              .catch(() => {});
                          }}
                        >
                          <span class="truncate">{s.name}</span>
                          {s.new_count && s.new_count > 0 ? (
                            <span class="chip">新增 {s.new_count}</span>
                          ) : null}
                        </button>
                        <button
                          type="button"
                          class="icon-btn"
                          aria-label={`删除 ${s.name}`}
                          onClick={() => void handleDeleteSaved(s.id)}
                        >
                          <X size={14} strokeWidth={1.6} aria-hidden="true" />
                        </button>
                      </div>
                    ))
                  )}
                </section>

                <section>
                  <h2>标签</h2>
                  {!allTags || allTags.length === 0 ? (
                    <p class="meta" style={{ padding: '8px 10px' }}>
                      暂无标签
                    </p>
                  ) : (
                    <div class="row" style={{ flexWrap: 'wrap', padding: '4px 8px' }}>
                      {allTags.map((t) => (
                        <button
                          key={t.tag}
                          type="button"
                          class="tok"
                          style={{ paddingRight: '13px' }}
                          onClick={() => {
                            setTag(t.tag);
                            setSelected(null);
                            setPreviewClosed(false);
                          }}
                        >
                          #{t.tag}
                          <span class="mono" style={{ opacity: 0.8, fontSize: '12px' }}>
                            {t.count}
                          </span>
                        </button>
                      ))}
                    </div>
                  )}
                </section>
              </div>
            ) : (
              <div class="res">
                <div class="mb">
                  <MonthBars
                    months={monthBarsData}
                    active={month}
                    onPick={(ym) => {
                      setMonth((prev) => (prev === ym ? null : ym));
                      setFromDate('');
                      setToDate('');
                      setSelected(null);
                    }}
                    unit="条"
                  />
                </div>

                {overviewLoading && !overview ? (
                  <LoadingState text="正在检索…" />
                ) : totalAll === 0 ? (
                  <div class="empty">
                    <p>没有结果</p>
                    <button type="button" class="btn btn-secondary" onClick={clearAll}>
                      清空条件
                    </button>
                  </div>
                ) : (
                  <>
                    {/* Contacts & Rooms */}
                    {(peopleList.length > 0 || roomsList.length > 0) && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">会话与联系人</h2>}
                        {peopleList.map((p) => {
                          const navId = `p:${p.handle}`;
                          const t: PreviewTarget = { kind: 'person', id: navId, person: p };
                          return (
                            <div
                              key={navId}
                              data-nav-id={navId}
                              class={`row prow ${isSelected(navId) ? 'on' : ''}`}
                            >
                              <button
                                type="button"
                                class="hit"
                                style={{ alignItems: 'center' }}
                                onClick={() => {
                                  setSelected(t);
                                  setPreviewClosed(false);
                                }}
                                onDblClick={() => openTargetPage(t)}
                              >
                                <Avatar
                                  id={p.handle}
                                  name={p.display_name}
                                  sha256={p.avatar_sha256}
                                  size={44}
                                />
                                <span style={{ minWidth: 0 }}>
                                  <b
                                    class="truncate"
                                    style={{
                                      display: 'block',
                                      fontWeight: 600,
                                      color: 'var(--ink)',
                                      lineHeight: 1.4,
                                    }}
                                  >
                                    {p.display_name}
                                  </b>
                                  <span class="meta">
                                    {p.matched?.text && p.matched.text !== p.display_name
                                      ? p.matched.text
                                      : '联系人'}
                                  </span>
                                </span>
                              </button>
                              <button
                                type="button"
                                class="txb"
                                style={{ flex: 'none' }}
                                onClick={() => {
                                  facetTitleCacheRef.current[p.handle] = p.display_name;
                                  setSender(p.handle);
                                  setQInput('');
                                  setDebouncedQ('');
                                  setScope('all');
                                  setSelected(null);
                                }}
                              >
                                只搜 TA
                              </button>
                            </div>
                          );
                        })}
                        {roomsList.map((r) => {
                          const navId = `r:${r.room_id}`;
                          const t: PreviewTarget = { kind: 'room', id: navId, room: r };
                          const memberCount = getRoomMemberCount(r);
                          return (
                            <div
                              key={navId}
                              data-nav-id={navId}
                              class={`row prow ${isSelected(navId) ? 'on' : ''}`}
                            >
                              <button
                                type="button"
                                class="hit"
                                style={{ alignItems: 'center' }}
                                onClick={() => {
                                  setSelected(t);
                                  setPreviewClosed(false);
                                }}
                                onDblClick={() => openTargetPage(t)}
                              >
                                <Avatar
                                  id={r.room_id}
                                  name={r.title}
                                  sha256={r.avatar_sha256}
                                  size={44}
                                />
                                <span style={{ minWidth: 0 }}>
                                  <b
                                    class="truncate"
                                    style={{
                                      display: 'block',
                                      fontWeight: 600,
                                      color: 'var(--ink)',
                                      lineHeight: 1.4,
                                    }}
                                  >
                                    {r.title}
                                  </b>
                                  <span class="meta">
                                    {r.kind === 'group'
                                      ? memberCount > 0
                                        ? `${memberCount} 人`
                                        : '群聊'
                                      : r.kind === 'biz'
                                        ? '公众号'
                                        : '会话'}
                                  </span>
                                </span>
                              </button>
                              <button
                                type="button"
                                class="txb"
                                style={{ flex: 'none' }}
                                onClick={() => {
                                  facetTitleCacheRef.current[r.room_id] = r.title;
                                  setRoom(r.room_id);
                                  setQInput('');
                                  setDebouncedQ('');
                                  setScope('all');
                                  setSelected(null);
                                }}
                              >
                                只搜这里
                              </button>
                            </div>
                          );
                        })}
                      </>
                    )}

                    {/* Messages */}
                    {msgHits.length > 0 && (
                      <>
                        <h2 class="sec">
                          <span>{effectiveScope === 'all' ? '消息' : ''}</span>
                          <span>
                            <button
                              type="button"
                              class={`txb ${relevance ? '' : 'on'}`}
                              onClick={() => setRelevance(false)}
                            >
                              最新
                            </button>
                            <button
                              type="button"
                              class={`txb ${relevance ? 'on' : ''}`}
                              onClick={() => setRelevance(true)}
                            >
                              最相关
                            </button>
                          </span>
                        </h2>
                        {msgHits.map((h) => {
                          const navId = `m:${h.id}`;
                          const t: PreviewTarget = { kind: 'msg', id: navId, hit: h };
                          const snip = h.snippets?.[0];
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              <Avatar
                                id={h.sender}
                                name={h.sender_name}
                                sha256={h.sender_avatar}
                                size={44}
                              />
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    style={{
                                      fontWeight: 600,
                                      fontSize: '13.5px',
                                      color: 'var(--ink)',
                                      flex: 'none',
                                    }}
                                  >
                                    {h.sender_name}
                                  </b>
                                  {h.room_title && h.room_title !== h.sender_name && (
                                    <span class="meta truncate">{h.room_title}</span>
                                  )}
                                  {snip && <KindChip kind={snip.kind} />}
                                  <span class="mono micro" style={{ marginLeft: 'auto', flex: 'none' }}>
                                    {fmtDate(h.sent_ts)}
                                  </span>
                                </span>
                                <span class="ln t2">
                                  <HighlightText
                                    text={snip?.text || h.forward_title || '[消息]'}
                                    byteSpans={snip?.spans}
                                    query={parsed.q}
                                  />
                                </span>
                              </span>
                            </button>
                          );
                        })}
                        {effectiveScope === 'all' && (counts.messages || 0) > msgHits.length && (
                          <button
                            type="button"
                            class="txb go more"
                            onClick={() => {
                              setScope('messages');
                              setSelected(null);
                            }}
                          >
                            全部 {(counts.messages || 0).toLocaleString('en-US')} 条
                          </button>
                        )}
                        {effectiveScope === 'messages' && (
                          <InfiniteScrollFooter
                            hasMore={msgInfinite.hasMore}
                            loading={msgInfinite.loadingMore}
                            error={Boolean(msgInfinite.moreError)}
                            cursor={msgInfinite.nextCursor}
                            onLoadMore={() => void msgInfinite.loadMore()}
                            compact
                          />
                        )}
                      </>
                    )}

                    {/* Images */}
                    {imgHits.length > 0 && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">图片</h2>}
                        <div class="igrid">
                          {imgHits.map((h) => {
                            const sha = h.attachment?.blob_sha256 || h.attachment?.thumb_sha256;
                            if (!sha) return null;
                            const navId = `i:${h.id}:${sha}`;
                            const t: PreviewTarget = { kind: 'img', id: navId, hit: h, sha };
                            return (
                              <button
                                key={navId}
                                type="button"
                                data-nav-id={navId}
                                class={`pic ${isSelected(navId) ? 'on' : ''}`}
                                aria-label={`${h.room_title} ${fmtDate(h.sent_ts)}`}
                                onClick={() => {
                                  setSelected(t);
                                  setPreviewClosed(false);
                                }}
                                onDblClick={() => openTargetPage(t)}
                              >
                                <img
                                  src={blobUrl(h.attachment?.thumb_sha256 || sha, { thumb: 480 })}
                                  alt=""
                                  loading="lazy"
                                />
                              </button>
                            );
                          })}
                        </div>
                        {effectiveScope === 'images' && (
                          <InfiniteScrollFooter
                            hasMore={msgInfinite.hasMore}
                            loading={msgInfinite.loadingMore}
                            error={Boolean(msgInfinite.moreError)}
                            cursor={msgInfinite.nextCursor}
                            onLoadMore={() => void msgInfinite.loadMore()}
                            compact
                          />
                        )}
                      </>
                    )}

                    {/* Files */}
                    {fileHits.length > 0 && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">文件</h2>}
                        {fileHits.map((h) => {
                          const navId = `f:${h.id}`;
                          const t: PreviewTarget = { kind: 'msg', id: navId, hit: h };
                          const fname = h.attachment?.filename || h.snippets?.[0]?.text || '文件';
                          const ext = fname.includes('.')
                            ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
                            : 'FILE';
                          const subtitle = [
                            h.sender_name,
                            h.room_title,
                            h.attachment?.size_bytes != null
                              ? fmtBytes(h.attachment.size_bytes)
                              : '',
                          ]
                            .filter(Boolean)
                            .join('，');
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              <span class="rm-file-badge">{ext}</span>
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    class="truncate grow"
                                    style={{ fontWeight: 600, fontSize: '14.5px', color: 'var(--ink)' }}
                                  >
                                    {fname}
                                  </b>
                                  <span class="mono micro" style={{ flex: 'none' }}>
                                    {fmtDate(h.sent_ts)}
                                  </span>
                                </span>
                                <span class="meta truncate" style={{ display: 'block', marginTop: '2px' }}>
                                  {subtitle}
                                </span>
                              </span>
                            </button>
                          );
                        })}
                        {effectiveScope === 'files' && (
                          <InfiniteScrollFooter
                            hasMore={msgInfinite.hasMore}
                            loading={msgInfinite.loadingMore}
                            error={Boolean(msgInfinite.moreError)}
                            cursor={msgInfinite.nextCursor}
                            onLoadMore={() => void msgInfinite.loadMore()}
                            compact
                          />
                        )}
                      </>
                    )}

                    {/* Articles */}
                    {artHits.length > 0 && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">文章</h2>}
                        {artHits.map((a) => {
                          const navId = `a:${a.id}`;
                          const t: PreviewTarget = { kind: 'art', id: navId, art: a };
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              {a.cover_sha256 ? (
                                <img
                                  class="thumb"
                                  src={blobUrl(a.cover_sha256, { thumb: 240 })}
                                  alt=""
                                  loading="lazy"
                                />
                              ) : (
                                <Avatar
                                  id={a.publisher_id}
                                  name={a.publisher_name || a.title || '文'}
                                  size={44}
                                />
                              )}
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    class="truncate grow"
                                    style={{ fontWeight: 600, fontSize: '14.5px', color: 'var(--ink)' }}
                                  >
                                    {a.title || '未命名文章'}
                                  </b>
                                  {a.published_ts && (
                                    <span class="mono micro" style={{ flex: 'none' }}>
                                      {fmtDate(a.published_ts)}
                                    </span>
                                  )}
                                </span>
                                <span class="meta truncate" style={{ display: 'block', marginTop: '2px' }}>
                                  {a.publisher_name || a.publisher_id}
                                </span>
                              </span>
                            </button>
                          );
                        })}
                        {effectiveScope === 'articles' && (
                          <InfiniteScrollFooter
                            hasMore={articlesInfinite.hasMore}
                            loading={articlesInfinite.loadingMore}
                            error={Boolean(articlesInfinite.moreError)}
                            cursor={articlesInfinite.nextCursor}
                            onLoadMore={() => void articlesInfinite.loadMore()}
                            compact
                          />
                        )}
                      </>
                    )}

                    {/* Moments */}
                    {momHits.length > 0 && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">朋友圈</h2>}
                        {momHits.map((m) => {
                          const navId = `o:${m.id}`;
                          const t: PreviewTarget = { kind: 'mom', id: navId, moment: m };
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              <Avatar
                                id={m.author}
                                name={m.author_name}
                                sha256={m.author_avatar}
                                size={44}
                              />
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    class="truncate grow"
                                    style={{ fontWeight: 600, fontSize: '14.5px', color: 'var(--ink)' }}
                                  >
                                    {m.text || m.link_title || '[图片动态]'}
                                  </b>
                                  <span class="mono micro" style={{ flex: 'none' }}>
                                    {fmtDate(m.posted_ts)}
                                  </span>
                                </span>
                                <span class="meta truncate" style={{ display: 'block', marginTop: '2px' }}>
                                  {m.author_name}
                                </span>
                              </span>
                            </button>
                          );
                        })}
                        {effectiveScope === 'moments' && (
                          <InfiniteScrollFooter
                            hasMore={momentsInfinite.hasMore}
                            loading={momentsInfinite.loadingMore}
                            error={Boolean(momentsInfinite.moreError)}
                            cursor={momentsInfinite.nextCursor}
                            onLoadMore={() => void momentsInfinite.loadMore()}
                            compact
                          />
                        )}
                      </>
                    )}

                    {/* Ledger (entries + transfers) */}
                    {(ledgerEntryHits.length > 0 || transferHits.length > 0) && (
                      <>
                        {effectiveScope === 'all' && <h2 class="sec">账单</h2>}
                        {ledgerEntryHits.map((e) => {
                          const navId = `e:${e.id}`;
                          const t: PreviewTarget = { kind: 'entry', id: navId, entry: e };
                          const sign = e.tx_kind === 'expense' ? '−' : '+';
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              <span class="avatar s40">
                                <ReceiptText size={18} strokeWidth={1.6} aria-hidden="true" />
                              </span>
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    class="truncate grow"
                                    style={{ fontWeight: 600, fontSize: '14.5px', color: 'var(--ink)' }}
                                  >
                                    {e.counterparty || '账单记录'}
                                  </b>
                                  <span class="mono micro" style={{ flex: 'none' }}>
                                    {sign}
                                    {fmtLedgerAmount(e)}
                                  </span>
                                </span>
                                <span class="meta truncate" style={{ display: 'block', marginTop: '2px' }}>
                                  {fmtDate(e.occurred_at)} {e.category || ''}
                                </span>
                              </span>
                            </button>
                          );
                        })}
                        {transferHits.map((tr) => {
                          const navId = `t:${tr.transfer_id}`;
                          const t: PreviewTarget = { kind: 'transfer', id: navId, transfer: tr };
                          return (
                            <button
                              key={navId}
                              type="button"
                              data-nav-id={navId}
                              class={`hit ${isSelected(navId) ? 'on' : ''}`}
                              onClick={() => {
                                setSelected(t);
                                setPreviewClosed(false);
                              }}
                              onDblClick={() => openTargetPage(t)}
                            >
                              <span class="avatar s40">
                                <ReceiptText size={18} strokeWidth={1.6} aria-hidden="true" />
                              </span>
                              <span style={{ minWidth: 0 }}>
                                <span class="row">
                                  <b
                                    class="truncate grow"
                                    style={{ fontWeight: 600, fontSize: '14.5px', color: 'var(--ink)' }}
                                  >
                                    {tr.counterpart_name || tr.memo || '转账'}
                                  </b>
                                  <span class="mono micro" style={{ flex: 'none' }}>
                                    {tr.amount || tr.status_text || ''}
                                  </span>
                                </span>
                                <span class="meta truncate" style={{ display: 'block', marginTop: '2px' }}>
                                  {fmtDate(tr.begin_ts)} {tr.room_title || ''}
                                </span>
                              </span>
                            </button>
                          );
                        })}
                      </>
                    )}
                  </>
                )}
              </div>
            )}
          </div>

          {/* Floating Search Input + Scope Tabs + Filter Popover */}
          <div class="fh wrap2" style={filterOpen && isActive ? { zIndex: 45 } : undefined}>
            <div class="cap gl sf">
              <Search size={20} strokeWidth={1.6} aria-hidden="true" style={{ flex: 'none' }} />
              {tokens.map((tok) => (
                <button
                  key={tok.key}
                  type="button"
                  class="tok pop-in"
                  aria-label={`移除 ${tok.label}`}
                  onClick={() => {
                    tok.remove();
                    setSelected(null);
                  }}
                >
                  <span>{tok.label}</span>
                  <X size={12} strokeWidth={1.6} aria-hidden="true" />
                </button>
              ))}
              <input
                ref={inputRef}
                type="text"
                value={qInput}
                placeholder={
                  tokens.length > 0 ? '输入关键词' : '消息、图片文字、语音、文件、文章、账单'
                }
                aria-label="检索"
                onInput={(e) => {
                  setQInput(e.currentTarget.value);
                  setSelected(null);
                  setPreviewClosed(false);
                }}
                onKeyDown={(e) => {
                  if (e.key === 'Backspace' && !qInput && tokens.length > 0) {
                    tokens[tokens.length - 1].remove();
                    setSelected(null);
                  }
                }}
              />

              {isActive && (
                <>
                  <button
                    type="button"
                    class="icon-btn"
                    aria-label="清空"
                    title="清空"
                    onClick={clearAll}
                  >
                    <X size={16} strokeWidth={1.6} aria-hidden="true" />
                  </button>
                  <button
                    type="button"
                    class="icon-btn hm"
                    aria-label="保存检索"
                    title="保存检索"
                    onClick={() => void handleSaveSearch()}
                  >
                    <Bookmark size={17} strokeWidth={1.6} aria-hidden="true" />
                  </button>
                  <button
                    ref={filterBtnRef}
                    type="button"
                    class={`btn ${filterOpen ? 'btn-jade' : 'btn-ghost'}`}
                    aria-expanded={filterOpen}
                    onClick={() => {
                      if (filterOpen) closeFilter(true);
                      else setFilterOpen(true);
                    }}
                  >
                    <ListFilter size={15} strokeWidth={1.6} aria-hidden="true" />
                    <span>筛选</span>
                  </button>
                </>
              )}
            </div>

            {isActive && (
              <div class="cap gl scp">
                <div class="segscroll">
                  <SegmentedControl
                    items={scopeItems}
                    value={effectiveScope}
                    onChange={(v) => {
                      setScope(v);
                      setSelected(null);
                      setPreviewClosed(false);
                      if (scrollRef.current) scrollRef.current.scrollTop = 0;
                    }}
                    ariaLabel="检索范围"
                  />
                </div>
              </div>
            )}

            {filterOpen && isActive && (
              <div
                class="popover pop-in fpanel"
                role="dialog"
                aria-label="筛选"
                style={{ transformOrigin: 'right top' }}
              >
                <div class="fcols">
                  <section>
                    <h3>类型</h3>
                    {kindFacetList.length === 0 ? (
                      <p class="micro" style={{ padding: '6px 10px' }}>
                        暂无类型
                      </p>
                    ) : (
                      kindFacetList.map((it) => {
                        const on = kind === it.key;
                        const nil = it.count === 0 && !on;
                        return (
                          <button
                            key={it.key}
                            type="button"
                            class={`fopt ${on ? 'on' : ''} ${nil ? 'nil' : ''}`.trim()}
                            aria-pressed={on}
                            onClick={() => {
                              setKind(on ? null : it.key);
                              setSelected(null);
                            }}
                          >
                            <span class="truncate">{it.label}</span>
                            <em>{it.count}</em>
                          </button>
                        );
                      })
                    )}
                  </section>

                  <section>
                    <h3>会话</h3>
                    {roomFacetList.length === 0 ? (
                      <p class="micro" style={{ padding: '6px 10px' }}>
                        暂无会话
                      </p>
                    ) : (
                      roomFacetList.map((it) => {
                        const on = room === it.key;
                        const nil = it.count === 0 && !on;
                        return (
                          <button
                            key={it.key}
                            type="button"
                            class={`fopt ${on ? 'on' : ''} ${nil ? 'nil' : ''}`.trim()}
                            aria-pressed={on}
                            onClick={() => {
                              setRoom(on ? null : it.key);
                              setSelected(null);
                            }}
                          >
                            <span class="truncate">{it.label}</span>
                            <em>{it.count}</em>
                          </button>
                        );
                      })
                    )}
                  </section>

                  <section>
                    <h3>发送人</h3>
                    {senderFacetList.length === 0 ? (
                      <p class="micro" style={{ padding: '6px 10px' }}>
                        暂无发送人
                      </p>
                    ) : (
                      senderFacetList.map((it) => {
                        const on = sender === it.key;
                        const nil = it.count === 0 && !on;
                        return (
                          <button
                            key={it.key}
                            type="button"
                            class={`fopt ${on ? 'on' : ''} ${nil ? 'nil' : ''}`.trim()}
                            aria-pressed={on}
                            onClick={() => {
                              setSender(on ? null : it.key);
                              setSelected(null);
                            }}
                          >
                            <span class="truncate">{it.label}</span>
                            <em>{it.count}</em>
                          </button>
                        );
                      })
                    )}
                  </section>

                  <section>
                    <h3>日期</h3>
                    <label style={{ display: 'block', padding: '2px 10px' }}>
                      <span class="micro" style={{ display: 'block', marginBottom: '3px' }}>
                        从
                      </span>
                      <input
                        class="fld"
                        type="date"
                        value={fromDate}
                        style={{
                          padding: '7px 10px',
                          color: fromDate ? 'var(--ink)' : 'var(--faint)',
                        }}
                        onInput={(e) => {
                          setFromDate(e.currentTarget.value);
                          setMonth(null);
                          setSelected(null);
                        }}
                      />
                    </label>
                    <label style={{ display: 'block', padding: '8px 10px 2px' }}>
                      <span class="micro" style={{ display: 'block', marginBottom: '3px' }}>
                        到
                      </span>
                      <input
                        class="fld"
                        type="date"
                        value={toDate}
                        style={{
                          padding: '7px 10px',
                          color: toDate ? 'var(--ink)' : 'var(--faint)',
                        }}
                        onInput={(e) => {
                          setToDate(e.currentTarget.value);
                          setMonth(null);
                          setSelected(null);
                        }}
                      />
                    </label>
                    <button
                      type="button"
                      class="row bare"
                      role="switch"
                      aria-checked={hasImage}
                      style={{
                        width: '100%',
                        justifyContent: 'space-between',
                        marginTop: '10px',
                        padding: '8px 10px',
                      }}
                      onClick={() => {
                        setHasImage((v) => !v);
                        setSelected(null);
                      }}
                    >
                      <span style={{ fontSize: '13.5px', color: 'var(--ink)' }}>仅含图片</span>
                      <span class="switch-pill" aria-checked={hasImage} />
                    </button>
                  </section>
                </div>
              </div>
            )}
          </div>
        </main>

        <SearchPreviewPane
          target={effectivePreview}
          roomAvatars={roomAvatars}
          onClose={() => {
            setPreviewClosed(true);
            setSelected(null);
          }}
          onOpenLightbox={onOpenLightbox}
        />

        {filterOpen && isActive && (
          <div class="veil" style={{ zIndex: 42 }} onClick={() => closeFilter(true)} />
        )}
      </div>
    </div>
  );
}
