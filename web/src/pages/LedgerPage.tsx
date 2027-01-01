import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from 'react';
import { Counter, MenuButton, Page, Tabs, task, type Act, type Item } from '../glass/ui';
import { useFit } from '../hooks/useFit';
import {
  apiFetch,
  apiJson,
  currencySymbol,
  fmtDate,
  fmtDateKey,
  fmtMonthLabel,
  fmtTime,
  getLocalTzOffsetMins,
  monthToUnixRange,
  navigate,
  qs,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  LedgerEntriesResponse,
  LedgerEntry,
  LedgerIssueEntryRef,
  LedgerIssuesResponse,
  LedgerStatementRow,
  LedgerSubroute,
  LedgerSummaryResponse,
  TransfersResponse,
  WebTransferRow,
} from '../lib/ui-types';
import { InfiniteSentinel } from '../components/Common';
import { MonthBars, buildRecent12Months } from '../components/MonthBars';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';

export interface LedgerPageProps {
  subroute: LedgerSubroute;
  params: URLSearchParams;
  onRetryLink: () => void;
  isOffline: boolean;
}

interface LedgerMemState {
  ym: string | null;
  cur: string;
  dir: 'all' | 'in' | 'out';
}

const CURRENCY_NAME: Record<string, string> = {
  CNY: '人民币',
  HKD: '港币',
  USD: '美元',
  EUR: '欧元',
  GBP: '英镑',
  JPY: '日元',
};

const LEDGER_ISSUE_TITLE: Record<string, string> = {
  conflicting_observation_uid: '原始账单编号冲突',
  parse_error: '账单行解析失败',
  invalid_amount: '金额格式异常',
  amount_contradiction: '两边记的金额不一致',
  status_contradiction: '两边记的交易状态不一致',
  unconfirmed_candidate: '交易尚未确认',
  excess_refund_allocation: '退款金额超过原单',
  ambiguous_refund_target: '退款匹配到多笔原单',
  currency_mismatch_refund: '退款与原单币种不一致',
  pending_refund_allocation: '退款没有找到原单',
  statement_control_mismatch: '账单汇总金额与明细不符',
};

function fmtIssueRefDetail(ref?: LedgerIssueEntryRef): string {
  if (!ref) return '';
  const amt = ref.amount_formatted
    ? /^[¥$€£]|^HK\$/.test(ref.amount_formatted)
      ? ref.amount_formatted
      : `${currencySymbol(ref.currency || 'CNY')}${ref.amount_formatted}`
    : '';
  return [ref.occurred_at ? fmtDate(ref.occurred_at) : '', ref.counterparty || '', amt]
    .filter(Boolean)
    .join(' ');
}

function fmtMinor(minor: number, currency: string, scale = 2): string {
  const sym = currencySymbol(currency);
  const div = Math.pow(10, scale);
  const v = (Math.abs(minor) / div).toLocaleString('en-US', {
    minimumFractionDigits: scale,
    maximumFractionDigits: scale,
  });
  return `${sym}${v}`;
}

/** Format a ledger table row date without overflowing the narrow phone column. */
function fmtLedgerRowDate(ts: number, singleMonth: boolean, slim: boolean): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  if (singleMonth) {
    return `${d.getMonth() + 1}月${d.getDate()}日`;
  }
  if (slim && d.getFullYear() !== new Date().getFullYear()) {
    return `${String(d.getFullYear()).slice(-2)}/${d.getMonth() + 1}/${d.getDate()}`;
  }
  return fmtDate(ts);
}

/** Start of the month 11 months before `endYm` (inclusive 12-month trailing window). */
function trailing12AfterUnix(endYm?: string | null): number {
  let y: number;
  let m: number;
  if (endYm && /^(\d{4})-(\d{2})$/.test(endYm)) {
    y = Number(endYm.slice(0, 4));
    m = Number(endYm.slice(5, 7));
  } else {
    const now = new Date();
    y = now.getFullYear();
    m = now.getMonth() + 1;
  }
  return Math.floor(new Date(y, m - 1 - 11, 1, 0, 0, 0, 0).getTime() / 1000);
}

