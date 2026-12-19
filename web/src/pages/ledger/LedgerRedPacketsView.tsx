import { useEffect, useState } from 'preact/hooks';
import { Gift, Search, X } from 'lucide-preact';
import { apiJson, fmtShortDate, navigate } from '../../lib/api';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type { DateRangeValue, TransfersResponse, WebTransferRow } from '../../lib/ui-types';
import {
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  SheenCard,
} from '../../components/Motion';

export function LedgerRedPacketsView({ dateRange }: { dateRange: DateRangeValue }) {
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
  const baseUrl = `/api/transfers?kind=red_envelope${dirQ}${afterQ}${beforeQ}${qParam}&limit=120`;

  const redPacketsQuery = useInfiniteQuery<TransfersResponse, WebTransferRow>({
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

  if (redPacketsQuery.loading) {
    return <LoadingState />;
  }

  const items = redPacketsQuery.items;
  const pageMeta = redPacketsQuery.lastPage ?? redPacketsQuery.firstPage;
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
          <div class="stat-v jade">{summary?.in_count || 0} 个</div>
        </div>
        <div class="stat-card">
          <div class="stat-k">我发出红包</div>
          <div class="stat-v">{summary?.out_count || 0} 个</div>
        </div>
      </div>

      {!items.length ? (
        <div class="card">
          <EmptyState icon={Gift} text="暂无红包记录" />
        </div>
      ) : (
        <>
          <div class="card-grid-3">
            {items.map((rp) => (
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
                  {(() => {
                    const stText =
                      !rp.status_text || rp.status_text === '红包'
                        ? rp.is_group_split
                          ? '群收款'
                          : '待领取'
                        : rp.status_text;
                    const chipTone = rp.is_group_split
                      ? 'warn'
                      : stText === '已过期'
                        ? ''
                        : stText === '已领取' || stText === '已领完'
                          ? 'jade'
                          : 'vermilion';
                    return <span class={`chip ${chipTone}`}>{stText}</span>;
                  })()}
                </div>
              </SheenCard>
            ))}
          </div>
          <InfiniteScrollFooter
            hasMore={redPacketsQuery.hasMore}
            loading={redPacketsQuery.loadingMore}
            error={Boolean(redPacketsQuery.moreError)}
            cursor={redPacketsQuery.nextCursor}
            onLoadMore={() => void redPacketsQuery.loadMore()}
            endText={`已加载全部 ${(pageMeta?.total ?? items.length).toLocaleString('en-US')} 条`}
          />
        </>
      )}
    </>
  );
}
