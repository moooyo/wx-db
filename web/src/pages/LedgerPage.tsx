import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Upload } from 'lucide-preact';
import {
  apiJson,
  currencySymbol,
  fmtDate,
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
  AnchorRect,
  LedgerEntriesResponse,
  LedgerEntry,
  LedgerIssueEntryRef,
  LedgerIssuesResponse,
  LedgerStatementRow,
  LedgerSubroute,
  LedgerSummaryResponse,
  ShowToastFn,
  TransfersResponse,
  WebTransferRow,
} from '../lib/ui-types';
import {
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../components/Motion';
import { MonthBars, buildRecent12Months } from '../components/MonthBars';
import { ContextMenu } from '../components/overlays/Primitives';

export interface LedgerPageProps {
  subroute: LedgerSubroute;
  params: URLSearchParams;
  showToast: ShowToastFn;
}

interface LedgerMemState {
  ym: string | null;
  cur: string;
  dir: 'all' | 'in' | 'out';
}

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

export function LedgerPage({ subroute, params, showToast }: LedgerPageProps) {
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
  const [expRect, setExpRect] = useState<AnchorRect | null>(null);
  const [highlightId, setHighlightId] = useState<string | null>(params.get('highlight'));

  const tz = useMemo(() => getLocalTzOffsetMins(), []);

  useEffect(() => {
    const pm = params.get('month');
    const pc = params.get('currency');
    const ph = params.get('highlight');
    if (pm !== null) {
      userPickedYmRef.current = true;
      setYm(pm || null);
    }
    if (pc) {
      setCur((prev) => (prev !== pc ? pc : prev));
    }
    if (ph) {
      setHighlightId(ph);
      const t = window.setTimeout(() => setHighlightId(null), 2600);
      return () => window.clearTimeout(t);
    }
  }, [params.toString()]);

  useEffect(() => {
    savePageState<LedgerMemState>('ledger:state', { ym, cur, dir });
  }, [ym, cur, dir]);

  const isE = subroute === 'entries';
  const isT = subroute === 'transfers';
  const isR = subroute === 'red-packets';
  const isC = subroute === 'check';

  const monthBounds = useMemo(
    () => (ym ? monthToUnixRange(ym) : { after: null, before: null }),
    [ym]
  );

  // Summary (for entries: monthly bars + currencies + period totals)
  const summaryUrl = isE
    ? `/api/ledger/summary${qs({
        currency: cur,
        month: ym || undefined,
      })}`
    : null;
  const { data: summary } = useQuery<LedgerSummaryResponse>(
    summaryUrl,
    (signal) => apiJson<LedgerSummaryResponse>(summaryUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  // Fall back to the latest available statement month when the default calendar month has no entries
  useEffect(() => {
    if (!isE || userPickedYmRef.current || !ym) return;
    if (summary?.months?.length && !summary.months.includes(ym)) {
      setYm(summary.months[0]);
    }
  }, [isE, ym, summary]);

  // Entries infinite table
  const entriesKey = isE
    ? `/api/ledger/entries${qs({
        currency: cur,
        month: ym || undefined,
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
          cursor: cursor ?? undefined,
          limit: 50,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (e) => e.id,
  });

  // Transfers / Red Packets query
  const transferKind = isT ? 'transfer' : isR ? 'red_envelope' : undefined;
  const transfersKey =
    isT || isR
      ? `/api/transfers${qs({
          kind: transferKind,
          direction: dir === 'all' ? undefined : dir,
          after: monthBounds.after ?? undefined,
          before: monthBounds.before ?? undefined,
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
          after: monthBounds.after ?? undefined,
          before: monthBounds.before ?? undefined,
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

  const transfersMetaUrl =
    isT || isR
      ? `/api/transfers${qs({
          kind: transferKind,
          after: monthBounds.after ?? undefined,
          before: monthBounds.before ?? undefined,
          tz,
          limit: 1,
        })}`
      : null;
  const { data: transfersMeta } = useQuery<TransfersResponse>(
    transfersMetaUrl,
    (signal) => apiJson<TransfersResponse>(transfersMetaUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  // Check tab queries: /api/ledger/issues + /api/ledger/statements
  const { data: issuesData, loading: issuesLoading } = useQuery<LedgerIssuesResponse>(
    isC ? '/api/ledger/issues' : null,
    (signal) => apiJson<LedgerIssuesResponse>('/api/ledger/issues', { signal }),
    { staleTimeMs: 30_000 }
  );
  const { data: statementsData, loading: statementsLoading } = useQuery<LedgerStatementRow[]>(
    isC ? '/api/ledger/statements' : null,
    (signal) => apiJson<LedgerStatementRow[]>('/api/ledger/statements', { signal }),
    { staleTimeMs: 30_000 }
  );

  // Scroll highlighted entry into view when jumped from 对账
  useLayoutEffect(() => {
    if (!highlightId || !isE || !scrRef.current) return;
    const row = scrRef.current.querySelector<HTMLElement>(
      `[data-id="${CSS.escape(highlightId)}"]`
    );
    if (row) {
      const sc = scrRef.current;
      sc.scrollTop +=
        row.getBoundingClientRect().top - sc.getBoundingClientRect().top - sc.clientHeight * 0.4;
    }
  }, [highlightId, isE, entriesFeed.items.length]);

  const restoredRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredRef.current || highlightId || !scrRef.current) return;
    restoredRef.current = true;
    const y = getSavedScroll('ledger:scr');
    if (y > 0) scrRef.current.scrollTop = y;
  }, [highlightId]);

  const entryScale = summary?.scale ?? 2;

  // Build 12-month bars dataset, keeping the active month inside the visible window
  const monthBarsData = useMemo(() => {
    const map: Record<string, number> = {};
    if (isE && summary?.by_month) {
      for (const [m, tot] of Object.entries(summary.by_month)) {
        map[m] = tot.expense_minor;
      }
    } else if (isT && transfersMeta?.summary?.by_month) {
      for (const [m, tot] of Object.entries(transfersMeta.summary.by_month)) {
        map[m] = tot.settled_sum_cents;
      }
    } else if (isR && transfersMeta?.summary?.by_month) {
      for (const [m, tot] of Object.entries(transfersMeta.summary.by_month)) {
        map[m] = tot.total_count;
      }
    }
    const dataMonths = Object.keys(map)
      .filter((k) => /^\d{4}-\d{2}$/.test(k))
      .sort();
    const latestDataYm = dataMonths[dataMonths.length - 1] ?? null;
    let endYm: string | null = latestDataYm;
    if (ym && /^\d{4}-\d{2}$/.test(ym)) {
      const toMonthIdx = (s: string) => Number(s.slice(0, 4)) * 12 + (Number(s.slice(5, 7)) - 1);
      if (!endYm || ym > endYm || toMonthIdx(endYm) - toMonthIdx(ym) >= 12) {
        endYm = ym;
      }
    }
    return buildRecent12Months(map, endYm);
  }, [isE, isT, isR, summary?.by_month, transfersMeta?.summary?.by_month, ym]);

  const headerSums = useMemo(() => {
    if (isE) {
      return [
        { l: '支出', v: fmtMinor(summary?.expense_minor || 0, cur, entryScale) },
        { l: '收入', v: fmtMinor(summary?.income_minor || 0, cur, entryScale) },
        { l: '退款', v: fmtMinor(summary?.refund_minor || 0, cur, entryScale) },
      ];
    }
    const ts = transfersMeta?.summary;
    if (isT) {
      return [
        { l: '转出', v: fmtMinor(ts?.settled_out_sum_cents ?? ts?.out_sum_cents ?? 0, 'CNY') },
        { l: '收到', v: fmtMinor(ts?.settled_in_sum_cents ?? ts?.in_sum_cents ?? 0, 'CNY') },
        { l: '未完成', v: `${ts?.unsettled_count || 0} 笔` },
      ];
    }
    return [
      { l: '收到', v: `${ts?.in_count || 0} 个` },
      { l: '发出', v: `${ts?.out_count || 0} 个` },
      { l: '已过期', v: `${ts?.expired_count || 0} 个` },
    ];
  }, [isE, isT, summary, transfersMeta?.summary, cur, entryScale]);

  const currencies = useMemo(() => {
    const list = summary?.currencies?.length ? summary.currencies : ['CNY'];
    if (!list.includes(cur)) return [cur, ...list];
    return list;
  }, [summary?.currencies, cur]);

  const ctxItems = useMemo(() => {
    if (isE) {
      if (currencies.length < 2) return null;
      return currencies.map((c) => ({
        value: c,
        label: c === 'CNY' ? '人民币' : c === 'HKD' ? '港币' : c === 'USD' ? '美元' : c,
      }));
    }
    if (isT || isR) {
      return [
        { value: 'all', label: '全部' },
        { value: 'in', label: '收到' },
        { value: 'out', label: isR ? '发出' : '转出' },
      ];
    }
    return null;
  }, [isE, isT, isR, currencies]);

  const switchSubroute = (v: LedgerSubroute) => {
    if (scrRef.current) scrRef.current.scrollTop = 0;
    setDir('all');
    userPickedYmRef.current = false;
    setYm(v === 'entries' ? nowYm : null);
    setExpRect(null);
    const path =
      v === 'entries'
        ? '/ledger'
        : v === 'transfers'
          ? '/ledger/transfers'
          : v === 'red-packets'
            ? '/ledger/red-packets'
            : '/ledger/check';
    navigate(path);
  };

  const triggerExport = (format: 'beancount' | 'csv') => {
    setExpRect(null);
    const url = `/api/ledger/export${qs({
      format,
      from: monthBounds.after ?? undefined,
      to: monthBounds.before ?? undefined,
    })}`;
    const a = document.createElement('a');
    a.href = url;
    a.download = format === 'beancount' ? 'wx-db-ledger.beancount' : 'wx-db-ledger.csv';
    document.body.appendChild(a);
    a.click();
    a.remove();
    showToast(format === 'beancount' ? '已开始导出 Beancount' : '已开始导出 CSV');
  };

  const checkItems = useMemo(() => {
    if (!issuesData) return [];
    const list: Array<{
      key: string;
      title: string;
      detail: string;
      entryRef?: LedgerIssueEntryRef;
    }> = [];
    const pendingRefundIds = new Set<string>();
    (issuesData.pending_refunds || []).forEach((pr, idx) => {
      if (pr.refund_settlement_id) pendingRefundIds.add(pr.refund_settlement_id);
      if (pr.entry_ref?.entry_id) pendingRefundIds.add(pr.entry_ref.entry_id);
      list.push({
        key: `pr-${pr.refund_settlement_id || idx}`,
        title: '退款没有找到原单',
        detail: fmtIssueRefDetail(pr.entry_ref),
        entryRef: pr.entry_ref,
      });
    });
    (issuesData.match_candidates || []).forEach((mc, idx) => {
      list.push({
        key: `mc-${mc.id || idx}`,
        title: '可能重复记了一笔',
        detail: fmtIssueRefDetail(mc.entry_ref),
        entryRef: mc.entry_ref,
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
      list.push({
        key: `iss-${iss.id || idx}`,
        title: (iss.kind && LEDGER_ISSUE_TITLE[iss.kind]) || '账目待核对',
        detail: fmtIssueRefDetail(ref),
        entryRef: ref,
      });
    });
    return list;
  }, [issuesData]);

  const jumpToEntry = (ref: LedgerIssueEntryRef) => {
    if (ref.currency) setCur(ref.currency);
    if (ref.month) {
      userPickedYmRef.current = true;
      setYm(ref.month);
    }
    setHighlightId(ref.entry_id);
    navigate(
      `/ledger${qs({
        month: ref.month || undefined,
        currency: ref.currency || undefined,
        highlight: ref.entry_id,
      })}`
    );
  };

  const handleScroll = () => {
    const sc = scrRef.current;
    if (!sc) return;
    saveScroll('ledger:scr', sc.scrollTop);
    if (sc.scrollHeight - sc.scrollTop - sc.clientHeight < 500) {
      if (isE && entriesFeed.hasMore && !entriesFeed.loadingMore) void entriesFeed.loadMore();
      if ((isT || isR) && transfersFeed.hasMore && !transfersFeed.loadingMore) {
        void transfersFeed.loadMore();
      }
    }
  };

  const emptyState =
    (isE && !entriesFeed.loading && entriesFeed.items.length === 0) ||
    ((isT || isR) && !transfersFeed.loading && transfersFeed.items.length === 0);

  return (
    <div
      class="wx solo"
      onKeyDown={(e) => {
        if (e.key === 'Escape') setExpRect(null);
        else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          navigate('/search');
        }
      }}
    >
      <div class="stage">
        <main class="main" aria-label="账单">
          <div
            ref={scrRef}
            class="scr flow"
            tabIndex={0}
            aria-label="账单内容"
            onScroll={handleScroll}
          >
            <div class="led">
              {!isC && (
                <>
                  <header class="lh">
                    <div>
                      <h2>{ym ? fmtMonthLabel(ym) : '近 12 个月'}</h2>
                      <p class="lsum">
                        {headerSums.map((s) => (
                          <span key={s.l}>
                            {s.l}
                            <b>{s.v}</b>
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
                    <div class="sm" style={{ margin: '0 0 10px' }}>
                      <SegmentedControl
                        items={ctxItems}
                        value={isE ? cur : dir}
                        onChange={(v) => {
                          if (isE) {
                            userPickedYmRef.current = true;
                            setCur(v);
                            setYm(null);
                          } else {
                            setDir(v as 'all' | 'in' | 'out');
                          }
                        }}
                        ariaLabel={isE ? '币种' : '方向'}
                      />
                    </div>
                  )}
                </>
              )}

              {/* Entries Table */}
              {isE &&
                (entriesFeed.loading && entriesFeed.items.length === 0 ? (
                  <LoadingState text="载入流水…" />
                ) : entriesFeed.items.length > 0 ? (
                  <>
                    <table class="tb">
                      <thead>
                        <tr>
                          <th scope="col" class="wt" style={{ width: '21%' }}>
                            时间
                          </th>
                          <th scope="col" class="wq" style={{ width: '39%' }}>
                            对方
                          </th>
                          <th scope="col" class="wc" style={{ width: '20%' }}>
                            分类
                          </th>
                          <th scope="col" class="r wa" style={{ width: '20%' }}>
                            金额
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {entriesFeed.items.map((e, i, arr) => {
                          const dt = fmtDate(e.occurred_at);
                          const same = i > 0 && fmtDate(arr[i - 1].occurred_at) === dt;
                          const isExp = e.tx_kind === 'expense' || e.direction === 'outflow';
                          const cat =
                            e.tx_kind === 'refund'
                              ? `${e.category || ''}退款`
                              : e.category || '';
                          return (
                            <tr
                              key={e.id}
                              data-id={String(e.id)}
                              class={highlightId === String(e.id) ? 'hl' : ''}
                            >
                              <td>
                                <span class={`dt ${same ? 'same' : ''}`}>{dt}</span>{' '}
                                <span class="hm hm2">{fmtTime(e.occurred_at)}</span>
                              </td>
                              <td>
                                <b>{e.counterparty || '未命名'}</b>
                              </td>
                              <td>{cat}</td>
                              <td class="r">
                                <span class={`amt ${isExp ? '' : 'in'}`}>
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
                    <InfiniteScrollFooter
                      hasMore={entriesFeed.hasMore}
                      loading={entriesFeed.loadingMore}
                      error={Boolean(entriesFeed.moreError)}
                      cursor={entriesFeed.nextCursor}
                      onLoadMore={() => void entriesFeed.loadMore()}
                      compact
                    />
                  </>
                ) : null)}

              {/* Transfers Table */}
              {isT &&
                (transfersFeed.loading && transfersFeed.items.length === 0 ? (
                  <LoadingState text="载入转账…" />
                ) : transfersFeed.items.length > 0 ? (
                  <>
                    <table class="tb">
                      <thead>
                        <tr>
                          <th scope="col" class="wt" style={{ width: '21%' }}>
                            时间
                          </th>
                          <th scope="col" class="wp" style={{ width: '19%' }}>
                            对方
                          </th>
                          <th scope="col" class="hd" style={{ width: '17%' }}>
                            备注
                          </th>
                          <th scope="col" class="hd" style={{ width: '15%' }}>
                            群聊
                          </th>
                          <th scope="col" class="ws" style={{ width: '11%' }}>
                            状态
                          </th>
                          <th scope="col" class="r wa" style={{ width: '17%' }}>
                            金额
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {transfersFeed.items.map((t, i, arr) => {
                          const dt = fmtDate(t.begin_ts);
                          const same = i > 0 && fmtDate(arr[i - 1].begin_ts) === dt;
                          const isOut = t.direction === 'out';
                          const who = t.counterpart_name || t.room_title || '对方';
                          const grp = t.room_title && t.room_title !== who ? t.room_title : '';
                          const isPending = t.status_code === 1 || t.status_text === '待收款';
                          const isOff =
                            t.status_code === 4 ||
                            t.status_code === 5 ||
                            t.status_text === '已退还' ||
                            t.status_text === '已过期';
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
                              class={t.room_id ? 'go' : ''}
                              title={t.room_id ? '打开会话' : undefined}
                              onClick={go}
                            >
                              <td>
                                <span class={`dt ${same ? 'same' : ''}`}>{dt}</span>{' '}
                                <span class="hm hm2">{fmtTime(t.begin_ts)}</span>
                              </td>
                              <td>
                                <button
                                  type="button"
                                  class="bare"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    go();
                                  }}
                                >
                                  <b>{who}</b>
                                </button>
                              </td>
                              <td class="hd">{t.memo || ''}</td>
                              <td class="hd">{grp}</td>
                              <td>
                                <span
                                  class={isPending ? 'chip warn' : 'chip'}
                                  style={{ fontSize: '14px' }}
                                >
                                  {t.status_text || ''}
                                </span>
                              </td>
                              <td class="r">
                                <span class={`amt ${isOff ? 'off' : isOut ? '' : 'in'}`}>
                                  {t.amount ? `${isOut ? '−' : '+'}${t.amount}` : '—'}
                                </span>
                              </td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                    <InfiniteScrollFooter
                      hasMore={transfersFeed.hasMore}
                      loading={transfersFeed.loadingMore}
                      error={Boolean(transfersFeed.moreError)}
                      cursor={transfersFeed.nextCursor}
                      onLoadMore={() => void transfersFeed.loadMore()}
                      compact
                    />
                  </>
                ) : null)}

              {/* Red Packets Table */}
              {isR &&
                (transfersFeed.loading && transfersFeed.items.length === 0 ? (
                  <LoadingState text="载入红包…" />
                ) : transfersFeed.items.length > 0 ? (
                  <>
                    <table class="tb">
                      <thead>
                        <tr>
                          <th scope="col" class="wt" style={{ width: '21%' }}>
                            时间
                          </th>
                          <th scope="col" class="wr" style={{ width: '35%' }}>
                            祝福语
                          </th>
                          <th scope="col" class="wf" style={{ width: '15%' }}>
                            谁发的
                          </th>
                          <th scope="col" class="hd" style={{ width: '17%' }}>
                            会话
                          </th>
                          <th scope="col" class="r ws" style={{ width: '12%' }}>
                            状态
                          </th>
                        </tr>
                      </thead>
                      <tbody>
                        {transfersFeed.items.map((r, i, arr) => {
                          const dt = fmtDate(r.begin_ts);
                          const same = i > 0 && fmtDate(arr[i - 1].begin_ts) === dt;
                          const dead = r.status_code === 4 || r.status_text === '已过期';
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
                              class={`${r.room_id ? 'go' : ''} ${dead ? 'dead' : ''}`}
                              title={r.room_id ? '打开会话' : undefined}
                              onClick={go}
                            >
                              <td>
                                <span class={`dt ${same ? 'same' : ''}`}>{dt}</span>{' '}
                                <span class="hm hm2">{fmtTime(r.begin_ts)}</span>
                              </td>
                              <td>
                                <button
                                  type="button"
                                  class="bare hb-btn"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    go();
                                  }}
                                >
                                  <span class="hbi hm" aria-hidden="true" />
                                  <b class="truncate">{r.memo || '恭喜发财，大吉大利'}</b>
                                </button>
                              </td>
                              <td>{r.payer_is_self ? '我' : r.payer_name || r.counterpart_name || '好友'}</td>
                              <td class="hd">{r.room_title || ''}</td>
                              <td class="r">{r.status_text || ''}</td>
                            </tr>
                          );
                        })}
                      </tbody>
                    </table>
                    <InfiniteScrollFooter
                      hasMore={transfersFeed.hasMore}
                      loading={transfersFeed.loadingMore}
                      error={Boolean(transfersFeed.moreError)}
                      cursor={transfersFeed.nextCursor}
                      onLoadMore={() => void transfersFeed.loadMore()}
                      compact
                    />
                  </>
                ) : null)}

              {/* Check Tab: 待核对 + 账单文件 */}
              {isC && (
                <>
                  <h3>待核对</h3>
                  {issuesLoading && !issuesData ? (
                    <LoadingState text="检查对账记录…" />
                  ) : checkItems.length === 0 ? (
                    <div class="lrow">
                      <span class="v">没有待核对项目</span>
                    </div>
                  ) : (
                    checkItems.map((it) => (
                      <div key={it.key} class="lrow">
                        <span class="grow">
                          <span style={{ display: 'block' }}>{it.title}</span>
                          {it.detail && <span class="v">{it.detail}</span>}
                        </span>
                        {it.entryRef && (
                          <button
                            type="button"
                            class="lnk"
                            style={{ fontSize: '14.5px' }}
                            onClick={() => jumpToEntry(it.entryRef!)}
                          >
                            查看
                          </button>
                        )}
                      </div>
                    ))
                  )}

                  <h3>账单文件</h3>
                  {statementsLoading && !statementsData ? (
                    <LoadingState text="载入账单文件…" />
                  ) : !statementsData?.length ? (
                    <div class="lrow">
                      <span class="v">尚未导入微信支付账单文件</span>
                    </div>
                  ) : (
                    statementsData.map((f) => {
                      const ctrl = f.control;
                      const rows = ctrl?.observed_total_rows ?? 0;
                      const bad = ctrl?.unparseable_rows ?? 0;
                      const mismatch = ctrl ? !ctrl.matches_control_totals : false;
                      const hasWarn = bad > 0 || mismatch;
                      const detailParts: string[] = [];
                      if (rows > 0) detailParts.push(`${rows} 行`);
                      if (bad > 0) detailParts.push(`${bad} 行没有解析`);
                      if (f.period_end) detailParts.push(`到 ${fmtDate(f.period_end)}`);
                      if (detailParts.length === 0 && f.imported_ms) {
                        detailParts.push(`导入于 ${fmtDate(Math.floor(f.imported_ms / 1000))}`);
                      }
                      return (
                        <div key={f.id} class="lrow">
                          <span class="grow truncate">{f.filename || '微信支付账单'}</span>
                          <span class="v hm">{detailParts.join('，')}</span>
                          <span
                            class={hasWarn ? 'chip warn' : 'chip'}
                            style={{ fontSize: '14px', minWidth: '72px', textAlign: 'right' }}
                            title={
                              mismatch && ctrl?.discrepancies?.length
                                ? ctrl.discrepancies.join('; ')
                                : undefined
                            }
                          >
                            {mismatch ? '汇总不符' : bad > 0 ? `${bad} 行异常` : '已核对'}
                          </span>
                        </div>
                      );
                    })
                  )}
                </>
              )}

              {emptyState && <p class="empty">这段时间没有记录</p>}
            </div>
          </div>

          <div class="fh">
            <div class="cap gl">
              <SegmentedControl
                items={[
                  { value: 'entries', label: '流水' },
                  { value: 'transfers', label: '转账' },
                  { value: 'red-packets', label: '红包' },
                  { value: 'check', label: '对账' },
                ]}
                value={subroute}
                onChange={switchSubroute}
                ariaLabel="账单分类"
              />
            </div>

            <span class="grow" />

            {isE && (
              <div class="cap gl">
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="导出"
                  title="导出"
                  aria-expanded={Boolean(expRect)}
                  onClick={(e) => {
                    const r =
                      e.currentTarget.closest('.cap')?.getBoundingClientRect() ??
                      e.currentTarget.getBoundingClientRect();
                    setExpRect((prev) => (prev ? null : r));
                  }}
                >
                  <Upload size={18} strokeWidth={1.7} aria-hidden="true" />
                </button>
              </div>
            )}

            {ctxItems && (
              <div class="cap gl hm">
                <SegmentedControl
                  items={ctxItems}
                  value={isE ? cur : dir}
                  onChange={(v) => {
                    if (isE) {
                      userPickedYmRef.current = true;
                      setCur(v);
                      setYm(null);
                    } else {
                      setDir(v as 'all' | 'in' | 'out');
                    }
                  }}
                  ariaLabel={isE ? '币种' : '方向'}
                />
              </div>
            )}

          </div>
        </main>
      </div>

      {expRect && (
        <ContextMenu
          anchorRect={expRect}
          gap={8}
          className="top-drop"
          onClose={() => setExpRect(null)}
          items={[
            { label: '导出 Beancount', onSelect: () => triggerExport('beancount') },
            { label: '导出 CSV', onSelect: () => triggerExport('csv') },
          ]}
        />
      )}
    </div>
  );
}
