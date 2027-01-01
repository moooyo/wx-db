import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from 'react';
import {
  Button,
  Field,
  Page,
  Tabs,
  Toolbar,
  fail,
  place as placeToaster,
  say,
  type Item,
  type Tool,
} from '../glass/ui';
import { useFit } from '../hooks/useFit';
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
  fmtMonthKey,
  fmtMonthLabel,
  getLocalTzOffsetMins,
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
  SavedSearchFilters,
  SearchCountsResponse,
  SearchOverviewResponse,
  StructuredFacets,
  TagCountRow,
  TransfersResponse,
  WebMomentRow,
  WebSavedSearchRow,
  WebSearchHit,
  WebSearchResponse,
  WebTransferRow,
} from '../lib/ui-types';
import { Calendar } from '../components/Calendar';
import { Avatar, HighlightText, InfiniteSentinel, KIND_LABELS, KindChip } from '../components/Common';
import { MonthBars, buildMonthRange, type MonthBarEntry } from '../components/MonthBars';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';
import { SearchPreviewPane, type PreviewTarget } from './search/SearchPreviewPane';

export interface SearchPageProps {
  params: URLSearchParams;
  onOpenViewer: (media: LightboxMedia) => void;
  onRetryLink: () => void;
  isOffline: boolean;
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

const VALID_SEARCH_SCOPES: ReadonlySet<SearchScope> = new Set<SearchScope>([
  'all',
  'messages',
  'contacts',
  'images',
  'files',
  'moments',
  'articles',
  'ledger',
]);

const SCOPE_LABELS: Record<SearchScope, string> = {
  all: '全部',
  messages: '消息',
  contacts: '联系人与群',
  images: '图片',
  files: '文件',
  moments: '朋友圈',
  articles: '文章',
  ledger: '账单',
};

function normalizeSearchScope(raw: string | null | undefined): SearchScope {
  const trimmed = (raw || '').trim() as SearchScope;
  return VALID_SEARCH_SCOPES.has(trimmed) ? trimmed : 'all';
}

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

function fmtDayShort(ymd: string): string {
  const ts = dayToLocalUnixStart(ymd);
  return ts != null ? fmtDate(ts) : ymd;
}

function buildQueryInputWithExclude(
  q: string | null | undefined,
  exclude: string[] | null | undefined
): string {
  const parts: string[] = [];
  const base = (q || '').trim();
  if (base) parts.push(base);
  for (const raw of exclude || []) {
    const term = raw.trim();
    if (!term) continue;
    parts.push(/\s/.test(term) ? `-"${term}"` : `-${term}`);
  }
  return parts.join(' ');
}

function savedSearchSignature(
  q: string | null | undefined,
  filters: SavedSearchFilters | null | undefined,
  scopeOverride?: SearchScope
): string {
  const parsedInput = parseQueryInput(q || '');
  const mergedExclude = Array.from(
    new Set(
      [...parsedInput.exclude, ...(filters?.exclude || [])]
        .map((x) => x.trim())
        .filter(Boolean)
    )
  ).sort();
  return JSON.stringify({
    q: parsedInput.q,
    room: filters?.room || null,
    sender: filters?.sender || null,
    kind: filters?.kind || null,
    tag: filters?.tag || null,
    after: filters?.after ?? null,
    before: filters?.before ?? null,
    has_image: Boolean(filters?.has_image),
    exclude: mergedExclude,
    scope: normalizeSearchScope(scopeOverride ?? filters?.scope),
  });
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

export function SearchPage({ params, onOpenViewer, onRetryLink, isOffline }: SearchPageProps) {
  const inputRef = useRef<HTMLInputElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const { nar, slim, pageRef } = useFit();

  const hasUrlParams = Boolean(
    params.get('q') ||
      params.get('room') ||
      params.get('sender') ||
      params.get('kind') ||
      params.get('tag') ||
      params.get('month') ||
      params.get('scope')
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
    normalizeSearchScope(params.get('scope') ?? mem?.scope)
  );
  const [relevance, setRelevance] = useState<boolean>(mem?.relevance ?? false);
  const [filterOpen, setFilterOpen] = useState(false);

  const [selected, setSelected] = useState<PreviewTarget | null>(null);
  const [previewClosed, setPreviewClosed] = useState(false);
  const [recentList, setRecentList] = useState<RecentSearchEntry[]>(loadRecentSearches);

  const resetResultView = useCallback(() => {
    setSelected(null);
    setPreviewClosed(false);
    if (scrollRef.current) {
      scrollRef.current.scrollTop = 0;
    }
    saveScroll('search:res', 0);
  }, []);

  // Sync URL query params when navigated externally (Chat / Archive / Nav / Back button)
  const paramsStr = params.toString();
  const prevParamsStrRef = useRef<string>(paramsStr);
  const lastWrittenUrlRef = useRef<string>(paramsStr);
  useEffect(() => {
    if (paramsStr === prevParamsStrRef.current) return;
    prevParamsStrRef.current = paramsStr;
    if (paramsStr === lastWrittenUrlRef.current) return;
    const uq = params.get('q');
    const ur = params.get('room');
    const us = params.get('sender');
    const uk = params.get('kind');
    const ut = params.get('tag');
    const um = params.get('month');
    const usc = params.get('scope');
    setQInput(uq ?? '');
    setDebouncedQ(uq ?? '');
    setRoom(ur);
    setSender(us);
    setKind(uk);
    setTag(ut);
    setMonth(um);
    setFromDate('');
    setToDate('');
    setHasImage(false);
    setScope(normalizeSearchScope(usc));
    setFilterOpen(false);
    resetResultView();
  }, [paramsStr, resetResultView]);

  // Write current criteria back to the URL so reload & browser back preserve state
  useEffect(() => {
    const query = qs({
      q: debouncedQ.trim() || undefined,
      room: room || undefined,
      sender: sender || undefined,
      kind: kind || undefined,
      tag: tag || undefined,
      month: month || undefined,
      scope: scope !== 'all' ? scope : undefined,
    });
    const stripped = query.startsWith('?') ? query.slice(1) : query;
    lastWrittenUrlRef.current = stripped;
    if (window.location.pathname === '/search') {
      navigate(`/search${query}`, { replace: true });
    }
  }, [debouncedQ, room, sender, kind, tag, month, scope]);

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

  // Respond to global Cmd/Ctrl+K focus event when already on /search
  useEffect(() => {
    const onFocusSearch = () => {
      inputRef.current?.focus();
      inputRef.current?.select();
    };
    window.addEventListener('wx-focus-search', onFocusSearch);
    return () => window.removeEventListener('wx-focus-search', onFocusSearch);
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
  const hasCriteria = Boolean(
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
  const isEmptyMediaBrowse = (scope === 'images' || scope === 'files') && !hasCriteria;
  const isActive = hasCriteria || isEmptyMediaBrowse;

  // Auto-focus search input when landing in idle state
  useEffect(() => {
    if (!isActive) {
      inputRef.current?.focus({ preventScroll: true });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const hasChatOnlyFilter = Boolean(room || kind || hasImage);
  const hasSenderFilter = Boolean(sender);
  const hideContacts = hasChatOnlyFilter || hasSenderFilter || Boolean(tag);
  const hideMoments = hasChatOnlyFilter;
  const hideArticles = hasChatOnlyFilter || hasSenderFilter;
  const hideLedger = hasChatOnlyFilter || hasSenderFilter || Boolean(tag);

  // Record recent search when active query settles
  useEffect(() => {
    if (!parsed.q && !tag && !room && !sender) return;
    const t = window.setTimeout(() => {
      pushRecentSearch({
        q: debouncedQ.trim(),
        filters: {
          room: room || undefined,
          sender: sender || undefined,
          month: month || undefined,
          from: fromDate || undefined,
          to: toDate || undefined,
          kind: kind || undefined,
          tag: tag || undefined,
          scope: scope !== 'all' ? scope : undefined,
          has_image: hasImage || undefined,
        },
      });
      setRecentList(loadRecentSearches());
    }, 900);
    return () => window.clearTimeout(t);
  }, [debouncedQ, parsed.q, room, sender, month, fromDate, toDate, kind, tag, scope, hasImage]);

  const timeRange = useMemo(() => {
    if (month) return monthToUnixRange(month);
    const after = fromDate ? dayToLocalUnixStart(fromDate) : null;
    const beforeRaw = toDate ? dayToLocalUnixStart(toDate) : null;
    const before = beforeRaw != null ? beforeRaw + 86400 : null;
    return { after, before };
  }, [month, fromDate, toDate]);

  const tz = useMemo(() => getLocalTzOffsetMins(), []);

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
      tz,
    }),
    [parsed, room, sender, kind, tag, timeRange, hasImage, relevance, tz]
  );

  // Landing data
  const { data: savedSearches, loading: savedLoading } = useQuery<WebSavedSearchRow[]>(
    '/api/saved-searches',
    (signal) => apiJson<WebSavedSearchRow[]>('/api/saved-searches', { signal }),
    { staleTimeMs: 30_000 }
  );
  const { data: allTags, loading: tagsLoading } = useQuery<TagCountRow[]>(
    '/api/tags',
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }),
    { staleTimeMs: 30_000 }
  );

  const overviewUrl = isActive ? `/api/search/overview${qs(commonParams)}` : null;
  const {
    data: overview,
    loading: overviewLoading,
    error: overviewError,
    refetch: refetchOverview,
  } = useQuery<SearchOverviewResponse>(
    overviewUrl,
    (signal) => apiJson<SearchOverviewResponse>(overviewUrl!, { signal }),
    { staleTimeMs: 20_000 }
  );
  // Prevent transition renders from evaluating fallback against the previous query key's overview counts.
  const [settledOverviewUrl, setSettledOverviewUrl] = useState<string | null>(overviewUrl);
  useEffect(() => {
    setSettledOverviewUrl(overviewUrl);
  }, [overviewUrl]);

  const rawCounts = settledOverviewUrl === overviewUrl ? overview?.counts : undefined;
  const isScopeBlocked =
    (scope === 'contacts' && hideContacts) ||
    (scope === 'moments' && hideMoments) ||
    (scope === 'articles' && hideArticles) ||
    (scope === 'ledger' && hideLedger) ||
    (scope === 'images' && Boolean(kind && kind !== 'ocr')) ||
    (scope === 'files' && Boolean(kind && kind !== 'file'));

  const preCounts = useMemo(
    () => ({
      messages: rawCounts?.messages || 0,
      contacts: hideContacts ? 0 : rawCounts?.contacts || 0,
      images: kind && kind !== 'ocr' ? 0 : rawCounts?.images || 0,
      files: kind && kind !== 'file' ? 0 : rawCounts?.files || 0,
      moments: hideMoments ? 0 : rawCounts?.moments || 0,
      articles: hideArticles ? 0 : rawCounts?.articles || 0,
      ledger: hideLedger ? 0 : rawCounts?.ledger || 0,
    }),
    [rawCounts, hideContacts, hideMoments, hideArticles, hideLedger, kind]
  );

  const countsReady = Boolean(rawCounts);
  const shouldFallbackToAll = Boolean(
    isActive &&
      scope !== 'all' &&
      !isEmptyMediaBrowse &&
      (isScopeBlocked || (countsReady && (preCounts[scope] || 0) === 0))
  );
  const effectiveScope: SearchScope = shouldFallbackToAll ? 'all' : scope;

  // Reset scope back to 'all' when active filters/query leave the selected scope empty or blocked.
  useEffect(() => {
    if (shouldFallbackToAll) {
      setScope('all');
    }
  }, [shouldFallbackToAll]);

  const isMediaFacetsScope =
    (effectiveScope === 'images' && !parsed.q && (!kind || kind === 'ocr')) ||
    (effectiveScope === 'files' && !parsed.q && (!kind || kind === 'file'));
  const msgFacetsParams = useMemo(() => {
    if (effectiveScope === 'images' && !parsed.q && (!kind || kind === 'ocr')) {
      return { ...commonParams, has_image: true, limit: 1, facets: 'true' };
    }
    if (effectiveScope === 'files' && !parsed.q && (!kind || kind === 'file')) {
      return { ...commonParams, kind: 'file', limit: 1, facets: 'true' };
    }
    return { ...commonParams, limit: 1, facets: 'true' };
  }, [commonParams, effectiveScope, parsed.q, kind]);
  const msgFacetsUrl = isActive ? `/api/search${qs(msgFacetsParams)}` : null;
  const {
    data: msgFacetsData,
    isFetching: msgFacetsFetching,
    error: msgFacetsError,
    refetch: refetchMsgFacets,
  } = useQuery<WebSearchResponse>(
    msgFacetsUrl,
    (signal) => apiJson<WebSearchResponse>(msgFacetsUrl!, { signal }),
    { staleTimeMs: 20_000, keepPreviousData: true }
  );

  const hasBaseTextOrTag = Boolean(parsed.q || parsed.exclude.length > 0 || tag);
  const baseFacetsUrl =
    isActive && hasBaseTextOrTag
      ? `/api/search${qs({
          q: parsed.q || undefined,
          exclude: parsed.exclude.length ? parsed.exclude.join(' ') : undefined,
          tag: tag || undefined,
          tz,
          limit: 1,
          facets: 'true',
        })}`
      : null;
  const {
    data: baseFacetsData,
    error: baseFacetsError,
    refetch: refetchBaseFacets,
  } = useQuery<WebSearchResponse>(
    baseFacetsUrl,
    (signal) => apiJson<WebSearchResponse>(baseFacetsUrl!, { signal }),
    { staleTimeMs: 20_000, keepPreviousData: true }
  );

  // Scope-specific paginated queries (gated on effectiveScope so blocked/empty scopes never fire)
  const msgQueryBaseParams = useMemo(() => {
    if (effectiveScope === 'images') {
      return {
        ...commonParams,
        kind: parsed.q ? 'ocr' : commonParams.kind,
        has_image: parsed.q ? commonParams.has_image : true,
        limit: 40,
      };
    }
    if (effectiveScope === 'files') {
      return {
        ...commonParams,
        kind: commonParams.kind || 'file',
        limit: 30,
      };
    }
    return {
      ...commonParams,
      limit: 30,
    };
  }, [commonParams, effectiveScope, parsed.q]);

  const msgNeedsFirstPageFacets = effectiveScope === 'images' || effectiveScope === 'files';
  const msgPageKey =
    isActive &&
    (effectiveScope === 'messages' || effectiveScope === 'images' || effectiveScope === 'files')
      ? `/api/search${qs({
          ...msgQueryBaseParams,
          facets: msgNeedsFirstPageFacets ? 'true' : 'false',
        })}`
      : null;

  const msgInfinite = useInfiniteQuery<WebSearchResponse, WebSearchHit, string>({
    key: msgPageKey,
    enabled: Boolean(msgPageKey),
    fetchPage: (cursor, signal) =>
      apiJson<WebSearchResponse>(
        `/api/search${qs({
          ...msgQueryBaseParams,
          facets: !cursor && msgNeedsFirstPageFacets ? 'true' : 'false',
          cursor: cursor ?? undefined,
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (h) => h.id,
  });

  const [settledFacetsUrl, setSettledFacetsUrl] = useState<string | null>(msgFacetsUrl);
  useEffect(() => {
    setSettledFacetsUrl(msgFacetsUrl);
  }, [msgFacetsUrl]);

  const activeFacets = isMediaFacetsScope
    ? msgFacetsData?.facets || msgInfinite.firstPage?.facets
    : msgFacetsData?.facets;

  const [frozenFilterOnlyFacets, setFrozenFilterOnlyFacets] = useState<{
    scopeKey: string;
    facets: StructuredFacets;
  } | null>(null);
  const facetsScopeKey = isMediaFacetsScope ? effectiveScope : 'default';

  useEffect(() => {
    if (!isActive || hasBaseTextOrTag) {
      setFrozenFilterOnlyFacets(null);
      return;
    }
    if (frozenFilterOnlyFacets && frozenFilterOnlyFacets.scopeKey !== facetsScopeKey) {
      setFrozenFilterOnlyFacets(null);
      return;
    }
    if (
      !frozenFilterOnlyFacets &&
      settledFacetsUrl === msgFacetsUrl &&
      !msgFacetsFetching &&
      activeFacets
    ) {
      setFrozenFilterOnlyFacets({ scopeKey: facetsScopeKey, facets: activeFacets });
    }
  }, [
    isActive,
    hasBaseTextOrTag,
    facetsScopeKey,
    frozenFilterOnlyFacets,
    settledFacetsUrl,
    msgFacetsUrl,
    msgFacetsFetching,
    activeFacets,
  ]);

  const contactsUrl =
    isActive && effectiveScope === 'contacts' && !hideContacts
      ? `/api/directory${qs({ q: parsed.q || '', limit: 60 })}`
      : null;
  const {
    data: contactsFull,
    loading: contactsLoading,
    error: contactsError,
    refetch: refetchContacts,
  } = useQuery<DirectoryResponse>(
    contactsUrl,
    (signal) => apiJson<DirectoryResponse>(contactsUrl!, { signal }),
    { staleTimeMs: 30_000 }
  );

  const momentsPageKey =
    isActive && effectiveScope === 'moments' && !hideMoments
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
    isActive && effectiveScope === 'articles' && !hideArticles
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

  const ledgerEntriesKey =
    isActive && effectiveScope === 'ledger' && !hideLedger
      ? `/api/ledger/entries${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 50,
        })}`
      : null;
  const ledgerEntriesInfinite = useInfiniteQuery<LedgerEntriesResponse, LedgerEntry, string>({
    key: ledgerEntriesKey,
    enabled: Boolean(ledgerEntriesKey),
    fetchPage: (cursor, signal) =>
      apiJson<LedgerEntriesResponse>(
        `/api/ledger/entries${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          cursor: cursor ?? undefined,
          limit: 50,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (e) => e.id,
  });

  const transfersKey =
    isActive && effectiveScope === 'ledger' && !hideLedger
      ? `/api/transfers${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          limit: 50,
        })}`
      : null;
  const transfersInfinite = useInfiniteQuery<TransfersResponse, WebTransferRow, string>({
    key: transfersKey,
    enabled: Boolean(transfersKey),
    fetchPage: (cursor, signal) =>
      apiJson<TransfersResponse>(
        `/api/transfers${qs({
          q: parsed.q || undefined,
          after: timeRange.after ?? undefined,
          before: timeRange.before ?? undefined,
          cursor: cursor ?? undefined,
          limit: 50,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (t) => t.transfer_id,
  });

  const counts: SearchCountsResponse = useMemo(
    () => ({
      messages: preCounts.messages,
      contacts: preCounts.contacts,
      images:
        rawCounts?.images ??
        (effectiveScope === 'images'
          ? msgInfinite.firstPage?.total || msgInfinite.items.length
          : 0),
      files:
        rawCounts?.files ??
        (effectiveScope === 'files'
          ? msgInfinite.firstPage?.total || msgInfinite.items.length
          : 0),
      moments: preCounts.moments,
      articles: preCounts.articles,
      ledger: preCounts.ledger,
    }),
    [
      preCounts,
      rawCounts?.images,
      rawCounts?.files,
      effectiveScope,
      msgInfinite.firstPage?.total,
      msgInfinite.items.length,
    ]
  );

  // `counts.messages` already includes `kind='file'` messages; do not double-count `counts.files`.
  const totalAll =
    (counts.messages || 0) +
    (counts.contacts || 0) +
    (counts.images || 0) +
    (counts.moments || 0) +
    (counts.articles || 0) +
    (counts.ledger || 0);

  const fmtCount = (n: number | undefined) => {
    if (!n) return undefined;
    return n > 9999 ? '9999+' : n;
  };

  // Shared 12..24 month axis across scopes
  const monthAxis = useMemo(() => {
    const yms: string[] = [];
    const collect = (m: Record<string, number> | undefined | null) => {
      if (!m) return;
      for (const [k, v] of Object.entries(m)) {
        if (v > 0 && /^\d{4}-\d{2}$/.test(k)) yms.push(k);
      }
    };
    collect(activeFacets?.month);
    if (!hideMoments) collect(overview?.moments?.month_facets);
    if (!hideArticles) collect(overview?.articles?.month_facets);
    if (!hideLedger) collect(overview?.ledger?.month_facets);

    const now = new Date();
    const nowYm = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
    if (yms.length === 0) return { earliestYm: null as string | null, endYm: nowYm };
    yms.sort();
    const earliestYm = yms[0];
    const maxYm = yms[yms.length - 1];
    const toTotal = (ym: string) => Number(ym.slice(0, 4)) * 12 + (Number(ym.slice(5, 7)) - 1);
    const nowTotal = toTotal(nowYm);
    const maxTotal = toTotal(maxYm);
    const endYm = maxTotal > nowTotal || nowTotal - maxTotal >= 12 ? maxYm : nowYm;
    return { earliestYm, endYm };
  }, [
    activeFacets?.month,
    overview?.moments?.month_facets,
    overview?.articles?.month_facets,
    overview?.ledger?.month_facets,
    hideMoments,
    hideArticles,
    hideLedger,
  ]);

  const monthBarsData = useMemo(() => {
    const maxCols = slim ? 12 : 24;
    if (effectiveScope === 'contacts') return [];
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
      map = hideArticles
        ? {}
        : pick(articlesInfinite.firstPage?.month_facets, overview?.articles?.month_facets) || {};
    } else if (effectiveScope === 'ledger') {
      map = hideLedger
        ? {}
        : pick(overview?.ledger?.month_facets, ledgerEntriesInfinite.firstPage?.month_facets) || {};
    } else if (effectiveScope === 'images' || effectiveScope === 'files') {
      map = msgInfinite.firstPage
        ? msgInfinite.firstPage.facets?.month || {}
        : activeFacets?.month || {};
    } else {
      const msgMap = activeFacets?.month;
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
    slim,
    effectiveScope,
    monthAxis.earliestYm,
    monthAxis.endYm,
    hideMoments,
    hideArticles,
    hideLedger,
    momentsInfinite.firstPage?.month_facets,
    overview?.moments?.month_facets,
    articlesInfinite.firstPage?.month_facets,
    overview?.articles?.month_facets,
    overview?.ledger?.month_facets,
    ledgerEntriesInfinite.firstPage?.month_facets,
    msgInfinite.firstPage,
    activeFacets?.month,
  ]);

  // Calendar months across available years clamped to <= nowYm, preferring disjunctive month facets
  const calendarMonths: MonthBarEntry[] = useMemo(() => {
    const mediaMonthMap =
      effectiveScope === 'images' || effectiveScope === 'files'
        ? msgInfinite.firstPage?.facets?.month
        : undefined;
    const map = mediaMonthMap ?? activeFacets?.month ?? baseFacetsData?.facets?.month ?? {};
    const now = new Date();
    const nowY = now.getFullYear();
    const nowM = now.getMonth() + 1;
    const nowYm = `${nowY}-${String(nowM).padStart(2, '0')}`;
    const keys = [
      ...Object.keys(map),
      ...Object.keys(baseFacetsData?.facets?.month || {}),
    ]
      .filter((k) => /^\d{4}-\d{2}$/.test(k) && k <= nowYm)
      .sort();
    const minY = keys.length > 0 ? Number(keys[0].slice(0, 4)) : nowY;
    const out: MonthBarEntry[] = [];
    for (let y = minY; y <= nowY; y++) {
      const endM = y === nowY ? nowM : 12;
      for (let m = 1; m <= endM; m++) {
        const k = `${y}-${String(m).padStart(2, '0')}`;
        out.push({ key: k, value: map[k] ?? 0 });
      }
    }
    return out;
  }, [
    effectiveScope,
    msgInfinite.firstPage?.facets?.month,
    activeFacets?.month,
    baseFacetsData?.facets?.month,
  ]);

  // Day-level hit counts for Calendar (message-backed scopes only; null while loading or non-message hits)
  const calendarDaySource = useMemo((): Record<string, number> | null => {
    if (
      effectiveScope === 'contacts' ||
      effectiveScope === 'moments' ||
      effectiveScope === 'articles' ||
      effectiveScope === 'ledger'
    ) {
      return null;
    }
    const dayMap =
      effectiveScope === 'images' || effectiveScope === 'files'
        ? (msgInfinite.firstPage?.facets?.day ?? activeFacets?.day ?? baseFacetsData?.facets?.day)
        : (activeFacets?.day ?? baseFacetsData?.facets?.day);
    if (!dayMap) return null;
    if (effectiveScope === 'all') {
      const hasMessageDay = Object.values(dayMap).some((v) => v > 0);
      if (!hasMessageDay) {
        if (!countsReady && overviewLoading) return null;
        const hasNonMessageHits =
          (counts.contacts || 0) > 0 ||
          (counts.moments || 0) > 0 ||
          (counts.articles || 0) > 0 ||
          (counts.ledger || 0) > 0 ||
          (!hideMoments && Object.keys(overview?.moments?.month_facets || {}).length > 0) ||
          (!hideArticles && Object.keys(overview?.articles?.month_facets || {}).length > 0) ||
          (!hideLedger && Object.keys(overview?.ledger?.month_facets || {}).length > 0);
        if (hasNonMessageHits) return null;
      }
    }
    return dayMap;
  }, [
    effectiveScope,
    msgInfinite.firstPage?.facets?.day,
    activeFacets?.day,
    baseFacetsData?.facets?.day,
    countsReady,
    overviewLoading,
    counts.contacts,
    counts.moments,
    counts.articles,
    counts.ledger,
    hideMoments,
    hideArticles,
    hideLedger,
    overview?.moments?.month_facets,
    overview?.articles?.month_facets,
    overview?.ledger?.month_facets,
  ]);

  const calendarDaysByMonth = useMemo(() => {
    if (!calendarDaySource) return null;
    const byMonth = new Map<string, Record<number, number>>();
    for (const [ymd, cnt] of Object.entries(calendarDaySource)) {
      if (cnt <= 0 || !/^\d{4}-\d{2}-\d{2}$/.test(ymd)) continue;
      const ym = ymd.slice(0, 7);
      const dayNum = Number(ymd.slice(8, 10));
      if (dayNum < 1 || dayNum > 31) continue;
      let monthDays = byMonth.get(ym);
      if (!monthDays) {
        monthDays = {};
        byMonth.set(ym, monthDays);
      }
      monthDays[dayNum] = cnt;
    }
    return byMonth;
  }, [calendarDaySource]);

  const calendarDaysOf = useCallback(
    (ym: string): Record<number, number> | null => {
      if (!calendarDaysByMonth) return null;
      return calendarDaysByMonth.get(ym) ?? {};
    },
    [calendarDaysByMonth]
  );

  const showSec = (k: SearchScope) => effectiveScope === 'all' || effectiveScope === k;
  // Combined cap of 3 items for contacts & rooms in overview (`all`)
  const peopleList = useMemo(() => {
    if (hideContacts || !showSec('contacts')) return [];
    if (effectiveScope === 'contacts') return contactsFull?.people || [];
    return (overview?.directory?.people || []).slice(0, 3);
  }, [hideContacts, effectiveScope, contactsFull?.people, overview?.directory?.people]);
  const roomsList = useMemo(() => {
    if (hideContacts || !showSec('contacts')) return [];
    if (effectiveScope === 'contacts') return contactsFull?.rooms || [];
    const remaining = Math.max(0, 3 - peopleList.length);
    return (overview?.directory?.rooms || []).slice(0, remaining);
  }, [
    hideContacts,
    effectiveScope,
    contactsFull?.rooms,
    overview?.directory?.rooms,
    peopleList.length,
  ]);
  const fileHits = showSec('files')
    ? (effectiveScope === 'files' ? msgInfinite.items : overview?.files?.hits?.slice(0, 3)) || []
    : [];
  const fileHitIds = useMemo(() => new Set(fileHits.map((f) => f.id)), [fileHits]);
  // In overview (`all`), exclude files already shown in the Files section from Messages
  const msgHits = useMemo(() => {
    if (!showSec('messages')) return [];
    const raw =
      (effectiveScope === 'messages' ? msgInfinite.items : overview?.messages?.hits) || [];
    if (effectiveScope === 'all') {
      return raw
        .filter(
          (h) =>
            !fileHitIds.has(h.id) &&
            !(h.snippets && h.snippets.length > 0 && h.snippets.every((s) => s.kind === 'file'))
        )
        .slice(0, 6);
    }
    return raw;
  }, [effectiveScope, msgInfinite.items, overview?.messages?.hits, fileHitIds]);

  const imgHits = showSec('images')
    ? (effectiveScope === 'images' ? msgInfinite.items : overview?.images?.hits?.slice(0, 4)) || []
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
  // Combined cap of 3 items for ledger in overview (`all`)
  const ledgerEntryHits = useMemo(() => {
    if (hideLedger || !showSec('ledger')) return [];
    if (effectiveScope === 'ledger') return ledgerEntriesInfinite.items;
    return (overview?.ledger?.entries || []).slice(0, 3);
  }, [hideLedger, effectiveScope, ledgerEntriesInfinite.items, overview?.ledger?.entries]);
  const transferHits = useMemo(() => {
    if (hideLedger || !showSec('ledger')) return [];
    if (effectiveScope === 'ledger') return transfersInfinite.items;
    const remaining = Math.max(0, 3 - ledgerEntryHits.length);
    return (overview?.ledger?.transfers || []).slice(0, remaining);
  }, [
    hideLedger,
    effectiveScope,
    transfersInfinite.items,
    overview?.ledger?.transfers,
    ledgerEntryHits.length,
  ]);

  const activeScopeMiss = (() => {
    if (!isActive) return false;
    if (effectiveScope === 'all') {
      return Boolean(overviewError && !overview);
    }
    if (
      effectiveScope === 'messages' ||
      effectiveScope === 'images' ||
      effectiveScope === 'files'
    ) {
      return Boolean(
        msgInfinite.error && !msgInfinite.firstPage && msgInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'contacts') {
      return Boolean(contactsError && !contactsFull);
    }
    if (effectiveScope === 'moments') {
      return Boolean(
        momentsInfinite.error && !momentsInfinite.firstPage && momentsInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'articles') {
      return Boolean(
        articlesInfinite.error &&
          !articlesInfinite.firstPage &&
          articlesInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'ledger') {
      return Boolean(
        (ledgerEntriesInfinite.error && transfersInfinite.error) ||
          ((ledgerEntriesInfinite.error || transfersInfinite.error) &&
            ledgerEntryHits.length === 0 &&
            transferHits.length === 0 &&
            !ledgerEntriesInfinite.loading &&
            !transfersInfinite.loading)
      );
    }
    return false;
  })();

  const activeScopeLoading = (() => {
    if (!isActive) return false;
    if (effectiveScope === 'all') {
      return Boolean(overviewLoading && !overview);
    }
    if (
      effectiveScope === 'messages' ||
      effectiveScope === 'images' ||
      effectiveScope === 'files'
    ) {
      return Boolean(
        msgInfinite.loading && !msgInfinite.firstPage && msgInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'contacts') {
      return Boolean(contactsLoading && !contactsFull);
    }
    if (effectiveScope === 'moments') {
      return Boolean(
        momentsInfinite.loading &&
          !momentsInfinite.firstPage &&
          momentsInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'articles') {
      return Boolean(
        articlesInfinite.loading &&
          !articlesInfinite.firstPage &&
          articlesInfinite.items.length === 0
      );
    }
    if (effectiveScope === 'ledger') {
      return Boolean(
        (ledgerEntriesInfinite.loading || transfersInfinite.loading) &&
          ledgerEntryHits.length === 0 &&
          transferHits.length === 0
      );
    }
    return false;
  })();

  const showLandingSkeleton = !isActive && savedLoading && tagsLoading && recentList.length === 0;
  const showActiveMiss = activeScopeMiss;
  const showActiveSkeleton = Boolean(isActive && !showActiveMiss && activeScopeLoading);

  const scopeItems: Item[] = useMemo(
    () => [
      { v: 'all', n: '全部', k: showActiveMiss ? undefined : fmtCount(totalAll) },
      {
        v: 'messages',
        n: '消息',
        k: showActiveMiss ? undefined : fmtCount(counts.messages),
        dim: !showActiveMiss && !counts.messages,
      },
      {
        v: 'contacts',
        n: '联系人与群',
        k: showActiveMiss ? undefined : fmtCount(counts.contacts),
        dim: !showActiveMiss && !counts.contacts,
      },
      {
        v: 'images',
        n: '图片',
        k: showActiveMiss ? undefined : fmtCount(counts.images),
        dim: !showActiveMiss && !counts.images,
      },
      {
        v: 'files',
        n: '文件',
        k: showActiveMiss ? undefined : fmtCount(counts.files),
        dim: !showActiveMiss && !counts.files,
      },
      {
        v: 'moments',
        n: '朋友圈',
        k: showActiveMiss ? undefined : fmtCount(counts.moments),
        dim: !showActiveMiss && !counts.moments,
      },
      {
        v: 'articles',
        n: '文章',
        k: showActiveMiss ? undefined : fmtCount(counts.articles),
        dim: !showActiveMiss && !counts.articles,
      },
      {
        v: 'ledger',
        n: '账单',
        k: showActiveMiss ? undefined : fmtCount(counts.ledger),
        dim: !showActiveMiss && !counts.ledger,
      },
    ],
    [counts, totalAll, showActiveMiss]
  );

  const handleRetryActive = useCallback(() => {
    onRetryLink();
    if (overviewError) void refetchOverview();
    if (msgFacetsError) void refetchMsgFacets();
    if (baseFacetsError) void refetchBaseFacets();
    if (msgInfinite.error) void msgInfinite.refetch();
    if (contactsError) void refetchContacts();
    if (momentsInfinite.error) void momentsInfinite.refetch();
    if (articlesInfinite.error) void articlesInfinite.refetch();
    if (ledgerEntriesInfinite.error) void ledgerEntriesInfinite.refetch();
    if (transfersInfinite.error) void transfersInfinite.refetch();
  }, [
    onRetryLink,
    overviewError,
    refetchOverview,
    msgFacetsError,
    refetchMsgFacets,
    baseFacetsError,
    refetchBaseFacets,
    msgInfinite.error,
    msgInfinite.refetch,
    contactsError,
    refetchContacts,
    momentsInfinite.error,
    momentsInfinite.refetch,
    articlesInfinite.error,
    articlesInfinite.refetch,
    ledgerEntriesInfinite.error,
    ledgerEntriesInfinite.refetch,
    transfersInfinite.error,
    transfersInfinite.refetch,
  ]);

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
    if (!isActive || previewClosed || showActiveMiss || showActiveSkeleton) return null;
    if (nar && !selected) return null;
    if (selected && navItems.some((n) => n.id === selected.id)) return selected;
    return nar ? null : defaultPreview;
  }, [
    isActive,
    previewClosed,
    showActiveMiss,
    showActiveSkeleton,
    nar,
    selected,
    navItems,
    defaultPreview,
  ]);

  const previewOpen = Boolean(effectivePreview);
  useEffect(() => {
    placeToaster();
  }, [previewOpen, nar, showActiveMiss]);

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
      navigate(`/ledger${qs({ month: fmtMonthKey(t.entry.occurred_at), highlight: String(t.entry.id) })}`);
    } else if (t.kind === 'transfer') {
      const tr = t.transfer;
      if (tr.room_id && tr.message_id) {
        navigate(`/chat/${encodeURIComponent(tr.room_id)}?around=${tr.message_id}`);
      } else {
        const isRedPacket = tr.kind === 'red_envelope' || Boolean(tr.is_group_split);
        const base = isRedPacket ? '/ledger/red-packets' : '/ledger/transfers';
        navigate(
          `${base}${qs({
            month: tr.begin_ts ? fmtMonthKey(tr.begin_ts) : undefined,
            highlight: tr.transfer_id,
          })}`
        );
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
      });
    },
    [navItems, effectivePreview]
  );

  // Sticky facet title cache so tokens remain readable even with 0 hits
  const facetTitleCacheRef = useRef<Record<string, string>>({});
  const facetTitles = useMemo(() => {
    if (baseFacetsData?.facet_titles) {
      Object.assign(facetTitleCacheRef.current, baseFacetsData.facet_titles);
    }
    if (msgFacetsData?.facet_titles) {
      Object.assign(facetTitleCacheRef.current, msgFacetsData.facet_titles);
    }
    if (msgInfinite.firstPage?.facet_titles) {
      Object.assign(facetTitleCacheRef.current, msgInfinite.firstPage.facet_titles);
    }
    return { ...facetTitleCacheRef.current };
  }, [
    baseFacetsData?.facet_titles,
    msgFacetsData?.facet_titles,
    msgInfinite.firstPage?.facet_titles,
  ]);

  const rangeLabel = !fromDate
    ? '日期'
    : !toDate
      ? `${fmtDayShort(fromDate)}起`
      : fromDate === toDate
        ? fmtDayShort(fromDate)
        : `${fmtDayShort(fromDate)}至${fmtDayShort(toDate)}`;

  const tokens = useMemo(() => {
    const list: Array<{ key: string; label: string; remove: () => void }> = [];
    if (room) {
      list.push({
        key: 'room',
        label: facetTitles[room] || room,
        remove: () => {
          setRoom(null);
          resetResultView();
        },
      });
    }
    if (sender) {
      list.push({
        key: 'sender',
        label: `来自 ${facetTitles[sender] || sender}`,
        remove: () => {
          setSender(null);
          resetResultView();
        },
      });
    }
    if (tag) {
      list.push({
        key: 'tag',
        label: `#${tag}`,
        remove: () => {
          setTag(null);
          resetResultView();
        },
      });
    }
    if (kind) {
      list.push({
        key: 'kind',
        label: KIND_LABELS[kind] || kind,
        remove: () => {
          setKind(null);
          resetResultView();
        },
      });
    }
    if (month) {
      list.push({
        key: 'month',
        label: fmtMonthLabel(month),
        remove: () => {
          setMonth(null);
          resetResultView();
        },
      });
    }
    if (hasImage) {
      list.push({
        key: 'img',
        label: '仅含图片',
        remove: () => {
          setHasImage(false);
          resetResultView();
        },
      });
    }
    if (fromDate) {
      list.push({
        key: 'range',
        label: rangeLabel,
        remove: () => {
          setFromDate('');
          setToDate('');
          resetResultView();
        },
      });
    }
    return list;
  }, [room, sender, tag, kind, month, hasImage, fromDate, rangeLabel, facetTitles, resetResultView]);

  const clearAll = useCallback(() => {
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
    setFilterOpen(false);
    resetResultView();
    inputRef.current?.focus();
  }, [resetResultView]);

  const handleSaveSearch = useCallback(async () => {
    const liveParsed = parseQueryInput(qInput);
    const parts = [
      qInput.trim(),
      ...tokens.map((t) => t.label),
      ...(qInput.trim() || tokens.length > 0 || effectiveScope === 'all'
        ? []
        : [SCOPE_LABELS[effectiveScope]]),
    ].filter(Boolean);
    const label = parts.join('，') || '检索';
    const nextFilters: SavedSearchFilters = {
      scope: effectiveScope,
      room: room || undefined,
      sender: sender || undefined,
      kind: kind || undefined,
      tag: tag || undefined,
      after: timeRange.after ?? undefined,
      before: timeRange.before ?? undefined,
      has_image: hasImage || undefined,
      exclude: liveParsed.exclude,
    };
    const targetSig = savedSearchSignature(liveParsed.q, nextFilters, effectiveScope);
    const existing = (savedSearches || []).find(
      (s) => savedSearchSignature(s.q, s.filters) === targetSig
    );
    try {
      if (existing) {
        await apiJson(`/api/saved-searches/${existing.id}`, {
          method: 'PATCH',
          body: {
            name: label,
            last_seen_ts: Math.floor(Date.now() / 1000),
          },
        });
      } else {
        await apiPost<WebSavedSearchRow>('/api/saved-searches', {
          name: label,
          q: liveParsed.q,
          filters: nextFilters,
        });
      }
      queryClient.invalidate('/api/saved-searches');
      say('已保存');
    } catch {
      fail('没有保存', () => void handleSaveSearch());
    }
  }, [
    qInput,
    tokens,
    effectiveScope,
    room,
    sender,
    kind,
    tag,
    timeRange,
    hasImage,
    savedSearches,
  ]);

  const handleDeleteSaved = async (id: number) => {
    try {
      await apiFetch(`/api/saved-searches/${id}`, { method: 'DELETE' });
      queryClient.invalidate('/api/saved-searches');
    } catch {
      fail('没有删除', () => void handleDeleteSaved(id));
    }
  };

  // Facet columns (zero-count options remain in place with `.nil`)
  const facets = activeFacets;
  const candidateFacets = hasBaseTextOrTag
    ? baseFacetsData?.facets || facets
    : (frozenFilterOnlyFacets?.scopeKey === facetsScopeKey ? frozenFilterOnlyFacets.facets : null) ||
      facets;

  const kindFacetList = useMemo(() => {
    const baseMap = candidateFacets?.kind || {};
    const curMap = facets?.kind || {};
    return ALL_KIND_KEYS.filter(
      (k) => (baseMap[k] || 0) > 0 || (curMap[k] || 0) > 0 || kind === k
    )
      .slice(0, 6)
      .map((k) => ({ key: k, label: KIND_LABELS[k], count: curMap[k] || 0 }));
  }, [candidateFacets?.kind, facets?.kind, kind]);

  const roomFacetList = useMemo(() => {
    const baseMap = candidateFacets?.room || {};
    const curMap = facets?.room || {};
    const keys = Object.entries(baseMap)
      .filter(([, c]) => c > 0)
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .slice(0, 6)
      .map(([k]) => k);
    if (room && !keys.includes(room)) keys.push(room);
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
    if (sender && !keys.includes(sender)) keys.push(sender);
    return keys.map((k) => ({ key: k, label: facetTitles[k] || k, count: curMap[k] || 0 }));
  }, [candidateFacets?.sender, facets?.sender, facetTitles, sender]);

  const isSelected = (id: string) => Boolean(effectivePreview && effectivePreview.id === id);

  const toolbarItems: Tool[] = useMemo(
    () => [
      { icon: 'save', label: '保存检索', onPress: () => void handleSaveSearch() },
      { icon: 'filter', text: '筛选', label: '筛选', pop: true },
    ],
    [handleSaveSearch]
  );

  const placeholder =
    isActive && !qInput
      ? '输入关键词'
      : slim
        ? '检索'
        : '消息、图片文字、语音、文件、文章、账单';

  const handleFieldKeyDown = (e: ReactKeyboardEvent<HTMLInputElement>) => {
    if (e.nativeEvent.isComposing) return;
    if (e.key === 'Backspace' && !qInput && tokens.length > 0) {
      e.preventDefault();
      tokens[tokens.length - 1].remove();
      return;
    }
    if (e.key === 'ArrowDown' && isActive) {
      e.preventDefault();
      stepSelection(1);
    } else if (e.key === 'ArrowUp' && isActive) {
      e.preventDefault();
      stepSelection(-1);
    } else if (e.key === 'Enter' && effectivePreview) {
      e.preventDefault();
      openTargetPage(effectivePreview);
    }
  };

  const handlePageKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    if (e.key === 'Escape') {
      if (filterOpen) {
        e.preventDefault();
        setFilterOpen(false);
        return;
      }
      if (effectivePreview) {
        e.preventDefault();
        setPreviewClosed(true);
      }
    }
  };

