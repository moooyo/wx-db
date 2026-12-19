import { useEffect, useState } from 'preact/hooks';
import { ArrowLeftRight, Search, X } from 'lucide-preact';
import { apiJson, fmtMinorMoney, fmtShortDate, navigate } from '../../lib/api';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type { DateRangeValue, TransfersResponse, WebTransferRow } from '../../lib/ui-types';
import {
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../../components/Motion';

export function LedgerTransfersView({ dateRange }: { dateRange: DateRangeValue }) {
  const [direction, setDirection] = useState<'all' | 'in' | 'out'>('all');
  const [transferQ, setTransferQ] = useState('');
  const [debouncedQ, setDebouncedQ] = useState('');

  useEffect(() => {
    const t = setTimeout(() => setDebouncedQ(transferQ.trim()), 180);
    return () => clearTimeout(t);
  }, [transferQ]);

  const dirQ = direction === 'all' ? '' : `&direction=${direction}`;
  const afterQ = dateRange.after ? `&after=${dateRange.after}` : '';
  const beforeQ = dateRange.before ? `&before=${dateRange.before}` : '';
  const qParam = debouncedQ ? `&q=${encodeURIComponent(debouncedQ)}` : '';
  const baseUrl = `/api/transfers?kind=transfer${dirQ}${afterQ}${beforeQ}${qParam}&limit=120`;

  const transfersQuery = useInfiniteQuery<TransfersResponse, WebTransferRow>({
    key: baseUrl,
    fetchPage: (cursor, signal) =>
      apiJson<TransfersResponse>(
        cursor == null ? baseUrl : `${baseUrl}&cursor=${encodeURIComponent(cursor)}`,
        { signal }
      ),
    getItems: (page) => page.items || [],
    getNextCursor: (page) => page.next_cursor || null,
    getItemKey: (x) => x.transfer_id || `${x.room_id}:${x.begin_ts}:${x.amount}`,
    staleTimeMs: 30_000,
  });

  if (transfersQuery.loading) {
    return <LoadingState />;
  }

  const items = transfersQuery.items;
  const pageMeta = transfersQuery.lastPage ?? transfersQuery.firstPage;
  const summary = pageMeta?.summary;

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
          style={{ width: 'min(300px, 100%)', borderRadius: '9999px' }}
        >
          <Search size={14} class="subtle" aria-hidden="true" />
          <input
            type="text"
            value={transferQ}
            onInput={(e) => setTransferQ(e.currentTarget.value)}
            placeholder="搜索对方、会话、备注或金额…"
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

      {(() => {
        const settledInCount = items.filter(
          (t) => t.direction === 'in' && t.status_text === '已收款'
        ).length;
        const unsettledInCount = items.filter(
          (t) =>
            t.direction === 'in' &&
            (t.status_text === '待收款' || t.status_text === '已退还' || t.status_text === '已过期')
        ).length;
        const unsettledOutCount = items.filter(
          (t) =>
            t.direction === 'out' &&
            (t.status_text === '待收款' || t.status_text === '已退还' || t.status_text === '已过期')
        ).length;
        return (
          <div class="stat-grid" style={{ maxWidth: '560px' }}>
            <div class="stat-card">
              <div class="stat-k">
                收到（{summary?.in_count || 0} 笔
                {unsettledInCount > 0 ? ` · 实收 ${settledInCount} 笔` : ''}）
              </div>
              <div class="stat-v jade">
                {(() => {
                  const bc = summary?.by_currency;
                  const parts = bc
                    ? Object.entries(bc)
                        .filter(([, v]) => v.in_sum_cents > 0)
                        .map(([cur, v]) => fmtMinorMoney(v.in_sum_cents, 2, cur))
                    : [];
                  return parts.length
                    ? parts.join(' + ')
                    : fmtMinorMoney(summary?.in_sum_cents || 0, 2, 'CNY');
                })()}
              </div>
              {unsettledInCount > 0 && (
                <div class="stat-sub">含 {unsettledInCount} 笔待收款 / 已退还记录</div>
              )}
            </div>
            <div class="stat-card">
              <div class="stat-k">转出（{summary?.out_count || 0} 笔）</div>
              <div class="stat-v">
                {(() => {
                  const bc = summary?.by_currency;
                  const parts = bc
                    ? Object.entries(bc)
                        .filter(([, v]) => v.out_sum_cents > 0)
                        .map(([cur, v]) => fmtMinorMoney(v.out_sum_cents, 2, cur))
                    : [];
                  return parts.length
                    ? parts.join(' + ')
                    : fmtMinorMoney(summary?.out_sum_cents || 0, 2, 'CNY');
                })()}
              </div>
              {unsettledOutCount > 0 && (
                <div class="stat-sub">含 {unsettledOutCount} 笔待收款 / 已退还记录</div>
              )}
            </div>
          </div>
        );
      })()}

      {!items.length ? (
        <div class="card">
          <EmptyState icon={ArrowLeftRight} text="暂无转账记录" />
        </div>
      ) : (
        <>
          <div class="data-table-wrap ledger-desktop-table">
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
                {items.map((t) => {
                  const payerText = t.payer_is_self ? '我' : t.payer_name;
                  const receiverText = t.receiver_is_self ? '我' : t.receiver_name;
                  const hasFlow = Boolean(payerText || receiverText);
                  const isVoid = t.status_text === '已退还' || t.status_text === '已过期';
                  const isPending = t.status_text === '待收款';
                  const amtColor = isVoid
                    ? 'var(--subtle)'
                    : isPending
                      ? 'var(--warn-ink)'
                      : t.direction === 'in'
                        ? 'var(--sys-green)'
                        : t.direction === 'out'
                          ? 'var(--ink)'
                          : 'var(--subtle)';
                  const amtPrefix = isVoid
                    ? ''
                    : t.direction === 'in'
                      ? '+'
                      : t.direction === 'out'
                        ? '-'
                        : '';
                  return (
                    <tr key={t.transfer_id}>
                      <td class="mono subtle" style={{ whiteSpace: 'nowrap' }}>
                        {fmtShortDate(t.begin_ts)}
                      </td>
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
                                  ? { fontWeight: 600, color: 'var(--jade-ink)' }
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
                                  ? { fontWeight: 600, color: 'var(--jade-ink)' }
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
                          whiteSpace: 'nowrap',
                          textDecoration: isVoid ? 'line-through' : undefined,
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

          <div class="ledger-mobile-list">
            {items.map((t) => {
              const payerText = t.payer_is_self ? '我' : t.payer_name;
              const receiverText = t.receiver_is_self ? '我' : t.receiver_name;
              const hasFlow = Boolean(payerText || receiverText);
              const isVoid = t.status_text === '已退还' || t.status_text === '已过期';
              const isPending = t.status_text === '待收款';
              const amtColor = isVoid
                ? 'var(--subtle)'
                : isPending
                  ? 'var(--warn-ink)'
                  : t.direction === 'in'
                    ? 'var(--sys-green)'
                    : t.direction === 'out'
                      ? 'var(--ink)'
                      : 'var(--subtle)';
              const amtPrefix = isVoid
                ? ''
                : t.direction === 'in'
                  ? '+'
                  : t.direction === 'out'
                    ? '-'
                    : '';
              const openChat = () => {
                if (t.room_id) {
                  navigate(
                    `/chat/${encodeURIComponent(t.room_id)}${
                      t.message_id ? `?around=${t.message_id}` : ''
                    }`
                  );
                }
              };
              return (
                <div
                  key={`m-${t.transfer_id}`}
                  class={`ledger-mobile-card ${t.room_id ? 'clickable' : ''}`}
                  onClick={openChat}
                >
                  <div class="ledger-mobile-top">
                    <div class="truncate" style={{ fontWeight: 550, color: 'var(--ink)' }}>
                      {hasFlow
                        ? `${payerText || '—'} → ${receiverText || '—'}`
                        : t.counterpart_name || '—'}
                    </div>
                    <span
                      class="mono"
                      style={{
                        color: amtColor,
                        fontWeight: 600,
                        flexShrink: 0,
                        textDecoration: isVoid ? 'line-through' : undefined,
                      }}
                    >
                      {amtPrefix}
                      {t.amount || '—'}
                    </span>
                  </div>
                  {t.memo && (
                    <div class="muted" style={{ fontSize: 'var(--fs-meta)' }}>
                      {t.memo}
                    </div>
                  )}
                  <div class="ledger-mobile-meta">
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
                    {t.room_id && (
                      <span class="subtle truncate">{t.room_title || t.room_id}</span>
                    )}
                    <span class="mono subtle" style={{ marginLeft: 'auto', flexShrink: 0 }}>
                      {fmtShortDate(t.begin_ts)}
                    </span>
                  </div>
                </div>
              );
            })}
          </div>
          <InfiniteScrollFooter
            hasMore={transfersQuery.hasMore}
            loading={transfersQuery.loadingMore}
            error={Boolean(transfersQuery.moreError)}
            cursor={transfersQuery.nextCursor}
            onLoadMore={() => void transfersQuery.loadMore()}
            endText={`已加载全部 ${(pageMeta?.total ?? items.length).toLocaleString('en-US')} 笔`}
          />
        </>
      )}
    </>
  );
}