export function LedgerPage({ subroute, params, onRetryLink, isOffline }: LedgerPageProps) {
  const { slim, pageRef } = useFit();
  const scrRef = useRef<HTMLDivElement>(null);
  const mem =
    !params.get('month') && !params.get('highlight')
      ? getPageState<LedgerMemState>('ledger:state')
      : undefined;

  const nowYm = useMemo(() => {
    const d = new Date();
    return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
  }, []);

  const userPickedYmRef = useRef(Boolean(params.get('month')));
  const [ym, setYm] = useState<string | null>(
    params.get('month') ??
      (subroute === 'entries' ? (mem?.ym !== undefined ? mem.ym : nowYm) : null)
  );
  const [cur, setCur] = useState<string>(params.get('currency') || mem?.cur || 'CNY');
  const [dir, setDir] = useState<'all' | 'in' | 'out'>(mem?.dir || 'all');
  const [highlightRaw, setHighlightRaw] = useState<string | null>(params.get('highlight'));
  const scrolledHighlightRef = useRef<string | null>(null);
  const highlightTimerRef = useRef<number | null>(null);
  const restoredRef = useRef(Boolean(params.get('highlight')));
  const prevSubrouteRef = useRef<LedgerSubroute>(subroute);

  const tz = useMemo(() => getLocalTzOffsetMins(), []);

  // Parse highlight param: comma-separated entry IDs OR `msg:{message_id}`
  const highlightSpec = useMemo(() => {
    if (!highlightRaw) return { ids: new Set<string>(), msgId: null as number | null };
    if (highlightRaw.startsWith('msg:')) {
      const n = Number(highlightRaw.slice(4));
      return { ids: new Set<string>(), msgId: Number.isFinite(n) ? n : null };
    }
    const ids = new Set(
      highlightRaw
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean)
    );
    return { ids, msgId: null as number | null };
  }, [highlightRaw]);

  const paramsStr = params.toString();
  useEffect(() => {
    const subrouteChanged = prevSubrouteRef.current !== subroute;
    prevSubrouteRef.current = subroute;

    const pm = params.get('month');
    const pc = params.get('currency');
    const ph = params.get('highlight');

    if (pm !== null) {
      userPickedYmRef.current = true;
      setYm(pm || null);
    } else if (subrouteChanged) {
      userPickedYmRef.current = false;
      setYm(subroute === 'entries' && !ph ? nowYm : null);
    }

    if (pc) setCur((prev) => (prev !== pc ? pc : prev));

    if (ph) {
      restoredRef.current = true;
      scrolledHighlightRef.current = null;
      setHighlightRaw(ph);
      if (ph.startsWith('msg:')) setDir('all');
    } else if (subrouteChanged) {
      scrolledHighlightRef.current = null;
      setHighlightRaw(null);
      setDir('all');
    }
  }, [subroute, paramsStr, nowYm]);

  useEffect(() => {
    return () => {
      if (highlightTimerRef.current !== null) window.clearTimeout(highlightTimerRef.current);
    };
  }, []);

  useEffect(() => {
    savePageState<LedgerMemState>('ledger:state', { ym, cur, dir });
  }, [ym, cur, dir]);

  // Always check ledger enabled status and per-currency full month map
  const probeSummaryUrl = `/api/ledger/summary${qs({ currency: cur })}`;
  const {
    data: probeSummary,
    loading: probeSummaryLoading,
    error: probeSummaryError,
    refetch: refetchProbeSummary,
  } = useQuery<LedgerSummaryResponse>(
    probeSummaryUrl,
    (signal) => apiJson<LedgerSummaryResponse>(probeSummaryUrl, { signal }),
    { staleTimeMs: 60_000 }
  );
  const ledgerEnabled = probeSummary?.enabled !== false;

  // Redirect away from entries/check when server compiled without ledger feature
  useEffect(() => {
    if (!ledgerEnabled && (subroute === 'entries' || subroute === 'check')) {
      userPickedYmRef.current = false;
      setYm(null);
      navigate('/ledger/transfers', { replace: true });
    }
  }, [ledgerEnabled, subroute]);

  const isE = subroute === 'entries' && ledgerEnabled;
  const isT = subroute === 'transfers';
  const isR = subroute === 'red-packets';
  const isC = subroute === 'check' && ledgerEnabled;

  // Guard against a 1-render stale `probeSummary` when switching currencies
  const curProbe =
    probeSummary && (!probeSummary.currency || probeSummary.currency === cur)
      ? probeSummary
      : undefined;

  // Available months for the selected currency (descending)
  const curMonthsDesc = useMemo(() => {
    const bm = curProbe?.by_month;
    if (bm) {
      return Object.keys(bm)
        .filter((k) => /^\d{4}-\d{2}$/.test(k))
        .sort()
        .reverse();
    }
    return curProbe?.months || [];
  }, [curProbe?.by_month, curProbe?.months]);

  // Anchor end month for trailing-12-month Entries (latest month <= nowYm for the selected currency)
  const entriesAnchorEndYm = useMemo(() => {
    const latest = curMonthsDesc.find((m) => m <= nowYm);
    return latest || nowYm;
  }, [curMonthsDesc, nowYm]);

  // Trailing 12-month start for Entries when `ym` is null
  const recentAfter = useMemo(
    () => trailing12AfterUnix(entriesAnchorEndYm),
    [entriesAnchorEndYm]
  );

  // Wait for per-currency probe before fetching trailing-12-month Entries so `after` matches `MonthBars`
  const entriesWindowReady = Boolean(ym) || Boolean(curProbe);

  const summaryUrl =
    isE && entriesWindowReady
      ? `/api/ledger/summary${qs({
          currency: cur,
          month: ym || undefined,
          after: ym ? undefined : recentAfter,
        })}`
      : null;
  const {
    data: summary,
    loading: summaryLoading,
    error: summaryError,
    refetch: refetchSummary,
  } = useQuery<LedgerSummaryResponse>(
    summaryUrl,
    (signal) => apiJson<LedgerSummaryResponse>(summaryUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  // Fall back to latest available month for this currency when default calendar month has no records
  useEffect(() => {
    if (!isE || userPickedYmRef.current || !ym) return;
    if (curMonthsDesc.length > 0 && !curMonthsDesc.includes(ym)) {
      setYm(curMonthsDesc[0]);
    }
  }, [isE, ym, curMonthsDesc]);

  // Entries table
  const entriesKey =
    isE && entriesWindowReady
      ? `/api/ledger/entries${qs({
          currency: cur,
          month: ym || undefined,
          after: ym ? undefined : recentAfter,
          limit: 50,
        })}`
      : null;
  const entriesFeed = useInfiniteQuery<LedgerEntriesResponse, LedgerEntry, string>({
    key: entriesKey,
    enabled: Boolean(entriesKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<LedgerEntriesResponse>(
        `/api/ledger/entries${qs({
          currency: cur,
          month: ym || undefined,
          after: ym ? undefined : recentAfter,
          cursor: cursor ?? undefined,
          limit: 50,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (e) => e.id,
  });

  // Transfers / Red packets
  const transferKind = isT ? 'transfer' : isR ? 'red_envelope' : undefined;

  // Separate per-kind full month maps so switching between Transfers and Red Packets never leaks `by_month`
  const transfersOnlyYearBarsUrl = isT ? `/api/transfers${qs({ kind: 'transfer', tz, limit: 1 })}` : null;
  const {
    data: transfersOnlyYearBars,
    loading: transfersOnlyYearBarsLoading,
    error: transfersOnlyYearBarsError,
    refetch: refetchTransfersOnlyYearBars,
  } = useQuery<TransfersResponse>(
    transfersOnlyYearBarsUrl,
    (signal) => apiJson<TransfersResponse>(transfersOnlyYearBarsUrl!, { signal }),
    { staleTimeMs: 60_000 }
  );

  const redPacketsOnlyYearBarsUrl = isR
    ? `/api/transfers${qs({ kind: 'red_envelope', tz, limit: 1 })}`
    : null;
  const {
    data: redPacketsOnlyYearBars,
    loading: redPacketsOnlyYearBarsLoading,
    error: redPacketsOnlyYearBarsError,
    refetch: refetchRedPacketsOnlyYearBars,
  } = useQuery<TransfersResponse>(
    redPacketsOnlyYearBarsUrl,
    (signal) => apiJson<TransfersResponse>(redPacketsOnlyYearBarsUrl!, { signal }),
    { staleTimeMs: 60_000 }
  );

  const transfersYearBars = isT
    ? transfersOnlyYearBars
    : isR
      ? redPacketsOnlyYearBars
      : undefined;
  const transfersYearBarsLoading = isT
    ? transfersOnlyYearBarsLoading
    : isR
      ? redPacketsOnlyYearBarsLoading
      : false;
  const transfersYearBarsError = isT
    ? transfersOnlyYearBarsError
    : isR
      ? redPacketsOnlyYearBarsError
      : null;
  const refetchTransfersYearBars = isT
    ? refetchTransfersOnlyYearBars
    : refetchRedPacketsOnlyYearBars;

  // Anchor end month for trailing-12-month Transfers/Red Packets (latest month <= nowYm in by_month, or nowYm)
  const transfersAnchorEndYm = useMemo(() => {
    const bm = transfersYearBars?.summary?.by_month;
    if (!bm) return nowYm;
    const latest = Object.keys(bm)
      .filter((k) => /^\d{4}-\d{2}$/.test(k) && k <= nowYm)
      .sort()
      .pop();
    return latest || nowYm;
  }, [transfersYearBars?.summary?.by_month, nowYm]);

  const transfersWindowReady = Boolean(ym) || Boolean(transfersYearBars);
  const ymBounds = useMemo(() => (ym ? monthToUnixRange(ym) : null), [ym]);
  const transfersAfter = ymBounds ? ymBounds.after : trailing12AfterUnix(transfersAnchorEndYm);
  const transfersBefore = ymBounds ? ymBounds.before : null;

  const rangeBounds = useMemo(() => {
    if (ymBounds) return ymBounds;
    return { after: isE ? recentAfter : transfersAfter, before: null };
  }, [ymBounds, isE, recentAfter, transfersAfter]);

  const transfersKey =
    (isT || isR) && transfersWindowReady
      ? `/api/transfers${qs({
          kind: transferKind,
          direction: dir === 'all' ? undefined : dir,
          after: transfersAfter ?? undefined,
          before: transfersBefore ?? undefined,
          tz,
          limit: 80,
        })}`
      : null;

  const transfersFeed = useInfiniteQuery<TransfersResponse, WebTransferRow, string>({
    key: transfersKey,
    enabled: Boolean(transfersKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<TransfersResponse>(
        `/api/transfers${qs({
          kind: transferKind,
          direction: dir === 'all' ? undefined : dir,
          after: transfersAfter ?? undefined,
          before: transfersBefore ?? undefined,
          tz,
          cursor: cursor ?? undefined,
          limit: 80,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (t) => t.transfer_id,
  });

  // Never show stale items from the other transfer kind while switching between Transfers and Red Packets
  const activeTransferItems = useMemo(
    () =>
      transfersFeed.items.length > 0 && transfersFeed.items[0].kind === transferKind
        ? transfersFeed.items
        : [],
    [transfersFeed.items, transferKind]
  );

  // Separate direction-independent summary queries for Transfers and Red Packets so Counter animates
  // smoothly across month switches without leaking totals across tabs (`spec/05-ledger.md`)
  const transfersOnlyMetaUrl =
    isT && transfersWindowReady
      ? `/api/transfers${qs({
          kind: 'transfer',
          after: transfersAfter ?? undefined,
          before: transfersBefore ?? undefined,
          tz,
          limit: 1,
        })}`
      : null;
  const {
    data: transfersOnlyMeta,
    loading: transfersOnlyMetaLoading,
    error: transfersOnlyMetaError,
    refetch: refetchTransfersOnlyMeta,
  } = useQuery<TransfersResponse>(
    transfersOnlyMetaUrl,
    (signal) => apiJson<TransfersResponse>(transfersOnlyMetaUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const redPacketsOnlyMetaUrl =
    isR && transfersWindowReady
      ? `/api/transfers${qs({
          kind: 'red_envelope',
          after: transfersAfter ?? undefined,
          before: transfersBefore ?? undefined,
          tz,
          limit: 1,
        })}`
      : null;
  const {
    data: redPacketsOnlyMeta,
    loading: redPacketsOnlyMetaLoading,
    error: redPacketsOnlyMetaError,
    refetch: refetchRedPacketsOnlyMeta,
  } = useQuery<TransfersResponse>(
    redPacketsOnlyMetaUrl,
    (signal) => apiJson<TransfersResponse>(redPacketsOnlyMetaUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const transfersMeta = isT ? transfersOnlyMeta : isR ? redPacketsOnlyMeta : undefined;
  const transfersMetaLoading = isT
    ? transfersOnlyMetaLoading
    : isR
      ? redPacketsOnlyMetaLoading
      : false;
  const transfersMetaError = isT
    ? transfersOnlyMetaError
    : isR
      ? redPacketsOnlyMetaError
      : null;
  const refetchTransfersMeta = isT ? refetchTransfersOnlyMeta : refetchRedPacketsOnlyMeta;

  // Check tab queries
  const {
    data: issuesData,
    loading: issuesLoading,
    error: issuesError,
    refetch: refetchIssues,
  } = useQuery<LedgerIssuesResponse>(
    isC ? '/api/ledger/issues' : null,
    (signal) => apiJson<LedgerIssuesResponse>('/api/ledger/issues', { signal }),
    { staleTimeMs: 30_000 }
  );
  const {
    data: statementsData,
    loading: statementsLoading,
    error: statementsError,
    refetch: refetchStatements,
  } = useQuery<LedgerStatementRow[]>(
    isC ? '/api/ledger/statements' : null,
    (signal) => apiJson<LedgerStatementRow[]>('/api/ledger/statements', { signal }),
    { staleTimeMs: 30_000 }
  );

  const activeSummary = summary?.currency === cur ? summary : undefined;
  const summaryReady = isE ? Boolean(activeSummary) : Boolean(transfersMeta?.summary);

  const isInitialLoading =
    (!isE && !isT && !isR && !isC) ||
    (isE && !summary && (probeSummaryLoading || summaryLoading || entriesFeed.loading)) ||
    ((isT || isR) &&
      !summaryReady &&
      (transfersYearBarsLoading || transfersMetaLoading || transfersFeed.loading));

  // Auto-load next pages when searching for a highlighted entry, transfer_id, or `msg:{id}`
  useEffect(() => {
    if (!highlightRaw) return;
    if (isE && highlightSpec.ids.size > 0) {
      const found = entriesFeed.items.some((e) => highlightSpec.ids.has(String(e.id)));
      if (
        !found &&
        entriesFeed.hasMore &&
        !entriesFeed.loading &&
        !entriesFeed.loadingMore &&
        !entriesFeed.moreError &&
        !isOffline
      ) {
        void entriesFeed.loadMore();
      }
    } else if ((isT || isR) && (highlightSpec.msgId != null || highlightSpec.ids.size > 0)) {
      const found = activeTransferItems.some(
        (t) =>
          (highlightSpec.msgId != null && t.message_id === highlightSpec.msgId) ||
          highlightSpec.ids.has(t.transfer_id)
      );
      if (
        !found &&
        transfersFeed.hasMore &&
        !transfersFeed.loading &&
        !transfersFeed.loadingMore &&
        !transfersFeed.moreError &&
        !isOffline
      ) {
        void transfersFeed.loadMore();
      }
    }
  }, [
    highlightRaw,
    highlightSpec,
    isE,
    isT,
    isR,
    entriesFeed.items,
    entriesFeed.hasMore,
    entriesFeed.loading,
    entriesFeed.loadingMore,
    entriesFeed.moreError,
    entriesFeed.loadMore,
    activeTransferItems,
    transfersFeed.hasMore,
    transfersFeed.loading,
    transfersFeed.loadingMore,
    transfersFeed.moreError,
    transfersFeed.loadMore,
    isOffline,
  ]);

  // Scroll matched highlighted row into view (~40% from top) and clear highlight after 2.8s.
  // Depend on full items array references so equal-length page swaps under `keepPreviousData` re-run.
  useLayoutEffect(() => {
    if (!highlightRaw || !scrRef.current || isInitialLoading) return;
    if (scrolledHighlightRef.current === highlightRaw) return;
    const sc = scrRef.current;
    const row = sc.querySelector<HTMLElement>('tr.hl');
    if (row) {
      restoredRef.current = true;
      scrolledHighlightRef.current = highlightRaw;
      sc.scrollTop +=
        row.getBoundingClientRect().top - sc.getBoundingClientRect().top - sc.clientHeight * 0.4;
      if (highlightTimerRef.current !== null) window.clearTimeout(highlightTimerRef.current);
      highlightTimerRef.current = window.setTimeout(() => {
        setHighlightRaw(null);
      }, 2800);
    }
  }, [highlightRaw, subroute, entriesFeed.items, activeTransferItems, isInitialLoading]);

  // Restore saved scroll position once on mount unless a highlight target took precedence
  useLayoutEffect(() => {
    if (highlightRaw) {
      restoredRef.current = true;
      return;
    }
    if (restoredRef.current || isInitialLoading || !scrRef.current) return;
    restoredRef.current = true;
    const y = getSavedScroll('ledger:scr');
    if (y > 0) scrRef.current.scrollTop = y;
  }, [highlightRaw, isInitialLoading]);

  const entryScale = activeSummary?.scale ?? curProbe?.scale ?? 2;

  const monthBarsData = useMemo(() => {
    const map: Record<string, number> = {};
    if (isE) {
      const bm = curProbe?.by_month || activeSummary?.by_month || {};
      for (const [m, tot] of Object.entries(bm)) map[m] = tot.expense_minor;
    } else if (isT) {
      const bm = transfersYearBars?.summary?.by_month || transfersMeta?.summary?.by_month || {};
      for (const [m, tot] of Object.entries(bm)) map[m] = tot.settled_sum_cents;
    } else if (isR) {
      const bm = transfersYearBars?.summary?.by_month || transfersMeta?.summary?.by_month || {};
      for (const [m, tot] of Object.entries(bm)) map[m] = tot.total_count;
    }
    let endYm: string = isE ? entriesAnchorEndYm : transfersAnchorEndYm;
    if (ym && /^\d{4}-\d{2}$/.test(ym)) {
      const toIdx = (s: string) => Number(s.slice(0, 4)) * 12 + (Number(s.slice(5, 7)) - 1);
      if (ym > endYm || toIdx(endYm) - toIdx(ym) >= 12) endYm = ym;
    }
    return buildRecent12Months(map, endYm);
  }, [
    isE,
    isT,
    isR,
    curProbe?.by_month,
    activeSummary?.by_month,
    transfersYearBars?.summary?.by_month,
    transfersMeta?.summary?.by_month,
    entriesAnchorEndYm,
    transfersAnchorEndYm,
    ym,
  ]);

  const headerSums = useMemo(() => {
    const div = Math.pow(10, entryScale);
    if (isE) {
      return [
        { l: '支出', v: Math.abs(activeSummary?.expense_minor || 0) / div, cur },
        { l: '收入', v: Math.abs(activeSummary?.income_minor || 0) / div, cur },
        { l: '退款', v: Math.abs(activeSummary?.refund_minor || 0) / div, cur },
      ];
    }
    const ts = transfersMeta?.summary;
    if (isT) {
      return [
        {
          l: '转出',
          v: Math.abs(ts?.settled_out_sum_cents ?? ts?.out_sum_cents ?? 0) / 100,
          cur: 'CNY',
        },
        {
          l: '收到',
          v: Math.abs(ts?.settled_in_sum_cents ?? ts?.in_sum_cents ?? 0) / 100,
          cur: 'CNY',
        },
        { l: '未完成', v: ts?.unsettled_count || 0, unit: '笔' },
      ];
    }
    return [
      { l: '收到', v: ts?.in_count || 0, unit: '个' },
      { l: '发出', v: ts?.out_count || 0, unit: '个' },
      { l: '已过期', v: ts?.expired_count || 0, unit: '个' },
    ];
  }, [isE, isT, activeSummary, transfersMeta?.summary, cur, entryScale]);

  const currencies = useMemo(() => {
    const list = summary?.currencies?.length
      ? summary.currencies
      : probeSummary?.currencies?.length
        ? probeSummary.currencies
        : ['CNY'];
    return list.includes(cur) ? list : [cur, ...list];
  }, [summary?.currencies, probeSummary?.currencies, cur]);

  const ctxItems: Item[] | null = useMemo(() => {
    if (isE) {
      if (currencies.length < 2) return null;
      return currencies.map((c) => ({ v: c, n: CURRENCY_NAME[c] || c }));
    }
    if (isT || isR) {
      return [
        { v: 'all', n: '全部' },
        { v: 'in', n: '收到' },
        { v: 'out', n: isR ? '发出' : '转出' },
      ];
    }
    return null;
  }, [isE, isT, isR, currencies]);

  const navTabs: Item[] = useMemo(() => {
    if (!ledgerEnabled) {
      return [
        { v: 'transfers', n: '转账' },
        { v: 'red-packets', n: '红包' },
      ];
    }
    return [
      { v: 'entries', n: '流水' },
      { v: 'transfers', n: '转账' },
      { v: 'red-packets', n: '红包' },
      { v: 'check', n: '对账' },
    ];
  }, [ledgerEnabled]);

  const switchSubroute = (v: string) => {
    const next = v as LedgerSubroute;
    restoredRef.current = true;
    saveScroll('ledger:scr', 0);
    if (scrRef.current) scrRef.current.scrollTop = 0;
    setDir('all');
    scrolledHighlightRef.current = null;
    setHighlightRaw(null);
    userPickedYmRef.current = false;
    setYm(next === 'entries' ? nowYm : null);
    const path =
      next === 'entries'
        ? '/ledger'
        : next === 'transfers'
          ? '/ledger/transfers'
          : next === 'red-packets'
            ? '/ledger/red-packets'
            : '/ledger/check';
    navigate(path);
  };

  // Export uses fetch + Blob + task() per HANDOFF Section 10
  const exportLedger = useCallback(
    (format: 'beancount' | 'csv') => {
      const label = format === 'beancount' ? 'Beancount' : 'CSV';
      const url = `/api/ledger/export${qs({
        format,
        from: rangeBounds.after ?? undefined,
        to: rangeBounds.before ?? undefined,
      })}`;
      task(
        async () => {
          const resp = await apiFetch(url);
          const blob = await resp.blob();
          const objUrl = URL.createObjectURL(blob);
          const a = document.createElement('a');
          a.href = objUrl;
          a.download = format === 'beancount' ? 'wx-db-ledger.beancount' : 'wx-db-ledger.csv';
          document.body.appendChild(a);
          a.click();
          a.remove();
          window.setTimeout(() => URL.revokeObjectURL(objUrl), 2000);
        },
        `正在导出 ${label}`,
        `已导出 ${label}`
      );
    },
    [rangeBounds.after, rangeBounds.before]
  );

  const exportItems: Act[] = useMemo(
    () => [
      { n: '导出 Beancount', go: () => exportLedger('beancount') },
      { n: '导出 CSV', go: () => exportLedger('csv') },
    ],
    [exportLedger]
  );

  const checkItems = useMemo(() => {
    if (!issuesData) return [];
    const list: Array<{
      key: string;
      title: string;
      detail: string;
      entryRef?: LedgerIssueEntryRef;
      highlightIds?: string[];
    }> = [];
    const pendingRefundIds = new Set<string>();
    (issuesData.pending_refunds || []).forEach((pr, idx) => {
      if (pr.refund_settlement_id) pendingRefundIds.add(pr.refund_settlement_id);
      if (pr.entry_ref?.entry_id) pendingRefundIds.add(pr.entry_ref.entry_id);
      const prIds = Array.from(
        new Set(
          [pr.refund_settlement_id, pr.entry_ref?.entry_id].filter((x): x is string => Boolean(x))
        )
      );
      list.push({
        key: `pr-${pr.refund_settlement_id || idx}`,
        title: '退款没有找到原单',
        detail: fmtIssueRefDetail(pr.entry_ref),
        entryRef: pr.entry_ref,
        highlightIds: prIds.length > 0 ? prIds : undefined,
      });
    });
    (issuesData.match_candidates || []).forEach((mc, idx) => {
      const candidateIds = Array.from(
        new Set(
          [mc.left_settlement_id, mc.right_settlement_id, mc.entry_ref?.entry_id].filter(
            (x): x is string => Boolean(x)
          )
        )
      );
      list.push({
        key: `mc-${mc.id || idx}`,
        title: '可能重复记了一笔',
        detail: fmtIssueRefDetail(mc.entry_ref),
        entryRef: mc.entry_ref,
        highlightIds: candidateIds.length > 0 ? candidateIds : undefined,
      });
    });
    (issuesData.issues || []).forEach((iss, idx) => {
      const ref = iss.entry_ref;
      if (
        iss.kind === 'pending_refund_allocation' ||
        (ref?.entry_id && pendingRefundIds.has(ref.entry_id))
      ) {
        return;
      }
      const issueIds = Array.from(
        new Set(
          [...(iss.settlement_ids || []), ref?.entry_id].filter((x): x is string => Boolean(x))
        )
      );
      list.push({
        key: `iss-${iss.id || idx}`,
        title: (iss.kind && LEDGER_ISSUE_TITLE[iss.kind]) || '账目待核对',
        detail: fmtIssueRefDetail(ref),
        entryRef: ref,
        highlightIds: issueIds.length > 0 ? issueIds : undefined,
      });
    });
    return list;
  }, [issuesData]);

  // Attribute pending reconciliation items to statement files by `[period_start, period_end]`
  const pendingCountByStatement = useMemo(() => {
    const counts = new Map<string | number, number>();
    if (!statementsData?.length || checkItems.length === 0) return counts;

    const hasBounds = (s: LedgerStatementRow) => s.period_start != null || s.period_end != null;

    let unmatched = 0;
    for (const item of checkItems) {
      const ts = item.entryRef?.occurred_at;
      let matched = false;
      if (ts != null) {
        for (const stmt of statementsData) {
          if (!hasBounds(stmt)) continue;
          const afterStart = stmt.period_start == null || ts >= stmt.period_start;
          const beforeEnd = stmt.period_end == null || ts <= stmt.period_end;
          if (afterStart && beforeEnd) {
            counts.set(stmt.id, (counts.get(stmt.id) || 0) + 1);
            matched = true;
          }
        }
      }
      if (!matched) unmatched += 1;
    }

    if (unmatched > 0 && statementsData.length === 1 && !hasBounds(statementsData[0])) {
      counts.set(statementsData[0].id, (counts.get(statementsData[0].id) || 0) + unmatched);
    }
    return counts;
  }, [statementsData, checkItems]);

  const jumpToEntry = (ref: LedgerIssueEntryRef, ids?: string[]) => {
    const hlIds = Array.from(
      new Set((ids && ids.length > 0 ? ids : [ref.entry_id]).filter(Boolean))
    );
    const hl = hlIds.join(',');
    if (ref.currency) setCur(ref.currency);
    if (ref.month) {
      userPickedYmRef.current = true;
      setYm(ref.month);
    }
    restoredRef.current = true;
    scrolledHighlightRef.current = null;
    setHighlightRaw(hl);
    navigate(
      `/ledger${qs({
        month: ref.month || undefined,
        currency: ref.currency || undefined,
        highlight: hl,
      })}`
    );
  };

  const handleCtxChange = (v: string) => {
    if (isE) {
      userPickedYmRef.current = true;
      setCur(v);
      setYm(null);
    } else {
      setDir(v as 'all' | 'in' | 'out');
    }
  };

  const hasMissError =
    (isE &&
      entriesFeed.items.length === 0 &&
      (Boolean(entriesFeed.error) ||
        (Boolean(probeSummaryError) && !curProbe) ||
        (Boolean(summaryError) && !activeSummary))) ||
    ((isT || isR) &&
      activeTransferItems.length === 0 &&
      (Boolean(transfersFeed.error) ||
        (Boolean(transfersYearBarsError) && !transfersYearBars) ||
        (Boolean(transfersMetaError) && !transfersMeta))) ||
    (isC && ((Boolean(issuesError) && !issuesData) || (Boolean(statementsError) && !statementsData)));

  const handleRetryMiss = useCallback(() => {
    onRetryLink();
    if (isE) {
      if (probeSummaryError || !curProbe) void refetchProbeSummary();
      if (summaryError || !activeSummary) void refetchSummary();
      if (entriesFeed.error || entriesFeed.items.length === 0) void entriesFeed.refetch();
    } else if (isT || isR) {
      if (transfersYearBarsError || !transfersYearBars) void refetchTransfersYearBars();
      if (transfersMetaError || !transfersMeta) void refetchTransfersMeta();
      if (transfersFeed.error || activeTransferItems.length === 0) void transfersFeed.refetch();
    } else if (isC) {
      if (issuesError || !issuesData) void refetchIssues();
      if (statementsError || !statementsData) void refetchStatements();
    }
  }, [
    onRetryLink,
    isE,
    isT,
    isR,
    isC,
    probeSummaryError,
    curProbe,
    summaryError,
    activeSummary,
    entriesFeed.error,
    entriesFeed.items.length,
    entriesFeed.refetch,
    transfersYearBarsError,
    transfersYearBars,
    transfersMetaError,
    transfersMeta,
    transfersFeed.error,
    transfersFeed.refetch,
    activeTransferItems.length,
    issuesError,
    issuesData,
    statementsError,
    statementsData,
    refetchProbeSummary,
    refetchSummary,
    refetchTransfersYearBars,
    refetchTransfersMeta,
    refetchIssues,
    refetchStatements,
  ]);

  const emptyState =
    !isInitialLoading &&
    ((isE &&
      Boolean(entriesKey) &&
      !entriesFeed.loading &&
      !entriesFeed.error &&
      entriesFeed.items.length === 0) ||
      ((isT || isR) &&
        Boolean(transfersKey) &&
        !transfersFeed.loading &&
        !transfersFeed.error &&
        activeTransferItems.length === 0));

  if (hasMissError) {
    return (
      <Page className="solo">
        <Status kind="miss" onRetry={handleRetryMiss} />
      </Page>
    );
  }

  return (
    <Page ref={pageRef} className="solo">
      <div className="stage">
        <main className="main" aria-label="账单">
          <div
            ref={scrRef}
            className="scr flow"
            tabIndex={0}
            aria-label="账单内容"
            onScroll={(e) => saveScroll('ledger:scr', e.currentTarget.scrollTop)}
          >
            <div className="led">
              {isInitialLoading ? (
                <Skeleton kind="table" />
              ) : (
                <>
                  {!isC && (
                    <>
                      <header className="lh">
                        <div>
                          <h2>{ym ? fmtMonthLabel(ym) : '近 12 个月'}</h2>
                          <p className="lsum">
                            {headerSums.map((s) => (
                              <span key={s.l}>
                                {s.l}
                                <b>
                                  {summaryReady ? (
                                    <Counter value={s.v} currency={s.cur} unit={s.unit} />
                                  ) : (
                                    '—'
                                  )}
                                </b>
                              </span>
                            ))}
                          </p>
                        </div>
                        <MonthBars
                          months={monthBarsData}
                          active={ym}
                          onPick={(k) => {
                            userPickedYmRef.current = true;
                            setYm((prev) => (prev === k ? null : k));
                          }}
                          formatValue={
                            isR
                              ? (n: number) => `${n} 个`
                              : (n: number) => fmtMinor(n, isE ? cur : 'CNY', isE ? entryScale : 2)
                          }
                        />
                      </header>

                      {ctxItems && (
                        <div className="sm dirs">
                          <Tabs
                            items={ctxItems}
                            value={isE ? cur : dir}
                            onPick={handleCtxChange}
                            label={isE ? '币种' : '方向'}
                            inline
                          />
                        </div>
                      )}
                    </>
                  )}

                  {isE &&
                    (entriesFeed.loading && entriesFeed.items.length === 0 ? (
                      <Skeleton kind="table" />
                    ) : entriesFeed.items.length > 0 ? (
                      <>
                        <table className="tbl">
                          <thead>
                            <tr>
                              <th scope="col" style={{ '--w': '21%' } as CSSProperties}>
                                时间
                              </th>
                              <th scope="col" style={{ '--w': '36%' } as CSSProperties}>
                                对方
                              </th>
                              <th scope="col" style={{ '--w': '19%' } as CSSProperties}>
                                分类
                              </th>
                              <th
                                scope="col"
                                className="r"
                                style={{ '--w': '24%', '--ws': '29%' } as CSSProperties}
                              >
                                金额
                              </th>
                            </tr>
                          </thead>
                          <tbody>
                            {entriesFeed.items.map((e, i, arr) => {
                              const dk = fmtDateKey(e.occurred_at);
                              const same = i > 0 && fmtDateKey(arr[i - 1].occurred_at) === dk;
                              const dt = fmtLedgerRowDate(e.occurred_at, Boolean(ym), slim);
                              const isExp = e.tx_kind === 'expense' || e.direction === 'outflow';
                              const cat =
                                e.tx_kind === 'refund'
                                  ? `${e.category || ''}退款`
                                  : e.category || '';
                              const isHl = highlightSpec.ids.has(String(e.id));
                              return (
                                <tr key={e.id} data-id={String(e.id)} className={isHl ? 'hl' : undefined}>
                                  <td>
                                    <span className={`dt${same ? ' same' : ''}`}>{dt}</span>{' '}
                                    <span className="hm hm2">{fmtTime(e.occurred_at)}</span>
                                  </td>
                                  <td>
                                    <b>{e.counterparty || '未命名'}</b>
                                  </td>
                                  <td>{cat}</td>
                                  <td className="r">
                                    <span className={`amt${isExp ? '' : ' in'}`}>
                                      {isExp ? '−' : '+'}
                                      {/^[¥$€£]|^HK\$/.test(e.amount_formatted)
                                        ? e.amount_formatted
                                        : `${currencySymbol(e.amount?.currency || cur)}${e.amount_formatted}`}
                                    </span>
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                        <InfiniteSentinel
                          hasMore={entriesFeed.hasMore}
                          loading={entriesFeed.loadingMore}
                          error={Boolean(entriesFeed.moreError)}
                          offline={isOffline}
                          cursor={entriesFeed.nextCursor}
                          onLoadMore={() => void entriesFeed.loadMore()}
                        />
                      </>
                    ) : null)}

                  {isT &&
                    (transfersFeed.loading && activeTransferItems.length === 0 ? (
                      <Skeleton kind="table" />
                    ) : activeTransferItems.length > 0 ? (
                      <>
                        <table className="tbl">
                          <thead>
                            <tr>
                              <th scope="col" style={{ '--w': '21%' } as CSSProperties}>
                                时间
                              </th>
                              <th scope="col">对方</th>
                              <th scope="col" className="hd">
                                备注
                              </th>
                              <th
                                scope="col"
                                className="hd opt"
                                style={{ '--w': '15%' } as CSSProperties}
                              >
                                群聊
                              </th>
                              <th scope="col" style={{ '--w': '16%' } as CSSProperties}>
                                状态
                              </th>
                              <th
                                scope="col"
                                className="r"
                                style={{ '--w': '24%', '--ws': '29%' } as CSSProperties}
                              >
                                金额
                              </th>
                            </tr>
                          </thead>
                          <tbody>
                            {activeTransferItems.map((t, i, arr) => {
                              const dk = fmtDateKey(t.begin_ts);
                              const same = i > 0 && fmtDateKey(arr[i - 1].begin_ts) === dk;
                              const dt = fmtLedgerRowDate(t.begin_ts, Boolean(ym), slim);
                              const isOut = t.direction === 'out';
                              const who = t.counterpart_name || t.room_title || '对方';
                              const grp = t.room_title && t.room_title !== who ? t.room_title : '';
                              const isPending = t.status_code === 1 || t.status_text === '待收款';
                              const isOff =
                                t.status_code === 4 ||
                                t.status_code === 5 ||
                                t.status_text === '已退还' ||
                                t.status_text === '已过期';
                              const isHl =
                                (highlightSpec.msgId != null && t.message_id === highlightSpec.msgId) ||
                                highlightSpec.ids.has(t.transfer_id);
                              const go = () => {
                                if (t.room_id && t.message_id) {
                                  navigate(
                                    `/chat/${encodeURIComponent(t.room_id)}?around=${t.message_id}`
                                  );
                                } else if (t.room_id) {
                                  navigate(`/chat/${encodeURIComponent(t.room_id)}`);
                                }
                              };
                              return (
                                <tr
                                  key={t.transfer_id}
                                  data-id={t.transfer_id}
                                  className={`${t.room_id ? 'go' : ''}${isHl ? ' hl' : ''}`.trim() || undefined}
                                  title={t.room_id ? '打开会话' : undefined}
                                  onClick={t.room_id ? go : undefined}
                                >
                                  <td>
                                    <span className={`dt${same ? ' same' : ''}`}>{dt}</span>{' '}
                                    <span className="hm hm2">{fmtTime(t.begin_ts)}</span>
                                  </td>
                                  <td>
                                    {t.room_id ? (
                                      <button
                                        type="button"
                                        className="bare"
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          go();
                                        }}
                                      >
                                        <b>{who}</b>
                                      </button>
                                    ) : (
                                      <b>{who}</b>
                                    )}
                                  </td>
                                  <td className="hd">{t.memo || ''}</td>
                                  <td className="hd opt">{grp}</td>
                                  <td>
                                    <span className={isPending ? 'chip warn' : 'chip'}>
                                      {t.status_text || ''}
                                    </span>
                                  </td>
                                  <td className="r">
                                    <span className={`amt${isOff ? ' off' : isOut ? '' : ' in'}`}>
                                      {t.amount ? `${isOut ? '−' : '+'}${t.amount}` : '—'}
                                    </span>
                                  </td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                        <InfiniteSentinel
                          hasMore={transfersFeed.hasMore}
                          loading={transfersFeed.loadingMore}
                          error={Boolean(transfersFeed.moreError)}
                          offline={isOffline}
                          cursor={transfersFeed.nextCursor}
                          onLoadMore={() => void transfersFeed.loadMore()}
                        />
                      </>
                    ) : null)}

                  {isR &&
                    (transfersFeed.loading && activeTransferItems.length === 0 ? (
                      <Skeleton kind="table" />
                    ) : activeTransferItems.length > 0 ? (
                      <>
                        <table className="tbl">
                          <thead>
                            <tr>
                              <th scope="col" style={{ '--w': '21%' } as CSSProperties}>
                                时间
                              </th>
                              <th scope="col">祝福语</th>
                              <th scope="col" style={{ '--w': '20%' } as CSSProperties}>
                                发送人
                              </th>
                              <th scope="col" className="hd" style={{ '--w': '17%' } as CSSProperties}>
                                会话
                              </th>
                              <th scope="col" className="r" style={{ '--w': '16%' } as CSSProperties}>
                                状态
                              </th>
                            </tr>
                          </thead>
                          <tbody>
                            {activeTransferItems.map((r, i, arr) => {
                              const dk = fmtDateKey(r.begin_ts);
                              const same = i > 0 && fmtDateKey(arr[i - 1].begin_ts) === dk;
                              const dt = fmtLedgerRowDate(r.begin_ts, Boolean(ym), slim);
                              const dead = r.status_code === 4 || r.status_text === '已过期';
                              const isSplit = Boolean(r.is_group_split);
                              const baseMemo = r.memo || (isSplit ? '群收款' : '恭喜发财，大吉大利');
                              const displayMemo =
                                isSplit && r.amount ? `${baseMemo} ${r.amount}` : baseMemo;
                              const isHl =
                                (highlightSpec.msgId != null && r.message_id === highlightSpec.msgId) ||
                                highlightSpec.ids.has(r.transfer_id);
                              const go = () => {
                                if (r.room_id && r.message_id) {
                                  navigate(
                                    `/chat/${encodeURIComponent(r.room_id)}?around=${r.message_id}`
                                  );
                                } else if (r.room_id) {
                                  navigate(`/chat/${encodeURIComponent(r.room_id)}`);
                                }
                              };
                              return (
                                <tr
                                  key={r.transfer_id}
                                  data-id={r.transfer_id}
                                  className={`${r.room_id ? 'go' : ''}${dead ? ' dead' : ''}${isHl ? ' hl' : ''}`.trim() || undefined}
                                  title={r.room_id ? '打开会话' : undefined}
                                  onClick={r.room_id ? go : undefined}
                                >
                                  <td>
                                    <span className={`dt${same ? ' same' : ''}`}>{dt}</span>{' '}
                                    <span className="hm hm2">{fmtTime(r.begin_ts)}</span>
                                  </td>
                                  <td>
                                    {r.room_id ? (
                                      <button
                                        type="button"
                                        className="bare"
                                        onClick={(e) => {
                                          e.stopPropagation();
                                          go();
                                        }}
                                      >
                                        {!isSplit && <span className="hbi hm" aria-hidden="true" />}
                                        <b>{displayMemo}</b>
                                      </button>
                                    ) : (
                                      <>
                                        {!isSplit && <span className="hbi hm" aria-hidden="true" />}
                                        <b>{displayMemo}</b>
                                      </>
                                    )}
                                  </td>
                                  <td>
                                    {r.payer_is_self ? '我' : r.payer_name || r.counterpart_name || '好友'}
                                  </td>
                                  <td className="hd">{r.room_title || ''}</td>
                                  <td className="r">{r.status_text || ''}</td>
                                </tr>
                              );
                            })}
                          </tbody>
                        </table>
                        <InfiniteSentinel
                          hasMore={transfersFeed.hasMore}
                          loading={transfersFeed.loadingMore}
                          error={Boolean(transfersFeed.moreError)}
                          offline={isOffline}
                          cursor={transfersFeed.nextCursor}
                          onLoadMore={() => void transfersFeed.loadMore()}
                        />
                      </>
                    ) : null)}

                  {isC && (
                    <>
                      <h3>待核对</h3>
                      {issuesLoading && !issuesData ? (
                        <Skeleton kind="group" />
                      ) : checkItems.length === 0 ? (
                        <div className="lrow">
                          <span className="v">没有待核对的</span>
                        </div>
                      ) : (
                        checkItems.map((it) => (
                          <div key={it.key} className="lrow">
                            <span className="grow">
                              <span>{it.title}</span>
                              {it.detail && <span className="v">{it.detail}</span>}
                            </span>
                            {it.entryRef && (
                              <button
                                type="button"
                                className="lnk"
                                onClick={() => jumpToEntry(it.entryRef!, it.highlightIds)}
                              >
                                查看
                              </button>
                            )}
                          </div>
                        ))
                      )}

                      <h3>账单文件</h3>
                      {statementsLoading && !statementsData ? (
                        <Skeleton kind="group" />
                      ) : !statementsData?.length ? (
                        <div className="lrow">
                          <span className="v">还没有导入账单文件</span>
                        </div>
                      ) : (
                        statementsData.map((f) => {
                          const ctrl = f.control;
                          const rows = ctrl?.observed_total_rows ?? 0;
                          const bad = ctrl?.unparseable_rows ?? 0;
                          const mismatch = ctrl ? !ctrl.matches_control_totals : false;
                          const pending = pendingCountByStatement.get(f.id) ?? 0;
                          const hasWarn = mismatch || bad > 0 || pending > 0;
                          const detailParts: string[] = [];
                          if (rows > 0) detailParts.push(`${rows} 行`);
                          if (f.period_end) detailParts.push(`到 ${fmtDate(f.period_end)}`);
                          else if (f.imported_ms) {
                            detailParts.push(fmtDate(Math.floor(f.imported_ms / 1000)));
                          }
                          const statusText = mismatch
                            ? '汇总不符'
                            : bad > 0
                              ? `${bad} 行没有解析`
                              : pending > 0
                                ? `${pending} 笔待核对`
                                : '已核对';
                          return (
                            <div key={f.id} className="lrow">
                              <span className="grow truncate">{f.filename || '微信支付账单'}</span>
                              <span className="v hm">{detailParts.join('，')}</span>
                              <span
                                className={hasWarn ? 'chip warn' : 'chip'}
                                title={
                                  mismatch && ctrl?.discrepancies?.length
                                    ? ctrl.discrepancies.join('; ')
                                    : undefined
                                }
                              >
                                {statusText}
                              </span>
                            </div>
                          );
                        })
                      )}
                    </>
                  )}

                  {emptyState && <p className="empty">这段时间没有记录</p>}
                </>
              )}
            </div>
          </div>

          <span className="fade" aria-hidden="true" />
          <div className="fh">
            <Tabs
              items={navTabs}
              value={subroute}
              onPick={switchSubroute}
              label="账单分类"
            />
            <span className="grow" />
            {!isInitialLoading && ctxItems && (
              <div className="hm">
                <Tabs
                  items={ctxItems}
                  value={isE ? cur : dir}
                  onPick={handleCtxChange}
                  label={isE ? '币种' : '方向'}
                />
              </div>
            )}
            {!isInitialLoading && isE && <MenuButton icon="export" label="导出" items={exportItems} />}
          </div>
        </main>
      </div>
    </Page>
  );
}
