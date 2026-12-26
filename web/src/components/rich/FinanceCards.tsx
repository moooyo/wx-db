import { navigate } from '../../lib/api';
import type { WebMessageRow } from '../../lib/ui-types';

export function TransferCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const amount = (rich?.kind === 'transfer' && rich.amount) || m.text || '转账';
  const memo = (rich?.kind === 'transfer' && rich.memo) || '';
  const info = m.transfer_info;
  const dir = info?.direction || (m.outgoing ? 'out' : 'in');
  const statusText = info?.status_text || m.transfer_status || '';
  const isOther = dir === 'other';
  const kindLabel = dir === 'in' ? '收到转账' : dir === 'out' ? '转出' : '群内转账';
  const statusCls = statusText === '待收款' ? 'chip warn' : 'chip';

  const body = (
    <>
      <span class="rm-transfer-top">
        <span class="rm-transfer-orb">¥</span>
        <span class="grow">
          <b class="mny" style={isOther ? { color: 'var(--subtle)' } : undefined}>
            {amount}
          </b>
          <span class="meta truncate" style={{ display: 'block' }}>
            {memo || '微信转账'}
          </span>
        </span>
      </span>
      <span class="rm-transfer-flow">
        <span>{kindLabel}</span>
        {statusText && <span class={statusCls}>{statusText}</span>}
      </span>
    </>
  );

  if (isOther) {
    return <div class="rm-transfer rm-transfer-other">{body}</div>;
  }
  return (
    <button type="button" class="rm-transfer" onClick={() => navigate('/ledger/transfers')}>
      {body}
    </button>
  );
}

export function RedPacketCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const isGroupSplit = rich?.kind === 'red_packet' ? rich.is_group_split : false;
  const wish =
    (rich?.kind === 'red_packet' && rich.wish) ||
    (isGroupSplit ? '群收款' : '恭喜发财，大吉大利');

  if (isGroupSplit) {
    const rawStatus = m.transfer_info?.status_text || m.transfer_status || '';
    const statusText =
      rawStatus && rawStatus !== '群收款' && rawStatus !== '红包'
        ? rawStatus
        : m.outgoing
          ? '已发起'
          : '查看';
    const statusCls = statusText === '待收款' ? 'chip warn' : 'chip';
    return (
      <button type="button" class="rm-transfer" onClick={() => navigate('/ledger/transfers')}>
        <span class="rm-transfer-top">
          <span class="rm-transfer-orb">¥</span>
          <span class="grow">
            <b class="mny g truncate" style={{ display: 'block' }}>
              {wish}
            </b>
            <span class="meta truncate" style={{ display: 'block' }}>
              {wish !== '群收款' ? '群收款' : '微信群收款'}
            </span>
          </span>
        </span>
        <span class="rm-transfer-flow">
          <span>群收款</span>
          {statusText && <span class={statusCls}>{statusText}</span>}
        </span>
      </button>
    );
  }

  const footStatus =
    !m.transfer_status || m.transfer_status === '红包'
      ? m.outgoing
        ? '已发出'
        : '查看'
      : m.transfer_status;

  return (
    <button type="button" class="rm-redpacket" onClick={() => navigate('/ledger/red-packets')}>
      <span class="rm-redpacket-body">
        <span class="rm-redpacket-seal" aria-hidden="true">
          <svg
            width="18"
            height="18"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.8"
            stroke-linecap="round"
            stroke-linejoin="round"
          >
            <path d="M7.5 3.5h9a1 1 0 0 1 1 1v15a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1v-15a1 1 0 0 1 1-1Z" />
            <path d="M6.5 8c1.5 1.3 2.8 2 3.6 2.3M17.5 8c-1.5 1.3-2.8 2-3.6 2.3" />
            <circle cx="12" cy="11" r="2" />
          </svg>
        </span>
        <b class="t2" style={{ fontWeight: 600, fontSize: '15px', lineHeight: 1.4, flex: 1 }}>
          {wish}
        </b>
      </span>
      <span class="rm-redpacket-foot">
        <span>微信红包</span>
        <span>{footStatus}</span>
      </span>
    </button>
  );
}
