import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
} from 'react';
import {
  Button,
  Page,
  Popup,
  Surface,
  Tabs,
  at,
  place as placeToaster,
  type At,
} from '../glass/ui';
import { useFit } from '../hooks/useFit';
import { glide, thumbIn } from '../hooks/useGlide';
import {
  apiJson,
  blobUrl,
  fmtFullDateTime,
  fmtMonthKey,
  fmtMonthLabel,
  getLocalTzOffsetMins,
  monthToUnixRange,
  navigate,
  parseJsonSafe,
  qs,
  safeHttpUrl,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  ArchiveStatusResponse,
  ContactProfile,
  LightboxMedia,
  MomentNotificationPage,
  MomentNotificationRow,
  MomentStatsResponse,
  WebMomentMediaItem,
  WebMomentRow,
} from '../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../components/Common';
import { MonthBars, buildYearMonths, yearsGridCols } from '../components/MonthBars';
import { Person, type PersonAction } from '../components/Person';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';

const SCROLL_KEY = 'moments:feed';

const SIDE_STATUS_STYLE = {
  position: 'relative',
  minHeight: '100%',
  '--l': '0px',
  '--b': '0px',
} as CSSProperties;

const VIDEO_THUMB_STYLE: CSSProperties = {
  width: '100%',
  height: '100%',
  objectFit: 'cover',
  display: 'block',
  pointerEvents: 'none',
};

function isAbortError(err: unknown): boolean {
  return Boolean(
    err && typeof err === 'object' && (err as { name?: string }).name === 'AbortError'
  );
}

interface MomentMediaItem extends WebMomentMediaItem {
  width?: number | null;
  height?: number | null;
}

export interface MomentsPageProps {
  aroundId: string | null;
  authorParam: string | null;
  onOpenViewer: (media: LightboxMedia) => void;
  onRetryLink: () => void;
  isOffline: boolean;
}

interface MomentsMemState {
  author: string | null;
  authorName: string | null;
  side: boolean;
  stab: 'b' | 'n';
  cy: number;
  curMonth: string;
}