  const showEmptyResults = Boolean(
    isActive && !showActiveSkeleton && !showActiveMiss && navItems.length === 0
  );

  const selectAndOpen = (t: PreviewTarget) => {
    setSelected(t);
    setPreviewClosed(false);
  };

  const isAll = effectiveScope === 'all';
  const hasBars = monthBarsData.some((b) => b.value > 0);
  const hasLedgerHits = ledgerEntryHits.length > 0 || transferHits.length > 0;

  return (
    <Page ref={pageRef} className="solo" onKeyDown={handlePageKeyDown}>
      <div className="stage">
        <main className="main" aria-label="检索">
          <div
            ref={scrollRef}
            className={`scr flow${isActive ? ' tall' : ''}`}
            tabIndex={0}
            aria-label="结果"
            onScroll={(e) => saveScroll('search:res', e.currentTarget.scrollTop)}
          >
            {!isActive ? (
              showLandingSkeleton ? (
                <div className="res">
                  <Skeleton kind="land" />
                </div>
              ) : (
                <div className="land">
                  <section>
                    <h2>最近</h2>
                    {recentList.length === 0 ? (
                      <p className="meta" style={{ padding: '8px 10px' }}>
                        暂无最近检索
                      </p>
                    ) : (
                      recentList.slice(0, 5).map((r, i) => (
                        <button
                          key={i}
                          type="button"
                          className="fopt"
                          onClick={() => {
                            setQInput(r.q || '');
                            setDebouncedQ(r.q || '');
                            setRoom(r.filters?.room || null);
                            setSender(r.filters?.sender || null);
                            setKind(r.filters?.kind || null);
                            setTag(r.filters?.tag || null);
                            setMonth(r.filters?.month || null);
                            setFromDate(r.filters?.from || '');
                            setToDate(r.filters?.to || '');
                            setHasImage(Boolean(r.filters?.has_image));
                            setScope(normalizeSearchScope(r.filters?.scope));
                            resetResultView();
                          }}
                        >
                          <span className="truncate">
                            {r.q || (r.filters?.tag ? `#${r.filters.tag}` : '筛选检索')}
                          </span>
                        </button>
                      ))
                    )}
                  </section>

                  <section>
                    <h2>已保存</h2>
                    {!savedSearches || savedSearches.length === 0 ? (
                      <p className="meta" style={{ padding: '8px 10px' }}>
                        暂无已保存检索
                      </p>
                    ) : (
                      savedSearches.map((s) => (
                        <div key={s.id} className="row svd">
                          <button
                            type="button"
                            className="fopt"
                            onClick={() => {
                              const toDateStr = (unixSec: number) => {
                                const d = new Date(unixSec * 1000);
                                return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
                              };
                              const restoredQ = buildQueryInputWithExclude(
                                s.q,
                                s.filters?.exclude
                              );
                              setQInput(restoredQ);
                              setDebouncedQ(restoredQ);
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
                              setScope(normalizeSearchScope(s.filters?.scope));
                              resetResultView();
                              void apiJson(`/api/saved-searches/${s.id}`, {
                                method: 'PATCH',
                                body: { last_seen_ts: Math.floor(Date.now() / 1000) },
                              })
                                .then(() => queryClient.invalidate('/api/saved-searches'))
                                .catch(() => {});
                            }}
                          >
                            <span className="truncate">{s.name}</span>
                            {(s.new_count || 0) > 0 && (
                              <span className="chip">新增 {s.new_count}</span>
                            )}
                          </button>
                          <button
                            type="button"
                            className="icon-btn"
                            aria-label={`删除 ${s.name}`}
                            onClick={() => void handleDeleteSaved(s.id)}
                          >
                            <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
                              <path d="m6 6 12 12M18 6 6 18" />
                            </svg>
                          </button>
                        </div>
                      ))
                    )}
                  </section>

                  <section>
                    <h2>标签</h2>
                    {!allTags || allTags.length === 0 ? (
                      <p className="meta" style={{ padding: '8px 10px' }}>
                        暂无标签
                      </p>
                    ) : (
                      <div className="tags">
                        {allTags.map((t) => (
                          <button
                            key={t.tag}
                            type="button"
                            className="tok"
                            onClick={() => {
                              setTag(t.tag);
                              resetResultView();
                            }}
                          >
                            #{t.tag}
                            <span className="mono micro">{t.count}</span>
                          </button>
                        ))}
                      </div>
                    )}
                  </section>
                </div>
              )
            ) : showActiveMiss ? (
              <Status kind="miss" onRetry={handleRetryActive} />
            ) : showActiveSkeleton ? (
              <div className="res">
                <Skeleton kind="hits" />
              </div>
            ) : (
              <div className="res">
                {effectiveScope !== 'contacts' && hasBars && (
                  <div className="mb">
                    <MonthBars
                      months={monthBarsData}
                      active={month}
                      onPick={(ym) => {
                        setMonth((prev) => (prev === ym ? null : ym));
                        setFromDate('');
                        setToDate('');
                        resetResultView();
                      }}
                      unit="条"
                    />
                  </div>
                )}

                {showEmptyResults && (
                  <div className="empty">
                    <p>没有结果</p>
                    <Button size="md" text="清空条件" onPress={clearAll} />
                  </div>
                )}

                {/* Contacts & Rooms */}
                {(peopleList.length > 0 || roomsList.length > 0) && (
                  <>
                    {isAll && <h2 className="sec">联系人与群</h2>}
                    {peopleList.map((p) => {
                      const target: PreviewTarget = { kind: 'person', id: `p:${p.handle}`, person: p };
                      const sub =
                        p.matched?.text && p.matched.text !== p.display_name
                          ? p.matched.text
                          : '联系人';
                      return (
                        <div
                          key={target.id}
                          data-nav-id={target.id}
                          className={`row prow${isSelected(target.id) ? ' on' : ''}`}
                        >
                          <button
                            type="button"
                            className="hit"
                            onClick={() => selectAndOpen(target)}
                            onDoubleClick={() => openTargetPage(target)}
                          >
                            <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={44} />
                            <span className="grow">
                              <b className="truncate">{p.display_name}</b>
                              <span className="meta truncate">{sub}</span>
                            </span>
                          </button>
                          <button
                            type="button"
                            className="txb"
                            onClick={() => {
                              facetTitleCacheRef.current[p.handle] = p.display_name;
                              setSender(p.handle);
                              setQInput('');
                              setDebouncedQ('');
                              setScope('all');
                              resetResultView();
                            }}
                          >
                            只搜 TA
                          </button>
                        </div>
                      );
                    })}
                    {roomsList.map((r) => {
                      const target: PreviewTarget = { kind: 'room', id: `r:${r.room_id}`, room: r };
                      const mc = getRoomMemberCount(r);
                      const sub =
                        r.kind === 'group' ? (mc > 0 ? `${mc} 人` : '群聊') : r.kind === 'biz' ? '公众号' : '会话';
                      return (
                        <div
                          key={target.id}
                          data-nav-id={target.id}
                          className={`row prow${isSelected(target.id) ? ' on' : ''}`}
                        >
                          <button
                            type="button"
                            className="hit"
                            onClick={() => selectAndOpen(target)}
                            onDoubleClick={() => openTargetPage(target)}
                          >
                            <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={44} />
                            <span className="grow">
                              <b className="truncate">{r.title}</b>
                              <span className="meta truncate">{sub}</span>
                            </span>
                          </button>
                          <button
                            type="button"
                            className="txb"
                            onClick={() => {
                              facetTitleCacheRef.current[r.room_id] = r.title;
                              setRoom(r.room_id);
                              setQInput('');
                              setDebouncedQ('');
                              setScope('all');
                              resetResultView();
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
                    {(isAll || Boolean(parsed.q)) && (
                      <h2 className="sec">
                        <span>{isAll ? '消息' : ''}</span>
                        {parsed.q && (
                          <Tabs
                            items={[
                              { v: 'new', n: '最新' },
                              { v: 'rel', n: '最相关' },
                            ]}
                            value={relevance ? 'rel' : 'new'}
                            onPick={(v) => {
                              setRelevance(v === 'rel');
                              resetResultView();
                            }}
                            label="排序"
                            inline
                            small
                          />
                        )}
                      </h2>
                    )}
                    {msgHits.map((h) => {
                      const target: PreviewTarget = { kind: 'msg', id: `m:${h.id}`, hit: h };
                      const sn = h.snippets?.[0];
                      const showRoom = h.room_title && h.room_title !== h.sender_name;
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          <Avatar
                            id={h.sender}
                            name={h.sender_name || h.sender}
                            sha256={h.sender_avatar}
                            size={44}
                          />
                          <span className="grow">
                            <span className="row">
                              <b>{h.sender_name || h.sender}</b>
                              {showRoom && <span className="meta truncate">{h.room_title}</span>}
                              <KindChip kind={sn?.kind} />
                              <span className="mono micro when">{fmtDate(h.sent_ts)}</span>
                            </span>
                            <span className="ln t2">
                              <HighlightText
                                text={sn?.text || h.forward_title || ''}
                                byteSpans={sn?.spans}
                                query={parsed.q}
                                windowLateHit
                              />
                            </span>
                          </span>
                        </button>
                      );
                    })}
                    {isAll && (counts.messages || 0) > 6 && (
                      <button
                        type="button"
                        className="txb go more"
                        onClick={() => {
                          setScope('messages');
                          resetResultView();
                        }}
                      >
                        全部 {counts.messages} 条
                      </button>
                    )}
                    {effectiveScope === 'messages' && (
                      <InfiniteSentinel
                        hasMore={msgInfinite.hasMore}
                        loading={msgInfinite.loadingMore}
                        error={Boolean(msgInfinite.moreError)}
                        offline={isOffline}
                        cursor={msgInfinite.nextCursor}
                        onLoadMore={() => void msgInfinite.loadMore()}
                      />
                    )}
                  </>
                )}

                {/* Images */}
                {imgHits.length > 0 && (
                  <>
                    {isAll && <h2 className="sec">图片</h2>}
                    <div className="igrid">
                      {imgHits.map((h) => {
                        const sha = h.attachment?.blob_sha256 || h.attachment?.thumb_sha256 || '';
                        if (!sha) return null;
                        const target: PreviewTarget = {
                          kind: 'img',
                          id: `i:${h.id}:${sha}`,
                          hit: h,
                          sha,
                        };
                        return (
                          <button
                            key={target.id}
                            type="button"
                            data-nav-id={target.id}
                            className={`pic${isSelected(target.id) ? ' on' : ''}`}
                            aria-label={`${h.room_title || ''} ${fmtDate(h.sent_ts)}`}
                            onClick={() => selectAndOpen(target)}
                            onDoubleClick={() => openTargetPage(target)}
                          >
                            <img
                              src={blobUrl(h.attachment?.thumb_sha256 || sha, { thumb: 240 })}
                              alt=""
                              loading="lazy"
                            />
                          </button>
                        );
                      })}
                    </div>
                    {effectiveScope === 'images' && (
                      <InfiniteSentinel
                        hasMore={msgInfinite.hasMore}
                        loading={msgInfinite.loadingMore}
                        error={Boolean(msgInfinite.moreError)}
                        offline={isOffline}
                        cursor={msgInfinite.nextCursor}
                        onLoadMore={() => void msgInfinite.loadMore()}
                      />
                    )}
                  </>
                )}

                {/* Files */}
                {fileHits.length > 0 && (
                  <>
                    {isAll && <h2 className="sec">文件</h2>}
                    {fileHits.map((h) => {
                      const target: PreviewTarget = { kind: 'msg', id: `f:${h.id}`, hit: h };
                      const fname = h.attachment?.filename || h.snippets?.[0]?.text || '文件';
                      const ext = fname.includes('.')
                        ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
                        : 'FILE';
                      const sub = [
                        h.sender_name,
                        h.room_title,
                        h.attachment?.size_bytes != null ? fmtBytes(h.attachment.size_bytes) : '',
                      ]
                        .filter(Boolean)
                        .join('，');
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          <span className="rm-file-badge">{ext}</span>
                          <span className="grow">
                            <span className="row">
                              <b className="truncate">{fname}</b>
                              <span className="mono micro when">{fmtDate(h.sent_ts)}</span>
                            </span>
                            <span className="meta truncate">{sub}</span>
                          </span>
                        </button>
                      );
                    })}
                    {effectiveScope === 'files' && (
                      <InfiniteSentinel
                        hasMore={msgInfinite.hasMore}
                        loading={msgInfinite.loadingMore}
                        error={Boolean(msgInfinite.moreError)}
                        offline={isOffline}
                        cursor={msgInfinite.nextCursor}
                        onLoadMore={() => void msgInfinite.loadMore()}
                      />
                    )}
                  </>
                )}

                {/* Articles */}
                {artHits.length > 0 && (
                  <>
                    {isAll && <h2 className="sec">文章</h2>}
                    {artHits.map((a) => {
                      const target: PreviewTarget = { kind: 'art', id: `a:${a.id}`, art: a };
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          {a.cover_sha256 ? (
                            <img
                              className="thumb"
                              src={blobUrl(a.cover_sha256, { thumb: 240 })}
                              alt=""
                              loading="lazy"
                            />
                          ) : (
                            <span className="avatar s44" aria-hidden="true">
                              文
                            </span>
                          )}
                          <span className="grow">
                            <span className="row">
                              <b className="truncate">{a.title || '未命名文章'}</b>
                              <span className="mono micro when">
                                {a.published_ts ? fmtDate(a.published_ts) : ''}
                              </span>
                            </span>
                            <span className="meta truncate">{a.publisher_name || ''}</span>
                          </span>
                        </button>
                      );
                    })}
                    {effectiveScope === 'articles' && (
                      <InfiniteSentinel
                        hasMore={articlesInfinite.hasMore}
                        loading={articlesInfinite.loadingMore}
                        error={Boolean(articlesInfinite.moreError)}
                        offline={isOffline}
                        cursor={articlesInfinite.nextCursor}
                        onLoadMore={() => void articlesInfinite.loadMore()}
                      />
                    )}
                  </>
                )}

                {/* Moments */}
                {momHits.length > 0 && (
                  <>
                    {isAll && <h2 className="sec">朋友圈</h2>}
                    {momHits.map((m) => {
                      const target: PreviewTarget = { kind: 'mom', id: `o:${m.id}`, moment: m };
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          <Avatar
                            id={m.author}
                            name={m.author_name || m.author}
                            sha256={m.author_avatar}
                            size={44}
                          />
                          <span className="grow">
                            <span className="row">
                              <b className="truncate">{m.text || m.link_title || '[朋友圈]'}</b>
                              <span className="mono micro when">{fmtDate(m.posted_ts)}</span>
                            </span>
                            <span className="meta truncate">{m.author_name || m.author}</span>
                          </span>
                        </button>
                      );
                    })}
                    {effectiveScope === 'moments' && (
                      <InfiniteSentinel
                        hasMore={momentsInfinite.hasMore}
                        loading={momentsInfinite.loadingMore}
                        error={Boolean(momentsInfinite.moreError)}
                        offline={isOffline}
                        cursor={momentsInfinite.nextCursor}
                        onLoadMore={() => void momentsInfinite.loadMore()}
                      />
                    )}
                  </>
                )}

                {/* Ledger */}
                {hasLedgerHits && (
                  <>
                    {isAll && <h2 className="sec">账单</h2>}
                    {ledgerEntryHits.map((e) => {
                      const target: PreviewTarget = { kind: 'entry', id: `e:${e.id}`, entry: e };
                      const sign = e.tx_kind === 'expense' ? '−' : '+';
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          <span className="avatar s44">
                            <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                              <path d="M6 3.500h12V21l-2-1.400-2 1.400-2-1.400L10 21l-2-1.400L6 21ZM9 8.500h6M9 12.500h6" />
                            </svg>
                          </span>
                          <span className="grow">
                            <span className="row">
                              <b className="truncate">{e.counterparty || '账单记录'}</b>
                              <span className="mono micro when">
                                {sign}
                                {fmtLedgerAmount(e)}
                              </span>
                            </span>
                            <span className="meta truncate">
                              {fmtDate(e.occurred_at)} {e.category || ''}
                            </span>
                          </span>
                        </button>
                      );
                    })}
                    {effectiveScope === 'ledger' && (
                      <InfiniteSentinel
                        hasMore={ledgerEntriesInfinite.hasMore}
                        loading={ledgerEntriesInfinite.loadingMore}
                        error={Boolean(ledgerEntriesInfinite.moreError)}
                        offline={isOffline}
                        cursor={ledgerEntriesInfinite.nextCursor}
                        onLoadMore={() => void ledgerEntriesInfinite.loadMore()}
                      />
                    )}
                    {transferHits.map((t) => {
                      const target: PreviewTarget = {
                        kind: 'transfer',
                        id: `t:${t.transfer_id}`,
                        transfer: t,
                      };
                      return (
                        <button
                          key={target.id}
                          type="button"
                          data-nav-id={target.id}
                          className={`hit${isSelected(target.id) ? ' on' : ''}`}
                          onClick={() => selectAndOpen(target)}
                          onDoubleClick={() => openTargetPage(target)}
                        >
                          <span className="avatar s44">
                            <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                              <path d="M6 3.500h12V21l-2-1.400-2 1.400-2-1.400L10 21l-2-1.400L6 21ZM9 8.500h6M9 12.500h6" />
                            </svg>
                          </span>
                          <span className="grow">
                            <span className="row">
                              <b className="truncate">
                                {t.counterpart_name || t.room_title || '转账'}
                              </b>
                              <span className="mono micro when">{t.amount || t.status_text || ''}</span>
                            </span>
                            <span className="meta truncate">
                              {fmtDate(t.begin_ts)} {t.memo || ''}
                            </span>
                          </span>
                        </button>
                      );
                    })}
                    {effectiveScope === 'ledger' && (
                      <InfiniteSentinel
                        hasMore={transfersInfinite.hasMore}
                        loading={transfersInfinite.loadingMore}
                        error={Boolean(transfersInfinite.moreError)}
                        offline={isOffline}
                        cursor={transfersInfinite.nextCursor}
                        onLoadMore={() => void transfersInfinite.loadMore()}
                      />
                    )}
                  </>
                )}
              </div>
            )}
          </div>

          <span className={`fade${isActive ? ' tall' : ''}`} aria-hidden="true" />
          <div className="fh">
            <div className="sbar">
              <div className="row">
                <div className="grow">
                  <Field
                    value={qInput}
                    onChange={(v) => {
                      setQInput(v);
                      resetResultView();
                    }}
                    onClear={clearAll}
                    onKeyDown={handleFieldKeyDown}
                    placeholder={placeholder}
                    label="检索"
                    focus={inputRef}
                    className="grow"
                  >
                    {tokens.map((t) => (
                      <button
                        key={t.key}
                        type="button"
                        className="tok"
                        aria-label={`移除 ${t.label}`}
                        onClick={t.remove}
                      >
                        {t.label}
                        <svg className="i xs" viewBox="0 0 24 24" aria-hidden="true">
                          <path d="m7 7 10 10M17 7 7 17" />
                        </svg>
                      </button>
                    ))}
                  </Field>
                </div>

                {isActive && (
                  <Toolbar
                    items={toolbarItems}
                    label="筛选"
                    width={780}
                    open={filterOpen}
                    onOpen={setFilterOpen}
                  >
                    <div className="fcols">
                      <section className="kind">
                        <h3>类型</h3>
                        {kindFacetList.map((f) => {
                          const on = kind === f.key;
                          return (
                            <button
                              key={f.key}
                              type="button"
                              className={`fopt${on ? ' on' : ''}${f.count || on ? '' : ' nil'}`}
                              aria-pressed={on}
                              onClick={() => {
                                setKind(on ? null : f.key);
                                resetResultView();
                              }}
                            >
                              <span className="truncate">{f.label}</span>
                              <em>{f.count}</em>
                            </button>
                          );
                        })}
                      </section>

                      <section className="room">
                        <h3>会话</h3>
                        {roomFacetList.map((f) => {
                          const on = room === f.key;
                          return (
                            <button
                              key={f.key}
                              type="button"
                              className={`fopt${on ? ' on' : ''}${f.count || on ? '' : ' nil'}`}
                              aria-pressed={on}
                              onClick={() => {
                                setRoom(on ? null : f.key);
                                resetResultView();
                              }}
                            >
                              <span className="truncate">{f.label}</span>
                              <em>{f.count}</em>
                            </button>
                          );
                        })}
                      </section>

                      <section className="sender">
                        <h3>发送人</h3>
                        {senderFacetList.map((f) => {
                          const on = sender === f.key;
                          return (
                            <button
                              key={f.key}
                              type="button"
                              className={`fopt${on ? ' on' : ''}${f.count || on ? '' : ' nil'}`}
                              aria-pressed={on}
                              onClick={() => {
                                setSender(on ? null : f.key);
                                resetResultView();
                              }}
                            >
                              <span className="truncate">{f.label}</span>
                              <em>{f.count}</em>
                            </button>
                          );
                        })}
                      </section>

                      <section className="dcol">
                        <div className="row">
                          <h3 className="grow">{rangeLabel}</h3>
                          {fromDate && (
                            <button
                              type="button"
                              className="txb go"
                              onClick={() => {
                                setFromDate('');
                                setToDate('');
                                resetResultView();
                              }}
                            >
                              清除
                            </button>
                          )}
                        </div>
                        <Calendar
                          months={calendarMonths}
                          daysOf={calendarDaysOf}
                          from={fromDate}
                          to={toDate}
                          onRange={(r) => {
                            setFromDate(r.from);
                            setToDate(r.to);
                            setMonth(null);
                            resetResultView();
                          }}
                        />
                      </section>
                    </div>
                  </Toolbar>
                )}
              </div>

              {isActive && (
                <div className="scp">
                  <Tabs
                    items={scopeItems}
                    value={effectiveScope}
                    onPick={(v) => {
                      const next = v as SearchScope;
                      const nextEmptyBrowse = (next === 'images' || next === 'files') && !hasCriteria;
                      const nextBlocked =
                        (next === 'contacts' && hideContacts) ||
                        (next === 'moments' && hideMoments) ||
                        (next === 'articles' && hideArticles) ||
                        (next === 'ledger' && hideLedger) ||
                        (next === 'images' && Boolean(kind && kind !== 'ocr')) ||
                        (next === 'files' && Boolean(kind && kind !== 'file'));
                      const nextZero =
                        next !== 'all' &&
                        !nextEmptyBrowse &&
                        (nextBlocked || (countsReady && (preCounts[next] || 0) === 0));
                      setScope(nextZero ? 'all' : next);
                      resetResultView();
                    }}
                    label="检索范围"
                    fill={!slim}
                  />
                </div>
              )}
            </div>
          </div>
        </main>

        <SearchPreviewPane
          target={effectivePreview}
          nar={nar}
          onClose={() => setPreviewClosed(true)}
          onOpenViewer={onOpenViewer}
          roomAvatars={roomAvatars}
        />
      </div>
    </Page>
  );
}
