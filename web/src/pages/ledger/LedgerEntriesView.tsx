import { AlertCircle, CheckCircle2, FileSpreadsheet, Receipt } from 'lucide-preact';
import {
  apiJson,
  currencySymbol,
  fmtFullDateTime,
  fmtMinorMoney,
  fmtShortDate,
  qs,
} from '../../lib/api';
import { useQuery } from '../../lib/query';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type {
  DateRangeValue,
  LedgerEntriesResponse,
  LedgerEntry,
  LedgerIssuesResponse,
  LedgerStatementRow,
  LedgerSummaryResponse,
} from '../../lib/ui-types';
import {
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../../components/Motion';
import { PillCombobox } from './LedgerControls';

function fmtTxKind(kind: string): string {
  const map: Record<string, string> = {
    expense: '支出',
    income: '收入',
    refund: '退款',
    transfer: '转账',
    neutral: '中性',
  };
  return map[kind?.toLowerCase()] || kind || '未分类';
}

function fmtEntryAmount(it: LedgerEntry, fallbackCurrency: string): string {
  const cur = it.amount?.currency || fallbackCurrency;
  return `${currencySymbol(cur)}${it.amount_formatted}`;
}

export interface LedgerEntriesViewProps {
  month: string;
  activeMonth: string;
  currency: string;
  dateRange: DateRangeValue;
  summary: LedgerSummaryResponse | null;
  onChangeMonth: (month: string) => void;
  onChangeCurrency: (currency: string) => void;
}

export function LedgerEntriesView({
  month,
  activeMonth,
  currency,
  dateRange,
  summary,
  onChangeMonth,
  onChangeCurrency,
}: LedgerEntriesViewProps) {
  const entriesBaseParams = {
    limit: 100,
    currency,
    month: activeMonth,
    after: dateRange.after,
    before: dateRange.before,
  };
  const entriesUrl = `/api/ledger/entries${qs(entriesBaseParams)}`;

  const entriesQuery = useInfiniteQuery<LedgerEntriesResponse, LedgerEntry>({
    key: entriesUrl,
    fetchPage: (cursor, signal) =>
      apiJson<LedgerEntriesResponse>(
        cursor == null
          ? entriesUrl
          : `/api/ledger/entries${qs({ ...entriesBaseParams, cursor })}`,
        { signal }
      ),
    getItems: (page) => page.items || [],
    getNextCursor: (page) => page.next_cursor || null,
    getItemKey: (x) =>
      String(x.id ?? `${x.occurred_at}:${x.amount_formatted}:${x.counterparty || ''}`),
    staleTimeMs: 30_000,
  });

  // Only queried while mounted on the `entries` subroute so opening transfers/red-packets
  // from chat never triggers full ledger reconciliation.
  const issuesQuery = useQuery<LedgerIssuesResponse>(
    '/api/ledger/issues',
    (signal) => apiJson<LedgerIssuesResponse>('/api/ledger/issues', { signal }),
    { staleTimeMs: 60_000, enabled: true }
  );
  const statementsQuery = useQuery<LedgerStatementRow[]>(
    '/api/ledger/statements',
    (signal) => apiJson<LedgerStatementRow[]>('/api/ledger/statements', { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: true }
  );

  if (entriesQuery.loading) {
    return <LoadingState />;
  }

  const entries = entriesQuery.items;
  const issues = issuesQuery.data ?? null;
  const statements = statementsQuery.data ?? [];

  const hasDateRange = Boolean(dateRange.after || dateRange.before);
  const totalIssueCount =
    (issues?.issues?.length || 0) +
    (issues?.pending_refunds?.length || 0) +
    (issues?.match_candidates?.length || 0) +
    (issues?.parse_issues?.length || 0);

  return (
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
            value={hasDateRange ? '__custom__' : month}
            onChange={(next) => {
              if (next !== '__custom__') onChangeMonth(next);
            }}
            options={[
              ...(hasDateRange ? [{ value: '__custom__', label: '按日期范围筛选' }] : []),
              { value: 'all', label: '全部月份' },
              ...(summary?.months || []).map((m) => ({ value: m, label: m })),
            ]}
          />
          {(summary?.currencies || ['CNY']).length > 1 && (
            <SegmentedControl
              ariaLabel="币种"
              value={currency}
              onChange={onChangeCurrency}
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

      <div class="ledger-msg-grid">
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
              <div class="data-table-wrap ledger-desktop-table">
                <table class="data-table">
                  <thead>
                    <tr>
                      <th>时间</th>
                      <th>对方</th>
                      <th>类型 / 分类</th>
                      <th style={{ whiteSpace: 'nowrap' }}>来源</th>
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
                          ? 'var(--sys-green)'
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
                            <span class="chip">{it.category || fmtTxKind(it.tx_kind)}</span>
                          </td>
                          <td class="subtle" style={{ whiteSpace: 'nowrap' }}>
                            {it.source === 'statement' ? '账单文件' : '微信'}
                          </td>
                          <td
                            class="num"
                            style={{
                              color: amtColor,
                              fontWeight: 550,
                              whiteSpace: 'nowrap',
                            }}
                          >
                            {sign}
                            {fmtEntryAmount(it, currency)}
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>

              <div class="ledger-mobile-list">
                {entries.map((it) => {
                  const dir =
                    it.direction ||
                    (it.tx_kind === 'income' || it.tx_kind === 'refund' ? 'inflow' : 'outflow');
                  const sign = dir === 'inflow' ? '+' : dir === 'outflow' ? '-' : '';
                  const amtColor =
                    dir === 'inflow'
                      ? 'var(--sys-green)'
                      : dir === 'neutral'
                        ? 'var(--subtle)'
                        : 'var(--ink)';
                  return (
                    <div key={`m-${String(it.id)}`} class="ledger-mobile-card">
                      <div class="ledger-mobile-top">
                        <strong class="truncate">{it.counterparty || '—'}</strong>
                        <span class="mono" style={{ color: amtColor, fontWeight: 600, flexShrink: 0 }}>
                          {sign}
                          {fmtEntryAmount(it, currency)}
                        </span>
                      </div>
                      <div class="ledger-mobile-meta">
                        <span class="chip">{it.category || fmtTxKind(it.tx_kind)}</span>
                        <span class="subtle">{it.source === 'statement' ? '账单文件' : '微信'}</span>
                        <span class="mono subtle" style={{ marginLeft: 'auto' }}>
                          {fmtShortDate(it.occurred_at)}
                        </span>
                      </div>
                    </div>
                  );
                })}
              </div>
              <InfiniteScrollFooter
                hasMore={entriesQuery.hasMore}
                loading={entriesQuery.loadingMore}
                error={Boolean(entriesQuery.moreError)}
                cursor={entriesQuery.nextCursor}
                onLoadMore={() => void entriesQuery.loadMore()}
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
                      background: 'var(--card-inset)',
                    }}
                  >
                    待匹配退款 · <span class="mono">{pr.refund_settlement_id?.slice(0, 12)}</span>
                  </div>
                ))}
                {(issues?.match_candidates || []).slice(0, 5).map((mc, idx) => (
                  <div
                    key={`mc-${idx}`}
                    style={{
                      padding: '8px 10px',
                      borderRadius: '10px',
                      background: 'var(--card-inset)',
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
                        background: 'var(--card-inset)',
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
  );
}
