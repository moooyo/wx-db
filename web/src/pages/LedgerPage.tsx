import { useEffect, useRef, useState } from 'preact/hooks';
import {
  Receipt,
  ArrowLeftRight,
  Gift,
  AlertCircle,
  FileSpreadsheet,
  CheckCircle2,
  Search,
  X,
} from 'lucide-preact';
import { apiJson, fmtFullDateTime, fmtMinorMoney, fmtShortDate, navigate, qs } from '../lib/api';
import { useQuery } from '../lib/query';
import type {
  DateRangeValue,
  LedgerEntriesResponse,
  LedgerEntry,
  LedgerIssuesResponse,
  LedgerStatementRow,
  LedgerSubroute,
  LedgerSummaryResponse,
  ShowToastFn,
  TransfersResponse,
  WebTransferRow,
} from '../lib/ui-types';
import {
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  SheenCard,
} from '../components/Motion';
import { DateRangePillPicker } from '../components/DateRangePicker';
import { ExportFormatPill, PillCombobox } from '../components/Controls';

export function LedgerPage({
  subroute = 'entries',
  showToast,
}: {
  subroute?: LedgerSubroute;
  showToast?: ShowToastFn;
}) {
  const [month, setMonth] = useState('all');
  const [currency, setCurrency] = useState('CNY');
  const [dateRange, setDateRange] = useState<DateRangeValue>({ after: null, before: null });
  const [entries, setEntries] = useState<LedgerEntry[]>([]);
  const [entriesCursor, setEntriesCursor] = useState<string | null>(null);
  const [loadingMoreEntries, setLoadingMoreEntries] = useState(false);
  const [entriesError, setEntriesError] = useState(false);
  const [direction, setDirection] = useState<'all' | 'in' | 'out'>('all');
  const [transferQ, setTransferQ] = useState('');
  const [debouncedQ, setDebouncedQ] = useState('');
  const [transferData, setTransferData] = useState<TransfersResponse | null>(null);
  const [loadingMoreTr, setLoadingMoreTr] = useState(false);
  const [transferError, setTransferError] = useState(false);
  const listReqSeqRef = useRef(0);
  const loadingMoreEntriesRef = useRef(false);
  const loadingMoreTrRef = useRef(false);

  useEffect(() => {
    const t = setTimeout(() => setDebouncedQ(transferQ.trim()), 180);
    return () => clearTimeout(t);
  }, [transferQ]);

  const handleDateRangeChange = (next: DateRangeValue) => {
    setDateRange(next);
    if (next.after || next.before) setMonth('all');
  };

  const handleMonthChange = (nextMonth: string) => {
    setMonth(nextMonth);
    if (nextMonth !== 'all') setDateRange({ after: null, before: null });
  };

  const hasDateRange = Boolean(dateRange.after || dateRange.before);
  const activeMonth = !hasDateRange && month && month !== 'all' ? month : '';
  const summaryUrl = `/api/ledger/summary${qs({
    currency,
    month: activeMonth,
    after: dateRange.after,
    before: dateRange.before,
  })}`;

  const summaryQuery = useQuery<LedgerSummaryResponse>(
    summaryUrl,
    (signal) => apiJson<LedgerSummaryResponse>(summaryUrl, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );
  const summary = summaryQuery.data ?? null;

  useEffect(() => {
    if (summary?.currencies?.length && !summary.currencies.includes(currency)) {
      setCurrency(summary.currencies[0]);
    }
  }, [summary?.currencies, currency]);

  const issuesQuery = useQuery<LedgerIssuesResponse>(
    '/api/ledger/issues',
    (signal) => apiJson<LedgerIssuesResponse>('/api/ledger/issues', { signal }),
    { staleTimeMs: 60_000 }
  );
  const statementsQuery = useQuery<LedgerStatementRow[]>(
    '/api/ledger/statements',
    (signal) => apiJson<LedgerStatementRow[]>('/api/ledger/statements', { signal }).catch(() => []),
    { staleTimeMs: 60_000 }
  );

  const issues = issuesQuery.data ?? null;
  const statements = statementsQuery.data ?? [];

  const entriesUrl =
    subroute === 'entries'
      ? `/api/ledger/entries${qs({
          limit: 100,
          currency,
          month: activeMonth,
          after: dateRange.after,
          before: dateRange.before,
        })}`
      : null;
  const entriesQuery = useQuery<LedgerEntriesResponse>(
    entriesUrl,
    (signal) => apiJson<LedgerEntriesResponse>(entriesUrl!, { signal }),
    { staleTimeMs: 30_000, enabled: subroute === 'entries' }
  );

  useEffect(() => {
    if (subroute !== 'entries') return;
    const ent = entriesQuery.data;
    if (!ent) return;
    listReqSeqRef.current += 1;
    loadingMoreEntriesRef.current = false;
    setLoadingMoreEntries(false);
    setEntriesError(false);
    setEntries(ent.items || []);
    setEntriesCursor(ent.next_cursor || null);
  }, [entriesQuery.data, subroute, month, currency, dateRange.after, dateRange.before]);

  const kind = subroute === 'transfers' ? 'transfer' : 'red_envelope';
  const dirQ = direction === 'all' ? '' : `&direction=${direction}`;
  const afterQ = dateRange.after ? `&after=${dateRange.after}` : '';
  const beforeQ = dateRange.before ? `&before=${dateRange.before}` : '';
  const qParam = debouncedQ ? `&q=${encodeURIComponent(debouncedQ)}` : '';
  const transfersUrl =
    subroute !== 'entries'
      ? `/api/transfers?kind=${kind}${dirQ}${afterQ}${beforeQ}${qParam}&limit=120`
      : null;

  const transfersQuery = useQuery<TransfersResponse>(
    transfersUrl,
    (signal) => apiJson<TransfersResponse>(transfersUrl!, { signal }),
    { staleTimeMs: 30_000, enabled: subroute !== 'entries' }
  );

  useEffect(() => {
    if (subroute === 'entries') return;
    const tr = transfersQuery.data;
    if (!tr) return;
    listReqSeqRef.current += 1;
    loadingMoreTrRef.current = false;
    setLoadingMoreTr(false);
    setTransferError(false);
    setTransferData(tr);
  }, [transfersQuery.data, subroute, direction, dateRange.after, dateRange.before, debouncedQ]);

  const loading = subroute === 'entries' ? entriesQuery.loading : transfersQuery.loading;

  const loadMoreTransfers = async () => {
    if (!transferData?.next_cursor || loadingMoreTrRef.current || loading) return;
    const reqSeq = listReqSeqRef.current;
    loadingMoreTrRef.current = true;
    setLoadingMoreTr(true);
    setTransferError(false);
    try {
      const res = await apiJson<TransfersResponse>(
        `/api/transfers?kind=${kind}${dirQ}${afterQ}${beforeQ}${qParam}&limit=120&cursor=${encodeURIComponent(
          transferData.next_cursor
        )}`
      );
      if (reqSeq !== listReqSeqRef.current) return;
      setTransferData((prev) => {
        const keyOf = (x: WebTransferRow) =>
          x.transfer_id || `${x.room_id}:${x.begin_ts}:${x.amount}`;
        const seen = new Set((prev?.items || []).map(keyOf));
        const fresh = (res.items || []).filter((x) => {
          const k = keyOf(x);
          if (seen.has(k)) return false;
          seen.add(k);
          return true;
        });
        return {
          ...res,
          items: [...(prev?.items || []), ...fresh],
        };
      });
    } catch {
      if (reqSeq === listReqSeqRef.current) setTransferError(true);
    } finally {
      if (reqSeq === listReqSeqRef.current) {
        loadingMoreTrRef.current = false;
        setLoadingMoreTr(false);
      }
    }
  };

  const loadMoreEntries = async () => {
    if (!entriesCursor || loadingMoreEntriesRef.current || loading) return;
    const reqSeq = listReqSeqRef.current;
    loadingMoreEntriesRef.current = true;
    setLoadingMoreEntries(true);
    setEntriesError(false);
    try {
      const res = await apiJson<LedgerEntriesResponse>(
        `/api/ledger/entries${qs({
          limit: 100,
          cursor: entriesCursor,
          currency,
          month: activeMonth,
          after: dateRange.after,
          before: dateRange.before,
        })}`
      );
      if (reqSeq !== listReqSeqRef.current) return;
      setEntries((prev) => {
        const keyOf = (x: LedgerEntry) =>
          String(x.id ?? `${x.occurred_at}:${x.amount_formatted}:${x.counterparty || ''}`);
        const seen = new Set(prev.map(keyOf));
        const fresh = (res.items || []).filter((x) => {
          const k = keyOf(x);
          if (seen.has(k)) return false;
          seen.add(k);
          return true;
        });
        return [...prev, ...fresh];
      });
      setEntriesCursor(res.next_cursor || null);
    } catch {
      if (reqSeq === listReqSeqRef.current) setEntriesError(true);
    } finally {
      if (reqSeq === listReqSeqRef.current) {
        loadingMoreEntriesRef.current = false;
        setLoadingMoreEntries(false);
      }
    }
  };

  const counts = summary?.counts || { entries: 0, transfers: 0, red_packets: 0, issues: 0 };

  const switchSub = (v: LedgerSubroute) => {
    if (v === 'entries') navigate('/ledger');
    else if (v === 'transfers') navigate('/ledger/transfers');
    else navigate('/ledger/red-packets');
  };

  const totalIssueCount =
    (issues?.issues?.length || 0) +
    (issues?.pending_refunds?.length || 0) +
    (issues?.match_candidates?.length || 0) +
    (issues?.parse_issues?.length || 0);

  return (
    <div class="page-scroll">
      <div class="page-inner">
        <div class="page-head">
          <div>
            <h1 class="page-title">账单</h1>
          </div>
          <div style={{ display: 'flex', gap: '10px', flexWrap: 'wrap', alignItems: 'center' }}>
            <DateRangePillPicker
              align="right"
              after={dateRange.after}
              before={dateRange.before}
              onChange={handleDateRangeChange}
            />
            <ExportFormatPill
              from={dateRange.after}
              to={dateRange.before}
              onExported={(fmt) =>
                showToast?.(`已开始导出 ${fmt === 'beancount' ? 'Beancount' : 'CSV'} 账单`)
              }
            />
          </div>
        </div>

        <div style={{ marginBottom: '22px', maxWidth: '460px' }}>
          <SegmentedControl
            ariaLabel="账单分类"
            value={subroute}
            onChange={switchSub}
            items={[
              { value: 'entries', label: '账单流水', count: counts.entries },
              { value: 'transfers', label: '转账', count: counts.transfers },
              { value: 'red-packets', label: '红包', count: counts.red_packets },
            ]}
          />
        </div>

        {loading ? (
          <LoadingState />
        ) : subroute === 'entries' ? (
          <>
            <div
              style={{
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '12px',
                marginBottom: '18px',
              }}
            >
              <div style={{ display: 'flex', gap: '8px', flexWrap: 'wrap', alignItems: 'center' }}>
                <PillCombobox
                  ariaLabel="选择月份"
                  placeholder="筛选月份…"
                  value={month}
                  onChange={handleMonthChange}
                  options={[
                    { value: 'all', label: '全部月份' },
                    ...(summary?.months || []).map((m) => ({ value: m, label: m })),
                  ]}
                />
                {(summary?.currencies || ['CNY']).length > 1 && (
                  <SegmentedControl
                    ariaLabel="币种"
                    value={currency}
                    onChange={setCurrency}
                    items={(summary?.currencies || ['CNY']).map((c) => ({ value: c, label: c }))}
                  />
                )}
              </div>
              <span class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                只读账单视图 · 通过 CLI <span class="mono">wx-db import-csv</span> 导入新账单
              </span>
            </div>

            <div class="stat-grid">
              <div class="stat-card">
                <div class="stat-k">支出</div>
                <div class="stat-v">
                  {fmtMinorMoney(summary?.expense_minor || 0, summary?.scale ?? 2, currency)}
                </div>
              </div>
              <div class="stat-card">
                <div class="stat-k">收入</div>
                <div class="stat-v jade">
                  {fmtMinorMoney(summary?.income_minor || 0, summary?.scale ?? 2, currency)}
                </div>
              </div>
              <div class="stat-card">
                <div class="stat-k">退款</div>
                <div class="stat-v">
                  {fmtMinorMoney(summary?.refund_minor || 0, summary?.scale ?? 2, currency)}
                </div>
              </div>
              <div class="stat-card dark">
                <div class="stat-k">净支出</div>
                <div class="stat-v">
                  {fmtMinorMoney(summary?.net_expense_minor || 0, summary?.scale ?? 2, currency)}
                </div>
              </div>
            </div>

            <div class="search-msg-grid" style={{ gridTemplateColumns: 'minmax(0, 1fr) 310px' }}>
              <div>
                {entries.length === 0 ? (
                  <div class="card">
                    <EmptyState
                      icon={Receipt}
                      text="暂无账单流水，可使用 wx-db import-csv 导入微信支付账单 CSV"
                    />
                  </div>
                ) : (
                  <>
                    <div class="data-table-wrap">
                      <table class="data-table">
                        <thead>
                          <tr>
                            <th>时间</th>
                            <th>对方</th>
                            <th>类型 / 分类</th>
                            <th>来源</th>
                            <th class="num">金额</th>
                          </tr>
                        </thead>
                        <tbody>
                          {entries.map((it) => {
                            const dir =
                              it.direction ||
                              (it.tx_kind === 'income' || it.tx_kind === 'refund'
                                ? 'inflow'
                                : 'outflow');
                            const sign = dir === 'inflow' ? '+' : dir === 'outflow' ? '-' : '';
                            const amtColor =
                              dir === 'inflow'
                                ? 'var(--jade)'
                                : dir === 'neutral'
                                  ? 'var(--subtle)'
                                  : 'var(--ink)';
                            return (
                              <tr key={String(it.id)}>
                                <td class="mono subtle" style={{ whiteSpace: 'nowrap' }}>
                                  {fmtShortDate(it.occurred_at)}
                                </td>
                                <td style={{ fontWeight: 500, color: 'var(--ink)' }}>
                                  {it.counterparty || '—'}
                                </td>
                                <td>
                                  <span class="chip">{it.category || it.tx_kind}</span>
                                </td>
                                <td class="subtle">
                                  {it.source === 'statement' ? '账单文件' : '微信'}
                                </td>
                                <td
                                  class="num"
                                  style={{
                                    color: amtColor,
                                    fontWeight: 550,
                                  }}
                                >
                                  {sign}
                                  {it.amount_formatted} {it.amount?.currency}
                                </td>
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    </div>
                    <InfiniteScrollFooter
                      hasMore={Boolean(entriesCursor)}
                      loading={loadingMoreEntries}
                      error={entriesError}
                      cursor={entriesCursor}
                      onLoadMore={() => void loadMoreEntries()}
                      endText={`已加载全部 ${entries.length.toLocaleString('en-US')} 笔`}
                    />
                  </>
                )}
              </div>

              <div style={{ display: 'flex', flexDirection: 'column', gap: '16px' }}>
                <section class="card" style={{ padding: '16px 18px' }}>
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      marginBottom: '12px',
                    }}
                  >
                    <strong style={{ display: 'inline-flex', alignItems: 'center', gap: '6px' }}>
                      <AlertCircle size={15} aria-hidden="true" />
                      待核对（只读）
                    </strong>
                    <span class="mono subtle">{totalIssueCount}</span>
                  </div>
                  {totalIssueCount === 0 ? (
                    <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                      全部已对账核验
                    </div>
                  ) : (
                    <div
                      style={{
                        display: 'flex',
                        flexDirection: 'column',
                        gap: '8px',
                        fontSize: 'var(--fs-meta)',
                      }}
                    >
                      {(issues?.issues || []).slice(0, 8).map((iss, idx) => (
                        <div
                          key={`i-${idx}`}
                          style={{
                            padding: '8px 10px',
                            borderRadius: '10px',
                            background: 'var(--warn-soft)',
                            color: 'var(--warn-ink)',
                          }}
                        >
                          {iss.message || iss.kind}
                        </div>
                      ))}
                      {(issues?.pending_refunds || []).slice(0, 5).map((pr, idx) => (
                        <div
                          key={`pr-${idx}`}
                          style={{
                            padding: '8px 10px',
                            borderRadius: '10px',
                            background: 'var(--paper)',
                          }}
                        >
                          待匹配退款 ·{' '}
                          <span class="mono">{pr.refund_settlement_id?.slice(0, 12)}</span>
                        </div>
                      ))}
                      {(issues?.match_candidates || []).slice(0, 5).map((mc, idx) => (
                        <div
                          key={`mc-${idx}`}
                          style={{
                            padding: '8px 10px',
                            borderRadius: '10px',
                            background: 'var(--paper)',
                          }}
                        >
                          疑似匹配候选 · {mc.kind}
                        </div>
                      ))}
                      {(issues?.parse_issues?.length || 0) > 0 && (
                        <div
                          style={{
                            padding: '8px 10px',
                            borderRadius: '10px',
                            background: 'var(--warn-soft)',
                            color: 'var(--warn-ink)',
                          }}
                        >
                          解析异常行 · {issues!.parse_issues!.length} 条
                        </div>
                      )}
                    </div>
                  )}
                </section>

                <section class="card" style={{ padding: '16px 18px' }}>
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      marginBottom: '12px',
                    }}
                  >
                    <strong style={{ display: 'inline-flex', alignItems: 'center', gap: '6px' }}>
                      <FileSpreadsheet size={15} aria-hidden="true" />
                      账单文件
                    </strong>
                    <span class="mono subtle">{statements.length}</span>
                  </div>
                  {statements.length === 0 ? (
                    <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                      尚未导入账单文件
                    </div>
                  ) : (
                    <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
                      {statements.map((st) => {
                        const ctrl = st.control;
                        const ok = ctrl
                          ? ctrl.matches_control_totals && ctrl.unparseable_rows === 0
                          : true;
                        const discrepancySummary =
                          ctrl && !ok && ctrl.discrepancies.length > 0
                            ? ctrl.discrepancies.join('；')
                            : ctrl && ctrl.unparseable_rows > 0
                              ? `${ctrl.unparseable_rows} 行未能解析`
                              : null;
                        return (
                          <div
                            key={String(st.id)}
                            style={{
                              padding: '9px 11px',
                              borderRadius: '10px',
                              background: 'var(--paper)',
                              fontSize: 'var(--fs-meta)',
                            }}
                          >
                            <div
                              style={{
                                display: 'flex',
                                justifyContent: 'space-between',
                                gap: '6px',
                              }}
                            >
                              <strong class="truncate">
                                {st.filename || st.blob_sha256.slice(0, 12)}
                              </strong>
                              <span
                                class={`chip ${ok ? 'jade' : 'warn'}`}
                                title={discrepancySummary || undefined}
                              >
                                {ok ? (
                                  <CheckCircle2 size={11} aria-hidden="true" />
                                ) : (
                                  <AlertCircle size={11} aria-hidden="true" />
                                )}
                                {ok ? '校验通过' : '存在差额'}
                              </span>
                            </div>
                            <div
                              class="mono subtle"
                              style={{ fontSize: 'var(--fs-micro)', marginTop: '3px' }}
                            >
                              {fmtFullDateTime(Math.floor(st.imported_ms / 1000))}
                            </div>
                            {discrepancySummary && (
                              <div
                                style={{
                                  fontSize: 'var(--fs-micro)',
                                  color: 'var(--warn-ink)',
                                  marginTop: '4px',
                                  lineHeight: 1.4,
                                }}
                              >
                                {discrepancySummary}
                              </div>
                            )}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </section>
              </div>
            </div>
          </>
        ) : subroute === 'transfers' ? (
          <>
            <div
              style={{
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '12px',
                marginBottom: '18px',
              }}
            >
              <div style={{ width: '280px' }}>
                <SegmentedControl
                  ariaLabel="转账方向"
                  value={direction}
                  onChange={setDirection}
                  items={[
                    { value: 'all', label: '全部' },
                    { value: 'in', label: '收到' },
                    { value: 'out', label: '转出' },
                  ]}
                />
              </div>
              <div
                class="find-field"
                style={{ width: 'min(280px, 100%)', borderRadius: '9999px' }}
              >
                <Search size={14} class="subtle" aria-hidden="true" />
                <input
                  type="text"
                  value={transferQ}
                  onInput={(e) => setTransferQ(e.currentTarget.value)}
                  placeholder="搜索转出人、接收方、会话、备注、金额…"
                  aria-label="筛选转账记录"
                />
                {transferQ && (
                  <button
                    type="button"
                    class="icon-btn"
                    style={{ width: '22px', height: '22px' }}
                    aria-label="清空"
                    onClick={() => setTransferQ('')}
                  >
                    <X size={13} aria-hidden="true" />
                  </button>
                )}
              </div>
            </div>

            <div class="stat-grid" style={{ maxWidth: '520px' }}>
              <div class="stat-card">
                <div class="stat-k">收到（{transferData?.summary?.in_count || 0} 笔）</div>
                <div class="stat-v jade">
                  {(() => {
                    const bc = transferData?.summary?.by_currency;
                    const parts = bc
                      ? Object.entries(bc)
                          .filter(([, v]) => v.in_sum_cents > 0)
                          .map(([cur, v]) => fmtMinorMoney(v.in_sum_cents, 2, cur))
                      : [];
                    return parts.length
                      ? parts.join(' + ')
                      : fmtMinorMoney(transferData?.summary?.in_sum_cents || 0, 2, 'CNY');
                  })()}
                </div>
              </div>
              <div class="stat-card">
                <div class="stat-k">转出（{transferData?.summary?.out_count || 0} 笔）</div>
                <div class="stat-v">
                  {(() => {
                    const bc = transferData?.summary?.by_currency;
                    const parts = bc
                      ? Object.entries(bc)
                          .filter(([, v]) => v.out_sum_cents > 0)
                          .map(([cur, v]) => fmtMinorMoney(v.out_sum_cents, 2, cur))
                      : [];
                    return parts.length
                      ? parts.join(' + ')
                      : fmtMinorMoney(transferData?.summary?.out_sum_cents || 0, 2, 'CNY');
                  })()}
                </div>
              </div>
            </div>

            {!transferData?.items?.length ? (
              <div class="card">
                <EmptyState icon={ArrowLeftRight} text="暂无转账记录" />
              </div>
            ) : (
              <>
                <div class="data-table-wrap">
                  <table class="data-table">
                    <thead>
                      <tr>
                        <th>时间</th>
                        <th>会话</th>
                        <th>转出 → 接收</th>
                        <th>备注</th>
                        <th>状态</th>
                        <th class="num">金额</th>
                      </tr>
                    </thead>
                    <tbody>
                      {transferData.items.map((t) => {
                        const payerText = t.payer_is_self ? '我' : t.payer_name;
                        const receiverText = t.receiver_is_self ? '我' : t.receiver_name;
                        const hasFlow = Boolean(payerText || receiverText);
                        const amtColor =
                          t.direction === 'in'
                            ? 'var(--jade)'
                            : t.direction === 'out'
                              ? 'var(--ink)'
                              : 'var(--subtle)';
                        const amtPrefix =
                          t.direction === 'in' ? '+' : t.direction === 'out' ? '-' : '';
                        return (
                          <tr key={t.transfer_id}>
                            <td class="mono subtle">{fmtShortDate(t.begin_ts)}</td>
                            <td>
                              {t.room_id ? (
                                <a
                                  href={`/chat/${encodeURIComponent(t.room_id)}${t.message_id ? `?around=${t.message_id}` : ''}`}
                                  onClick={(e) => {
                                    e.preventDefault();
                                    if (t.room_id) {
                                      navigate(
                                        `/chat/${encodeURIComponent(t.room_id)}${
                                          t.message_id ? `?around=${t.message_id}` : ''
                                        }`
                                      );
                                    }
                                  }}
                                >
                                  {t.room_title || t.room_id}
                                </a>
                              ) : (
                                '—'
                              )}
                            </td>
                            <td style={{ whiteSpace: 'nowrap' }}>
                              {hasFlow ? (
                                <>
                                  <span
                                    style={
                                      t.payer_is_self
                                        ? { fontWeight: 600, color: 'var(--jade)' }
                                        : undefined
                                    }
                                  >
                                    {payerText || '—'}
                                  </span>
                                  <span
                                    class="subtle"
                                    style={{ margin: '0 6px' }}
                                    aria-hidden="true"
                                  >
                                    →
                                  </span>
                                  <span
                                    style={
                                      t.receiver_is_self
                                        ? { fontWeight: 600, color: 'var(--jade)' }
                                        : undefined
                                    }
                                  >
                                    {receiverText || '—'}
                                  </span>
                                </>
                              ) : (
                                t.counterpart_name || '—'
                              )}
                            </td>
                            <td class="muted">{t.memo || '—'}</td>
                            <td>
                              <span
                                class={`chip ${
                                  t.status_text === '已收款'
                                    ? 'jade'
                                    : t.status_text === '待收款'
                                      ? 'warn'
                                      : ''
                                }`}
                              >
                                {t.status_text || '已记录'}
                              </span>
                            </td>
                            <td
                              class="num"
                              style={{
                                color: amtColor,
                                fontWeight: 550,
                              }}
                            >
                              {amtPrefix}
                              {t.amount || '—'}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
                <InfiniteScrollFooter
                  hasMore={Boolean(transferData.next_cursor)}
                  loading={loadingMoreTr}
                  error={transferError}
                  cursor={transferData.next_cursor}
                  onLoadMore={() => void loadMoreTransfers()}
                  endText={`已加载全部 ${(transferData.total ?? transferData.items.length).toLocaleString('en-US')} 笔`}
                />
              </>
            )}
          </>
        ) : (
          <>
            <div
              style={{
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '12px',
                marginBottom: '18px',
              }}
            >
              <div style={{ width: '280px' }}>
                <SegmentedControl
                  ariaLabel="红包方向"
                  value={direction}
                  onChange={setDirection}
                  items={[
                    { value: 'all', label: '全部' },
                    { value: 'in', label: '收到' },
                    { value: 'out', label: '我发出' },
                  ]}
                />
              </div>
              <div
                class="find-field"
                style={{ width: 'min(280px, 100%)', borderRadius: '9999px' }}
              >
                <Search size={14} class="subtle" aria-hidden="true" />
                <input
                  type="text"
                  value={transferQ}
                  onInput={(e) => setTransferQ(e.currentTarget.value)}
                  placeholder="搜索会话、发送人、祝福语…"
                  aria-label="筛选红包记录"
                />
                {transferQ && (
                  <button
                    type="button"
                    class="icon-btn"
                    style={{ width: '22px', height: '22px' }}
                    aria-label="清空"
                    onClick={() => setTransferQ('')}
                  >
                    <X size={13} aria-hidden="true" />
                  </button>
                )}
              </div>
            </div>

            <div class="stat-grid" style={{ maxWidth: '520px' }}>
              <div class="stat-card">
                <div class="stat-k">收到红包</div>
                <div class="stat-v jade">{transferData?.summary?.in_count || 0} 个</div>
              </div>
              <div class="stat-card">
                <div class="stat-k">我发出红包</div>
                <div class="stat-v">{transferData?.summary?.out_count || 0} 个</div>
              </div>
            </div>

            {!transferData?.items?.length ? (
              <div class="card">
                <EmptyState icon={Gift} text="暂无红包记录" />
              </div>
            ) : (
              <>
                <div class="card-grid-3">
                  {transferData.items.map((rp) => (
                    <SheenCard
                      key={rp.transfer_id}
                      className="card"
                      style={{
                        padding: 0,
                        border: 0,
                        textAlign: 'left',
                        cursor: rp.room_id ? 'pointer' : 'default',
                        display: 'flex',
                        flexDirection: 'column',
                      }}
                      onClick={() => {
                        if (rp.room_id) {
                          navigate(
                            `/chat/${encodeURIComponent(rp.room_id)}${
                              rp.message_id ? `?around=${rp.message_id}` : ''
                            }`
                          );
                        }
                      }}
                    >
                      <div
                        class="redpacket-card"
                        style={{
                          padding: '18px',
                          borderRadius: '18px 18px 0 0',
                          display: 'flex',
                          flexDirection: 'column',
                          justifyContent: 'space-between',
                          gap: '8px',
                          flex: 1,
                        }}
                      >
                        <div
                          style={{
                            display: 'flex',
                            justifyContent: 'space-between',
                            alignItems: 'center',
                          }}
                        >
                          <Gift size={18} aria-hidden="true" />
                          <div style={{ display: 'inline-flex', gap: '6px', alignItems: 'center' }}>
                            {rp.is_group_split && (
                              <span
                                style={{
                                  fontSize: '11px',
                                  padding: '2px 8px',
                                  borderRadius: '6px',
                                  background: 'rgba(255,255,255,.22)',
                                }}
                              >
                                群收款
                              </span>
                            )}
                            {rp.is_mine && (
                              <span
                                style={{
                                  fontSize: '11px',
                                  padding: '2px 8px',
                                  borderRadius: '6px',
                                  background: 'rgba(255,255,255,.18)',
                                }}
                              >
                                我发出
                              </span>
                            )}
                          </div>
                        </div>
                        <div style={{ fontSize: 'var(--fs-h2)', fontWeight: 600 }}>
                          {rp.memo || (rp.is_group_split ? '群收款' : '恭喜发财，大吉大利')}
                        </div>
                      </div>
                      <div
                        style={{
                          padding: '12px 16px',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'space-between',
                          gap: '8px',
                          fontSize: 'var(--fs-meta)',
                        }}
                      >
                        <div style={{ minWidth: 0 }}>
                          <div class="truncate" style={{ fontWeight: 500, color: 'var(--ink)' }}>
                            {rp.room_title || rp.counterpart_name || '会话'}
                          </div>
                          <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                            {fmtShortDate(rp.begin_ts)}
                          </div>
                        </div>
                        <span class={`chip ${rp.is_group_split ? 'warn' : 'vermilion'}`}>
                          {rp.status_text || (rp.is_group_split ? '群收款' : '红包')}
                        </span>
                      </div>
                    </SheenCard>
                  ))}
                </div>
                <InfiniteScrollFooter
                  hasMore={Boolean(transferData.next_cursor)}
                  loading={loadingMoreTr}
                  error={transferError}
                  cursor={transferData.next_cursor}
                  onLoadMore={() => void loadMoreTransfers()}
                  endText={`已加载全部 ${(transferData.total ?? transferData.items.length).toLocaleString('en-US')} 条`}
                />
              </>
            )}
          </>
        )}
      </div>
    </div>
  );
}