export function MomentsPage({
  aroundId,
  authorParam,
  onOpenViewer,
  onRetryLink,
  isOffline,
}: MomentsPageProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const mem =
    !aroundId && !authorParam ? getPageState<MomentsMemState>('moments:state') : undefined;

  const nowYear = new Date().getFullYear();
  const nowMonth = `${nowYear}-${String(new Date().getMonth() + 1).padStart(2, '0')}`;
  const parsedAround = aroundId && Number.isFinite(Number(aroundId)) ? Number(aroundId) : null;

  // Always start collapsed on narrow viewports so desktop memory never covers phone/tablet feeds.
  const [side, setSide] = useState<boolean>(() => {
    if (typeof window !== 'undefined' && window.innerWidth <= 1180) {
      return false;
    }
    return mem?.side ?? true;
  });
  const [sideMoved, setSideMoved] = useState(false);

  const { nar, pageRef } = useFit((isNar) => {
    setSide(!isNar);
  });

  const [author, setAuthor] = useState<string | null>(authorParam ?? mem?.author ?? null);
  const [authorName, setAuthorName] = useState<string | null>(mem?.authorName ?? null);
  const [jumpBeforeTs, setJumpBeforeTs] = useState<number | null>(null);
  const [newerMoments, setNewerMoments] = useState<WebMomentRow[]>([]);
  const [hasNewerSlice, setHasNewerSlice] = useState(false);
  const [loadingNewer, setLoadingNewer] = useState(false);
  const [newerError, setNewerError] = useState(false);
  const [stab, setStab] = useState<'b' | 'n'>(mem?.stab ?? 'b');
  const [cy, setCy] = useState<number>(mem?.cy ?? nowYear);
  const [curMonth, setCurMonth] = useState<string>(mem?.curMonth ?? nowMonth);
  const [pendingScopeSync, setPendingScopeSync] = useState<boolean>(() => parsedAround == null);
  const [flash, setFlash] = useState<{ id: number; seq: number } | null>(null);
  const [jumpTargetId, setJumpTargetId] = useState<number | null>(parsedAround);
  const [mediaDims, setMediaDims] = useState<Record<string, [number, number]>>({});
  const [profilePop, setProfilePop] = useState<{
    handle: string;
    name: string;
    avatar: string | null;
    at: At;
  } | null>(null);
  const [loadedProfile, setLoadedProfile] = useState<ContactProfile | null>(null);

  const flashId = flash?.id ?? null;
  const tz = useMemo(() => getLocalTzOffsetMins(), []);
  const pendingJumpYmRef = useRef<string | null>(null);
  const programmaticScrollUntilRef = useRef<number>(0);
  const initialMemMonthRef = useRef<string | null>(mem?.curMonth ?? null);
  const restoredRef = useRef<boolean>(Boolean(parsedAround != null || authorParam));
  const lastScrollTopRef = useRef<number | null>(null);
  const prependAnchorRef = useRef<{ scrollHeight: number; scrollTop: number } | null>(null);
  const newerAbortRef = useRef<AbortController | null>(null);
  const jumpTargetIdRef = useRef<number | null>(jumpTargetId);
  jumpTargetIdRef.current = jumpTargetId;

  const clearFlash = useCallback(() => {
    setFlash(null);
  }, []);

  const triggerFlash = useCallback((id: number) => {
    setFlash((prev) => ({ id, seq: (prev?.seq ?? 0) + 1 }));
  }, []);

  const resetNewerSlice = useCallback(() => {
    newerAbortRef.current?.abort();
    newerAbortRef.current = null;
    prependAnchorRef.current = null;
    setNewerMoments([]);
    setHasNewerSlice(false);
    setLoadingNewer(false);
    setNewerError(false);
  }, []);

  useEffect(() => {
    if (!flash) return;
    const timer = window.setTimeout(() => {
      setFlash((cur) => (cur && cur.seq === flash.seq ? null : cur));
    }, 2400);
    return () => window.clearTimeout(timer);
  }, [flash]);

  useEffect(() => {
    return () => {
      newerAbortRef.current?.abort();
      newerAbortRef.current = null;
    };
  }, []);

  useEffect(() => {
    if (!aroundId && !authorParam && mem?.author) {
      navigate(`/moments${qs({ author: mem.author })}`, { replace: true });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const authorRef = useRef(author);
  authorRef.current = author;
  const prevAuthorParamRef = useRef<string | null>(authorParam);
  const prevParsedAroundRef = useRef<number | null>(parsedAround);
  const settledTargetRef = useRef<number | null>(null);

  useEffect(() => {
    if (prevAuthorParamRef.current === authorParam) return;
    prevAuthorParamRef.current = authorParam;
    if (authorParam !== authorRef.current) {
      clearFlash();
      pendingJumpYmRef.current = null;
      settledTargetRef.current = null;
      resetNewerSlice();
      setAuthor(authorParam);
      setAuthorName(null);
      setJumpBeforeTs(null);
      setJumpTargetId(null);
      initialMemMonthRef.current = null;
      setPendingScopeSync(true);
      restoredRef.current = true;
      lastScrollTopRef.current = 0;
      saveScroll(SCROLL_KEY, 0);
      programmaticScrollUntilRef.current = Date.now() + 400;
      if (scrRef.current) scrRef.current.scrollTop = 0;
    }
  }, [authorParam, clearFlash, resetNewerSlice]);

  useEffect(() => {
    const prev = prevParsedAroundRef.current;
    if (prev === parsedAround) return;
    prevParsedAroundRef.current = parsedAround;
    if (parsedAround != null) {
      settledTargetRef.current = null;
      pendingJumpYmRef.current = null;
      clearFlash();
      resetNewerSlice();
      setJumpBeforeTs(null);
      setJumpTargetId(parsedAround);
      setPendingScopeSync(false);
    } else if (prev != null) {
      // Restore main timeline when `around` is removed (browser back or clicking Moments nav).
      settledTargetRef.current = null;
      pendingJumpYmRef.current = null;
      clearFlash();
      resetNewerSlice();
      setJumpTargetId(null);
      setJumpBeforeTs(null);
      initialMemMonthRef.current = null;
      setPendingScopeSync(true);
      restoredRef.current = true;
      lastScrollTopRef.current = 0;
      saveScroll(SCROLL_KEY, 0);
      programmaticScrollUntilRef.current = Date.now() + 400;
      if (scrRef.current) scrRef.current.scrollTop = 0;
    }
  }, [parsedAround, clearFlash, resetNewerSlice]);

  useEffect(() => {
    savePageState<MomentsMemState>('moments:state', {
      author,
      authorName,
      side,
      stab,
      cy,
      curMonth,
    });
  }, [author, authorName, side, stab, cy, curMonth]);

  const { data: statusData } = useQuery<ArchiveStatusResponse>(
    '/api/status',
    (signal) => apiJson<ArchiveStatusResponse>('/api/status', { signal }),
    { staleTimeMs: 60_000 }
  );

  const allStatsUrl = `/api/moments/stats${qs({ tz })}`;
  const {
    data: allStats,
    loading: allStatsLoading,
    error: allStatsError,
    refetch: refetchAllStats,
  } = useQuery<MomentStatsResponse>(
    allStatsUrl,
    (signal) => apiJson<MomentStatsResponse>(allStatsUrl, { signal }),
    { staleTimeMs: 60_000 }
  );

  const authorStatsUrl = author ? `/api/moments/stats${qs({ author, tz })}` : null;
  const { data: authorStatsEntry, refetch: refetchAuthorStats } = useQuery<{
    url: string;
    data: MomentStatsResponse;
  }>(
    authorStatsUrl ? `moments-author-stats:${authorStatsUrl}` : null,
    async (signal) => ({
      url: authorStatsUrl!,
      data: await apiJson<MomentStatsResponse>(authorStatsUrl!, { signal }),
    }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const stats = author ? (authorStatsEntry?.data ?? allStats) : allStats;
  const statsReady = author ? authorStatsEntry?.url === authorStatsUrl : Boolean(allStats);

  const {
    data: notisData,
    loading: notisLoading,
    error: notisError,
    refetch: refetchNotis,
  } = useQuery<MomentNotificationPage>(
    stab === 'n' ? '/api/moment-notifications?limit=60' : null,
    (signal) => apiJson<MomentNotificationPage>('/api/moment-notifications?limit=60', { signal }),
    { staleTimeMs: 60_000 }
  );

  const ctxUrl =
    jumpTargetId != null
      ? `/api/moments${qs({ around: jumpTargetId, author: author || undefined, limit: 21 })}`
      : null;
  const {
    data: ctxMoments,
    loading: ctxLoading,
    error: ctxError,
    refetch: refetchCtx,
  } = useQuery<WebMomentRow[]>(
    ctxUrl,
    (signal) => apiJson<WebMomentRow[]>(ctxUrl!, { signal }),
    { staleTimeMs: 15_000 }
  );

  const feedKey =
    jumpTargetId != null
      ? null
      : `/api/moments${qs({
          author: author || undefined,
          before_ts: jumpBeforeTs ?? undefined,
          limit: 25,
        })}`;

  const feed = useInfiniteQuery<WebMomentRow[], WebMomentRow, string>({
    key: feedKey,
    enabled: Boolean(feedKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) => {
      const [tsStr, idStr] = cursor ? cursor.split('|') : ['', ''];
      return apiJson<WebMomentRow[]>(
        `/api/moments${qs({
          author: author || undefined,
          before_ts: tsStr ? Number(tsStr) : (jumpBeforeTs ?? undefined),
          before_id: idStr ? Number(idStr) : undefined,
          limit: 25,
        })}`,
        { signal }
      );
    },
    getItems: (p) => p || [],
    getNextCursor: (p) => {
      if (p.length < 25) return null;
      const last = p[p.length - 1];
      return `${last.posted_ts}|${last.id}`;
    },
    getItemKey: (m) => m.id,
  });

  const moments = useMemo(() => {
    if (jumpTargetId != null) return ctxMoments ?? [];
    if (newerMoments.length === 0) return feed.items;
    const seen = new Set<number>(newerMoments.map((m) => m.id));
    const rest = feed.items.filter((m) => !seen.has(m.id));
    return [...newerMoments, ...rest];
  }, [jumpTargetId, ctxMoments, newerMoments, feed.items]);

  const isCtxPending =
    jumpTargetId != null && (ctxLoading || (ctxMoments === undefined && !ctxError));
  const isFeedLoading = jumpTargetId != null ? isCtxPending : feed.loading;
  const isNotisPending =
    stab === 'n' && (notisLoading || (notisData === undefined && !notisError));

  const hasMissError = Boolean(
    (jumpTargetId != null ? ctxError : feed.error) && moments.length === 0
  );

  // Re-center active toasts whenever the side panel or full-page miss layout changes.
  useEffect(() => {
    placeToaster();
    const timer = window.setTimeout(() => placeToaster(), 360);
    return () => window.clearTimeout(timer);
  }, [side, hasMissError]);

  const scrollToMomentEl = useCallback((el: HTMLElement, smooth = false) => {
    const sc = scrRef.current;
    if (!sc) return;
    const prev = el.previousElementSibling as HTMLElement | null;
    const anchor = prev && prev.classList.contains('yr') ? prev : el;
    const offset = anchor === prev ? 78 : 74;
    if (smooth) {
      glide(sc, () => anchor, offset);
    } else {
      const nextTop =
        sc.scrollTop + anchor.getBoundingClientRect().top - sc.getBoundingClientRect().top - offset;
      sc.scrollTop = Math.max(0, nextTop);
    }
  }, []);

  // Scroll to target moment once rendered, sync month/year bars, and start the 2400ms highlight.
  useLayoutEffect(() => {
    if (jumpTargetId == null || !ctxMoments || !scrRef.current) return;
    if (settledTargetRef.current === jumpTargetId) return;
    const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${jumpTargetId}"]`);
    if (!el) return;

    settledTargetRef.current = jumpTargetId;
    programmaticScrollUntilRef.current = Date.now() + 260;
    scrollToMomentEl(el, false);
    triggerFlash(jumpTargetId);

    const targetMoment = ctxMoments.find((m) => m.id === jumpTargetId);
    const targetYm = targetMoment ? fmtMonthKey(targetMoment.posted_ts) : el.dataset.ym;
    if (targetYm) {
      setCurMonth(targetYm);
      const y = Number(targetYm.slice(0, 4));
      if (Number.isFinite(y)) setCy(y);
    }
  }, [jumpTargetId, ctxMoments, scrollToMomentEl, triggerFlash]);

  // Preserve viewport position when prepending newer moments above an earlier-month slice.
  useLayoutEffect(() => {
    const snap = prependAnchorRef.current;
    const sc = scrRef.current;
    if (!snap || !sc) return;
    prependAnchorRef.current = null;
    const delta = sc.scrollHeight - snap.scrollHeight;
    if (delta > 0) {
      programmaticScrollUntilRef.current = Date.now() + 260;
      sc.scrollTop = snap.scrollTop + delta;
    }
  }, [newerMoments]);

  useLayoutEffect(() => {
    const targetYm = pendingJumpYmRef.current;
    if (!targetYm || jumpTargetId != null || feed.loading || !scrRef.current) return;
    const target = feed.items.find((m) => fmtMonthKey(m.posted_ts) <= targetYm);
    if (target) {
      if (jumpBeforeTs != null && target === feed.items[0]) {
        pendingJumpYmRef.current = null;
        programmaticScrollUntilRef.current = Date.now() + 260;
        scrRef.current.scrollTop = 0;
        return;
      }
      const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${target.id}"]`);
      if (el) {
        pendingJumpYmRef.current = null;
        programmaticScrollUntilRef.current = Date.now() + 260;
        scrollToMomentEl(el, false);
      }
    } else if (feed.items.length > 0) {
      pendingJumpYmRef.current = null;
      programmaticScrollUntilRef.current = Date.now() + 200;
      scrRef.current.scrollTop = 0;
    }
  }, [feed.items, feed.loading, jumpBeforeTs, jumpTargetId, scrollToMomentEl]);

  // Restore saved scroll offset only after real moments are rendered in the DOM.
  useLayoutEffect(() => {
    if (
      restoredRef.current ||
      jumpTargetId != null ||
      isFeedLoading ||
      moments.length === 0 ||
      !scrRef.current
    ) {
      return;
    }
    restoredRef.current = true;
    const y = getSavedScroll(SCROLL_KEY);
    if (y > 0) {
      programmaticScrollUntilRef.current = Date.now() + 200;
      scrRef.current.scrollTop = y;
      lastScrollTopRef.current = y;
    }
  }, [jumpTargetId, isFeedLoading, moments.length]);

  // Persist current scroll position on unmount without clobbering saved offset before restore.
  useLayoutEffect(() => {
    const el = scrRef.current;
    return () => {
      if (restoredRef.current && jumpTargetIdRef.current == null) {
        const top = el ? el.scrollTop : lastScrollTopRef.current;
        if (top != null) saveScroll(SCROLL_KEY, top);
      }
    };
  }, [hasMissError]);

  const availableYears = useMemo(() => {
    const ys = allStats?.years?.length ? allStats.years : stats?.years || [];
    return ys.length > 0 ? ys : [nowYear];
  }, [allStats?.years, stats?.years, nowYear]);

  const activeYearsSet = useMemo(() => {
    const ys = stats?.years ?? allStats?.years ?? [];
    return new Set(ys);
  }, [stats?.years, allStats?.years]);

  const latestActiveYm = useMemo(() => {
    const keys = Object.entries(stats?.months || {})
      .filter(([, count]) => count > 0)
      .map(([k]) => k)
      .sort();
    return keys.length > 0 ? keys[keys.length - 1] : null;
  }, [stats?.months]);

  // Clear initialMemMonthRef only after pendingScopeSync commits to false (StrictMode-safe).
  useEffect(() => {
    if (!pendingScopeSync && initialMemMonthRef.current !== null) {
      initialMemMonthRef.current = null;
    }
  }, [pendingScopeSync]);

  // Sync active month and year to the latest active month on initial load and scope switches.
  useEffect(() => {
    if (!pendingScopeSync || !statsReady || jumpTargetId != null) return;
    const savedYm = initialMemMonthRef.current;
    setPendingScopeSync(false);

    if (savedYm && (stats?.months?.[savedYm] ?? 0) > 0) {
      setCurMonth(savedYm);
      const y = Number(savedYm.slice(0, 4));
      if (Number.isFinite(y)) setCy(y);
      return;
    }

    if (latestActiveYm) {
      setCurMonth(latestActiveYm);
      const y = Number(latestActiveYm.slice(0, 4));
      if (Number.isFinite(y)) setCy(y);
    } else {
      setCurMonth('');
    }
  }, [pendingScopeSync, statsReady, jumpTargetId, stats?.months, latestActiveYm]);

  useEffect(() => {
    if (!allStats?.years?.length) return;
    if (!allStats.years.includes(cy)) {
      setCy(allStats.years[allStats.years.length - 1]);
    }
  }, [allStats?.years, cy]);

  const activeWhoLabel = useMemo(() => {
    if (!author || author === 'self' || author === 'me') return null;
    if (statusData?.self_wxid && author === statusData.self_wxid) return null;
    if (authorName) return authorName;
    const found = allStats?.authors?.find((a) => a.handle === author);
    if (found) return found.display_name;
    const m = moments.find((x) => x.author === author);
    return m?.author_name || author;
  }, [author, authorName, statusData?.self_wxid, allStats?.authors, moments]);

  const isSelfFilter =
    author === 'self' ||
    author === 'me' ||
    Boolean(statusData?.self_wxid && author === statusData.self_wxid);

  const selectAuthor = useCallback(
    (handle: string | null, name: string | null) => {
      clearFlash();
      pendingJumpYmRef.current = null;
      settledTargetRef.current = null;
      resetNewerSlice();
      setAuthor(handle);
      setAuthorName(name);
      setJumpBeforeTs(null);
      setJumpTargetId(null);
      setProfilePop(null);
      initialMemMonthRef.current = null;
      setPendingScopeSync(true);
      restoredRef.current = true;
      lastScrollTopRef.current = 0;
      saveScroll(SCROLL_KEY, 0);
      prevAuthorParamRef.current = handle;
      prevParsedAroundRef.current = null;
      navigate(handle ? `/moments${qs({ author: handle })}` : '/moments', { replace: true });
      if (nar) setSide(false);
      programmaticScrollUntilRef.current = Date.now() + 400;
      if (scrRef.current) scrRef.current.scrollTop = 0;
    },
    [clearFlash, nar, resetNewerSlice]
  );

  const returnToLatest = useCallback(() => {
    clearFlash();
    pendingJumpYmRef.current = null;
    settledTargetRef.current = null;
    resetNewerSlice();
    setJumpBeforeTs(null);
    setJumpTargetId(null);
    if (aroundId) {
      prevParsedAroundRef.current = null;
      navigate(author ? `/moments${qs({ author })}` : '/moments', { replace: true });
    }
    initialMemMonthRef.current = null;
    setPendingScopeSync(true);
    restoredRef.current = true;
    lastScrollTopRef.current = 0;
    saveScroll(SCROLL_KEY, 0);
    programmaticScrollUntilRef.current = Date.now() + 400;
    if (scrRef.current) scrRef.current.scrollTop = 0;
  }, [aroundId, author, clearFlash, resetNewerSlice]);

  const loadNewerMoments = useCallback(async () => {
    if (loadingNewer || jumpTargetId != null || jumpBeforeTs == null || moments.length === 0) {
      return;
    }
    const newest = moments[0];
    newerAbortRef.current?.abort();
    const ctrl = new AbortController();
    newerAbortRef.current = ctrl;
    setLoadingNewer(true);
    setNewerError(false);

    try {
      const rows = await apiJson<WebMomentRow[]>(
        `/api/moments${qs({
          author: author || undefined,
          after_ts: newest.posted_ts,
          after_id: newest.id,
          limit: 25,
        })}`,
        { signal: ctrl.signal }
      );
      if (ctrl.signal.aborted) return;
      if (rows.length > 0) {
        if (scrRef.current) {
          prependAnchorRef.current = {
            scrollHeight: scrRef.current.scrollHeight,
            scrollTop: scrRef.current.scrollTop,
          };
        }
        setNewerMoments((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const fresh = rows.filter((m) => !seen.has(m.id));
          return [...fresh, ...prev];
        });
      }
      if (rows.length < 25) {
        setHasNewerSlice(false);
      }
    } catch (err) {
      if (ctrl.signal.aborted || isAbortError(err)) return;
      setNewerError(true);
    } finally {
      if (newerAbortRef.current === ctrl) {
        newerAbortRef.current = null;
        setLoadingNewer(false);
      }
    }
  }, [author, jumpBeforeTs, jumpTargetId, loadingNewer, moments]);

  const handlePickMonth = useCallback(
    (targetYm: string) => {
      clearFlash();
      restoredRef.current = true;
      setPendingScopeSync(false);
      setCurMonth(targetYm);
      const y = Number(targetYm.slice(0, 4));
      if (availableYears.includes(y)) setCy(y);
      if (nar) setSide(false);
      if (aroundId) {
        prevParsedAroundRef.current = null;
        navigate(author ? `/moments${qs({ author })}` : '/moments', { replace: true });
      }

      const targetBefore = monthToUnixRange(targetYm).before;
      const topLoadedYm = moments.length > 0 ? fmtMonthKey(moments[0].posted_ts) : null;
      const coveredAtTop =
        jumpBeforeTs == null ||
        !hasNewerSlice ||
        (targetBefore != null && targetBefore <= jumpBeforeTs) ||
        (topLoadedYm != null && targetYm < topLoadedYm);
      const isCovered =
        jumpTargetId == null &&
        !feed.loading &&
        moments.length > 0 &&
        coveredAtTop &&
        moments.some((m) => fmtMonthKey(m.posted_ts) <= targetYm);

      if (isCovered && scrRef.current) {
        const target = moments.find((m) => fmtMonthKey(m.posted_ts) <= targetYm);
        if (target) {
          const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${target.id}"]`);
          if (el) {
            pendingJumpYmRef.current = null;
            programmaticScrollUntilRef.current = Date.now() + 600;
            scrollToMomentEl(el, true);
            return;
          }
        }
      }

      settledTargetRef.current = null;
      setJumpTargetId(null);
      resetNewerSlice();
      pendingJumpYmRef.current = targetYm;
      const nextBeforeTs = latestActiveYm && targetYm >= latestActiveYm ? null : targetBefore;
      setJumpBeforeTs(nextBeforeTs);
      setHasNewerSlice(nextBeforeTs != null);
    },
    [
      aroundId,
      author,
      availableYears,
      clearFlash,
      feed.loading,
      hasNewerSlice,
      jumpBeforeTs,
      jumpTargetId,
      latestActiveYm,
      moments,
      nar,
      resetNewerSlice,
      scrollToMomentEl,
    ]
  );

  const handleScroll = () => {
    const sc = scrRef.current;
    if (!sc) return;
    if (jumpTargetId == null) {
      lastScrollTopRef.current = sc.scrollTop;
      saveScroll(SCROLL_KEY, sc.scrollTop);
    }
    if (!pendingScopeSync && !isFeedLoading && Date.now() >= programmaticScrollUntilRef.current) {
      const top = sc.getBoundingClientRect().top;
      let cur = curMonth;
      for (const el of sc.querySelectorAll<HTMLElement>('[data-ym]')) {
        if (el.getBoundingClientRect().top - top <= 160) cur = el.dataset.ym || cur;
        else break;
      }
      if (cur && cur !== curMonth) {
        setCurMonth(cur);
        const y = Number(cur.slice(0, 4));
        if (availableYears.includes(y)) setCy(y);
      }
    }
  };

  const openMomentMedia = (
    m: WebMomentRow,
    items: MomentMediaItem[],
    idx: number,
    el: HTMLElement
  ) => {
    const valid = items.filter((it) => it.blob_sha256 || it.thumb_sha256);
    const gallery: LightboxMedia[] = valid.map((it) => {
      const s = (it.blob_sha256 || it.thumb_sha256)!;
      const vid = it.kind === 'video';
      const coverOnly = vid && !it.blob_sha256;
      const dims = mediaDims[s];
      return {
        sha256: s,
        thumbSha256: it.thumb_sha256,
        kind: vid ? 'video' : 'image',
        coverOnly,
        notice: coverOnly ? '视频未保存，只有封面' : undefined,
        width: it.width ?? dims?.[0] ?? null,
        height: it.height ?? dims?.[1] ?? null,
        senderName: m.author_name,
        senderAvatar: m.author_avatar,
        sentTs: m.posted_ts,
      };
    });
    const picked = gallery[idx];
    if (!picked) return;
    const mediaEl = el.querySelector('img, video') || el;
    const box = scrRef.current;
    onOpenViewer({
      ...picked,
      originRect: mediaEl.getBoundingClientRect(),
      items: gallery,
      index: idx,
      getThumbRect: (item) => {
        const found = thumbIn(
          box,
          `[data-id="${m.id}"] [data-thumb-sha]`,
          (node) => node.dataset.thumbSha === item.sha256
        );
        if (!found) return null;
        return (found.querySelector('img, video') || found).getBoundingClientRect();
      },
    });
  };

  const yearMonths = useMemo(() => buildYearMonths(cy, stats?.months || {}), [cy, stats?.months]);

  const publishers = useMemo(() => {
    const list = allStats?.authors || [];
    return list.filter((p) => !p.is_self && p.handle !== statusData?.self_wxid);
  }, [allStats?.authors, statusData?.self_wxid]);

  const jumpToNotification = (n: MomentNotificationRow) => {
    if (n.moment_id == null) return;
    const targetId = n.moment_id;
    pendingJumpYmRef.current = null;
    restoredRef.current = true;
    setPendingScopeSync(false);
    if (nar) setSide(false);

    if (!author && moments.some((m) => m.id === targetId) && scrRef.current) {
      const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${targetId}"]`);
      if (el) {
        const ym = el.dataset.ym;
        if (ym) {
          programmaticScrollUntilRef.current = Date.now() + 600;
          setCurMonth(ym);
          const y = Number(ym.slice(0, 4));
          if (availableYears.includes(y)) setCy(y);
        }
        scrollToMomentEl(el, true);
        triggerFlash(targetId);
        return;
      }
    }

    if (author || aroundId) {
      if (author) {
        setAuthor(null);
        setAuthorName(null);
        prevAuthorParamRef.current = null;
      }
      if (aroundId) {
        prevParsedAroundRef.current = null;
      }
      navigate('/moments', { replace: true });
    }
    clearFlash();
    resetNewerSlice();
    setJumpBeforeTs(null);
    settledTargetRef.current = null;
    setJumpTargetId(targetId);
  };

  const activeLoadedProfile =
    loadedProfile &&
    profilePop &&
    (!loadedProfile.handle || loadedProfile.handle === profilePop.handle)
      ? loadedProfile
      : null;

  const personActions: PersonAction[] = useMemo(() => {
    if (!profilePop) return [];
    const acts: PersonAction[] = [
      {
        n: '只看 TA',
        main: true,
        go: () => selectAuthor(profilePop.handle, profilePop.name),
      },
    ];
    if (activeLoadedProfile?.dm_room_id) {
      const dm = activeLoadedProfile.dm_room_id;
      acts.push({
        n: '打开会话',
        go: () => {
          setProfilePop(null);
          navigate(`/chat/${encodeURIComponent(dm)}`);
        },
      });
    }
    return acts;
  }, [profilePop, activeLoadedProfile?.dm_room_id, selectAuthor]);

  const handleRetryPage = useCallback(() => {
    onRetryLink();
    if (jumpTargetId != null) {
      void refetchCtx();
    } else {
      void feed.refetch();
    }
    void refetchAllStats();
    if (authorStatsUrl) {
      void refetchAuthorStats();
    }
  }, [
    onRetryLink,
    jumpTargetId,
    refetchCtx,
    feed.refetch,
    refetchAllStats,
    authorStatsUrl,
    refetchAuthorStats,
  ]);

  const handleRetryBrowse = useCallback(() => {
    onRetryLink();
    void refetchAllStats();
    if (authorStatsUrl) {
      void refetchAuthorStats();
    }
  }, [onRetryLink, refetchAllStats, authorStatsUrl, refetchAuthorStats]);

  const handleRetryNotis = useCallback(() => {
    onRetryLink();
    void refetchNotis();
  }, [onRetryLink, refetchNotis]);

  const showNewerBar =
    jumpTargetId == null &&
    jumpBeforeTs != null &&
    hasNewerSlice &&
    !isFeedLoading &&
    moments.length > 0;

  return (
    <Page ref={pageRef} className="solo">
      {hasMissError ? (
        <Status kind="miss" onRetry={handleRetryPage} />
      ) : (
        <div className={`stage${sideMoved ? ' mv' : ''}`}>
          <main className={`main hasp${side ? '' : ' off'}`} aria-label="朋友圈">
            <div
              ref={scrRef}
              className="scr flow"
              tabIndex={0}
              aria-label="朋友圈"
              onScroll={handleScroll}
            >
              <div className="feed">
                {showNewerBar && (
                  <p className="sys">
                    {loadingNewer ? (
                      <span className="spin" role="img" aria-label="正在加载" />
                    ) : (
                      <>
                        <button
                          type="button"
                          className="lnk"
                          onClick={() => void loadNewerMoments()}
                        >
                          {newerError ? '重试加载更新动态' : '加载更新动态'}
                        </button>
                        <span> · </span>
                        <button type="button" className="lnk" onClick={returnToLatest}>
                          回到最新
                        </button>
                      </>
                    )}
                  </p>
                )}

                {isFeedLoading && moments.length === 0 ? (
                  <Skeleton kind="feed" />
                ) : moments.length === 0 ? (
                  <div className="empty">
                    <p>没有朋友圈动态</p>
                    {(author || jumpBeforeTs != null || jumpTargetId != null) && (
                      <Button
                        size="md"
                        text="显示全部"
                        onPress={() => selectAuthor(null, null)}
                      />
                    )}
                  </div>
                ) : (
                  moments.map((m, idx) => {
                    const prev = moments[idx - 1];
                    const yr = String(new Date(m.posted_ts * 1000).getFullYear());
                    const prevYr = prev
                      ? String(new Date(prev.posted_ts * 1000).getFullYear())
                      : null;
                    const ym = fmtMonthKey(m.posted_ts);
                    const media = parseJsonSafe<MomentMediaItem[]>(m.media_json, []).filter(
                      (it) => it.blob_sha256 || it.thumb_sha256
                    );
                    const hasLink = Boolean(m.link_title || m.link_url || m.article_id != null);
                    const isLinkCoverOnly =
                      hasLink && media.length === 1 && media[0].kind !== 'video';
                    const displayMedia = isLinkCoverOnly ? [] : media;
                    const linkCoverSha =
                      m.cover_sha256 ||
                      (isLinkCoverOnly
                        ? media[0].thumb_sha256 || media[0].blob_sha256 || null
                        : null);
                    const linkLabel =
                      m.link_title || m.link_url || (m.article_id != null ? '未命名文章' : '');
                    const articleId = m.article_id;
                    const one = displayMedia.length === 1;
                    const gridCls =
                      displayMedia.length === 1
                        ? 'n1'
                        : displayMedia.length === 2
                          ? 'n2'
                          : displayMedia.length === 4
                            ? 'n4'
                            : 'n3';
                    const likes = m.like_names || [];
                    const comments = m.comments_resolved || [];
                    const hasSoc = likes.length > 0 || comments.length > 0;
                    const safeLink = safeHttpUrl(m.link_url);
                    const linkInner = hasLink ? (
                      <>
                        {linkCoverSha && (
                          <img
                            className="thumb"
                            src={blobUrl(linkCoverSha, { thumb: 240 })}
                            alt=""
                            loading="lazy"
                          />
                        )}
                        <span className="t2">{linkLabel}</span>
                      </>
                    ) : null;

                    const openProf = (e: { currentTarget: EventTarget & Element }) => {
                      setLoadedProfile((prevProf) =>
                        prevProf?.handle === m.author ? prevProf : null
                      );
                      setProfilePop({
                        handle: m.author,
                        name: m.author_name,
                        avatar: m.author_avatar,
                        at: at(e),
                      });
                    };

                    return (
                      <Fragment key={m.id}>
                        {yr !== prevYr && (
                          <h2
                            className="yr"
                            style={idx === 0 && showNewerBar ? { marginTop: 6 } : undefined}
                          >
                            {yr}
                          </h2>
                        )}
                        <article
                          className={`mo${flashId === m.id ? ' fl' : ''}`}
                          data-ym={ym}
                          data-id={m.id}
                        >
                          <button
                            type="button"
                            className="bare"
                            aria-label={`查看${m.author_name}的资料`}
                            onClick={openProf}
                          >
                            <Avatar
                              id={m.author}
                              name={m.author_name}
                              sha256={m.author_avatar}
                              size={44}
                            />
                          </button>

                          <div className="grow">
                            <button type="button" className="bare nm" onClick={openProf}>
                              {m.author_name}
                            </button>

                            {m.text && <p className="tx">{m.text}</p>}

                            {displayMedia.length > 0 && (
                              <div className={`ph ${gridCls}`}>
                                {displayMedia.map((it, j) => {
                                  const sha = (it.blob_sha256 || it.thumb_sha256)!;
                                  const isVid = it.kind === 'video';
                                  const isPlayableVid = isVid && Boolean(it.blob_sha256);
                                  const isCoverOnlyVid = isVid && !it.blob_sha256;
                                  const rawW = it.width || mediaDims[sha]?.[0];
                                  const rawH = it.height || mediaDims[sha]?.[1];
                                  const hasDims = Boolean(rawW && rawH && rawW > 0 && rawH > 0);
                                  const isPortrait = hasDims && rawH! > rawW!;
                                  return (
                                    <button
                                      key={`${sha}-${j}`}
                                      type="button"
                                      className="pic"
                                      data-thumb-sha={sha}
                                      aria-label={
                                        isCoverOnlyVid
                                          ? '查看视频封面'
                                          : isPlayableVid
                                            ? '播放视频'
                                            : '查看图片'
                                      }
                                      style={
                                        one
                                          ? {
                                              width: isPortrait ? '210px' : '300px',
                                              maxWidth: '100%',
                                              aspectRatio: hasDims
                                                ? String(Math.max(0.5, Math.min(2.2, rawW! / rawH!)))
                                                : '1.333',
                                            }
                                          : undefined
                                      }
                                      onClick={(e) =>
                                        openMomentMedia(m, displayMedia, j, e.currentTarget)
                                      }
                                    >
                                      {isVid && !it.thumb_sha256 && it.blob_sha256 ? (
                                        <video
                                          src={blobUrl(it.blob_sha256)}
                                          preload="metadata"
                                          muted
                                          playsInline
                                          style={VIDEO_THUMB_STYLE}
                                          onLoadedMetadata={
                                            one && !hasDims
                                              ? (e) => {
                                                  const vw = e.currentTarget.videoWidth;
                                                  const vh = e.currentTarget.videoHeight;
                                                  if (vw > 0 && vh > 0) {
                                                    setMediaDims((prevDims) =>
                                                      prevDims[sha]
                                                        ? prevDims
                                                        : { ...prevDims, [sha]: [vw, vh] }
                                                    );
                                                  }
                                                }
                                              : undefined
                                          }
                                        />
                                      ) : (
                                        <img
                                          src={blobUrl(it.thumb_sha256 || sha, {
                                            thumb: one ? 800 : 480,
                                          })}
                                          alt=""
                                          loading="lazy"
                                          onLoad={
                                            one && !hasDims
                                              ? (e) => {
                                                  const nw = e.currentTarget.naturalWidth;
                                                  const nh = e.currentTarget.naturalHeight;
                                                  if (nw > 0 && nh > 0) {
                                                    setMediaDims((prevDims) =>
                                                      prevDims[sha]
                                                        ? prevDims
                                                        : { ...prevDims, [sha]: [nw, nh] }
                                                    );
                                                  }
                                                }
                                              : undefined
                                          }
                                        />
                                      )}
                                      {isPlayableVid && (
                                        <Surface dark className="play">
                                          <svg
                                            viewBox="0 0 24 24"
                                            width="26"
                                            height="26"
                                            aria-hidden="true"
                                          >
                                            <path
                                              fill="currentColor"
                                              stroke="currentColor"
                                              strokeWidth="1.6"
                                              strokeLinejoin="round"
                                              d="M9.200 6.800v10.400l8-5.200Z"
                                            />
                                          </svg>
                                        </Surface>
                                      )}
                                      {isCoverOnlyVid && (
                                        <Surface dark className="tagc">
                                          仅封面
                                        </Surface>
                                      )}
                                    </button>
                                  );
                                })}
                              </div>
                            )}

                            {hasLink &&
                              (articleId != null ? (
                                <button
                                  type="button"
                                  className="lkc"
                                  onClick={() => navigate(`/articles/${articleId}`)}
                                >
                                  {linkInner}
                                </button>
                              ) : safeLink ? (
                                <button
                                  type="button"
                                  className="lkc"
                                  onClick={() => {
                                    window.open(safeLink, '_blank', 'noopener,noreferrer');
                                  }}
                                >
                                  {linkInner}
                                </button>
                              ) : (
                                <div className="lkc" style={{ cursor: 'default' }}>
                                  {linkInner}
                                </div>
                              ))}

                            <p className="tm">
                              {m.location ? `${m.location} · ` : ''}
                              {fmtFullDateTime(m.posted_ts, { compactThisYear: true })}
                            </p>

                            {hasSoc && (
                              <div className="soc">
                                {likes.length > 0 && (
                                  <p className="lk">
                                    <svg
                                      className="i s"
                                      viewBox="0 0 24 24"
                                      role="img"
                                      aria-label="赞"
                                    >
                                      <path d="M12 20s-7.500-4.600-7.500-10A4.300 4.300 0 0 1 12 7.500 4.300 4.300 0 0 1 19.500 10c0 5.400-7.500 10-7.500 10Z" />
                                    </svg>
                                    <span>{likes.join('，')}</span>
                                  </p>
                                )}
                                {comments.map((c, ci) => (
                                  <p key={ci}>
                                    <b>{c.name}</b>
                                    {c.reply_to_name ? (
                                      <>
                                        回复<b>{c.reply_to_name}</b>
                                      </>
                                    ) : null}
                                    ：{c.content}
                                  </p>
                                ))}
                              </div>
                            )}
                          </div>
                        </article>
                      </Fragment>
                    );
                  })
                )}

                {jumpTargetId == null && (
                  <InfiniteSentinel
                    hasMore={feed.hasMore}
                    loading={feed.loadingMore}
                    error={Boolean(feed.moreError)}
                    offline={isOffline}
                    cursor={feed.nextCursor}
                    onLoadMore={() => void feed.loadMore()}
                    endText={
                      moments.length > 0
                        ? `${fmtMonthLabel(fmtMonthKey(moments[moments.length - 1].posted_ts))}，最早的一条`
                        : ''
                    }
                  />
                )}

                {jumpTargetId != null && !isFeedLoading && moments.length > 0 && (
                  <p className="sys">
                    <button type="button" className="lnk" onClick={returnToLatest}>
                      返回完整时间线
                    </button>
                  </p>
                )}
              </div>
            </div>

            <span className="fade" aria-hidden="true" />
            <div className="fh">
              <div
                onClick={(e) => {
                  const btn = (e.target as HTMLElement | null)?.closest('button');
                  const isActiveBtn =
                    Boolean(btn) &&
                    (btn!.getAttribute('aria-checked') === 'true' ||
                      Boolean(btn!.querySelector('[data-glass-highlight]')));
                  if (!isActiveBtn) return;
                  if (jumpBeforeTs != null || jumpTargetId != null || (!isSelfFilter && author)) {
                    selectAuthor(isSelfFilter ? 'self' : null, null);
                  }
                }}
              >
                <Tabs
                  items={[
                    { v: 'all', n: '全部' },
                    { v: 'me', n: '我发布的' },
                  ]}
                  value={isSelfFilter ? 'me' : 'all'}
                  onPick={(v) => selectAuthor(v === 'me' ? 'self' : null, null)}
                  label="范围"
                />
              </div>
              {activeWhoLabel && (
                <Button
                  text={`只看${activeWhoLabel}`}
                  after="close"
                  label="显示全部"
                  onPress={() => selectAuthor(null, null)}
                />
              )}
            </div>
          </main>

          <aside className={`side${side ? '' : ' off'}`} aria-label="浏览、赞与评论">
            <Surface glass={nar} panel className="side-in">
              {stab === 'b' && allStatsLoading && !allStats ? (
                <div className="scr side-w">
                  <Skeleton kind="people" />
                </div>
              ) : (
                <>
                  <div className="side-h one">
                    <Tabs
                      items={[
                        { v: 'b', n: '浏览' },
                        { v: 'n', n: '赞与评论' },
                      ]}
                      value={stab}
                      onPick={(v) => setStab(v as 'b' | 'n')}
                      label="类型"
                      inline
                      fill
                    />
                  </div>

                  <div className="scr" tabIndex={0} aria-label="面板内容">
                    {stab === 'b' ? (
                      allStatsError && !allStats ? (
                        <div style={SIDE_STATUS_STYLE}>
                          <Status kind="miss" onRetry={handleRetryBrowse} />
                        </div>
                      ) : (
                        <>
                          <div
                            className="yrs"
                            style={{
                              gridTemplateColumns: `repeat(${yearsGridCols(availableYears.length)}, 1fr)`,
                            }}
                          >
                            {availableYears.map((y) => (
                              <button
                                key={y}
                                type="button"
                                className={
                                  `${y === cy ? 'on' : ''}${activeYearsSet.has(y) ? '' : ' nil'}`.trim() ||
                                  undefined
                                }
                                aria-pressed={y === cy}
                                onClick={() => setCy(y)}
                              >
                                {y}
                              </button>
                            ))}
                          </div>

                          <div className="mb">
                            <MonthBars
                              months={yearMonths}
                              active={curMonth}
                              onPick={handlePickMonth}
                              unit="条"
                            />
                          </div>

                          <h3>发布人</h3>
                          {publishers.map((p) => {
                            const on = author === p.handle;
                            return (
                              <button
                                key={p.handle}
                                type="button"
                                className="pr"
                                aria-pressed={on}
                                onClick={() =>
                                  selectAuthor(on ? null : p.handle, on ? null : p.display_name)
                                }
                              >
                                <Avatar
                                  id={p.handle}
                                  name={p.display_name}
                                  sha256={p.avatar_sha256}
                                  size={36}
                                />
                                <span className="grow truncate">{p.display_name}</span>
                                <span className="mono meta">{p.count}</span>
                              </button>
                            );
                          })}
                        </>
                      )
                    ) : isNotisPending ? (
                      <Skeleton kind="people" />
                    ) : notisError && (!notisData || notisData.items.length === 0) ? (
                      <div style={SIDE_STATUS_STYLE}>
                        <Status kind="miss" onRetry={handleRetryNotis} />
                      </div>
                    ) : !notisData || notisData.items.length === 0 ? (
                      <p className="empty">暂无赞与评论</p>
                    ) : (
                      notisData.items.map((n, i) => {
                        const actorName = n.from_nick || n.from_user || '好友';
                        const isLike = n.notif_type === 1;
                        return (
                          <button
                            key={`${n.id}-${i}`}
                            type="button"
                            className="pr tall"
                            onClick={() => jumpToNotification(n)}
                          >
                            <Avatar
                              id={n.from_user || String(n.id)}
                              name={actorName}
                              sha256={n.from_avatar}
                              size={36}
                            />
                            <span className="grow">
                              <span className="truncate nt">
                                <b>{actorName}</b> {isLike ? '赞了你' : n.content || '评论了你'}
                              </span>
                              <span className="micro">
                                {fmtFullDateTime(n.ts, { compactThisYear: true })}
                              </span>
                            </span>
                            {n.moment_thumb_sha256 && (
                              <img
                                src={blobUrl(n.moment_thumb_sha256, { thumb: 240 })}
                                alt=""
                                className="thumb"
                              />
                            )}
                          </button>
                        );
                      })
                    )}
                  </div>
                </>
              )}
            </Surface>
          </aside>

          <div className="tools">
            <Button
              icon="panel"
              label="浏览、赞与评论"
              pressed={side}
              onPress={() => {
                setSide((v) => !v);
                setSideMoved(true);
              }}
            />
          </div>
        </div>
      )}

      <Popup
        at={profilePop ? profilePop.at : null}
        width={326}
        label={profilePop?.name || '资料'}
        onClose={() => setProfilePop(null)}
      >
        {profilePop && (
          <Person
            key={profilePop.handle}
            handle={profilePop.handle}
            fallbackName={profilePop.name}
            fallbackAvatar={profilePop.avatar}
            onOpenRoom={(rid) => {
              setProfilePop(null);
              navigate(`/chat/${encodeURIComponent(rid)}`);
            }}
            actions={personActions}
            onProfileLoaded={setLoadedProfile}
          />
        )}
      </Popup>
    </Page>
  );
}
