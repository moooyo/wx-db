import { fmtMonthKey, navigate, qs } from '../../lib/api';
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

  const dest = `/ledger/transfers${qs({
    month: fmtMonthKey(m.sent_ts),
    highlight: `msg:${m.id}`,
  })}`;

  return (
    <button
      type="button"
      className="rm rm-transfer"
      disabled={isOther}
      onClick={() => navigate(dest)}
    >
      <span className="row">
        <span className="rm-transfer-orb">¥</span>
        <span className="grow">
          <b className="mny" style={isOther ? { color: 'var(--subtle)' } : undefined}>
            {amount}
          </b>
          <span className="meta truncate">{memo || '微信转账'}</span>
        </span>
      </span>
      <span className="rm-foot">
        <span>{kindLabel}</span>
        {statusText && <span className={statusCls}>{statusText}</span>}
      </span>
    </button>
  );
}

export function RedPacketCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const isGroupSplit = rich?.kind === 'red_packet' ? rich.is_group_split : false;
  const wish =
    (rich?.kind === 'red_packet' && rich.wish) ||
    (isGroupSplit ? '群收款' : '恭喜发财，大吉大利');
  // Backend stores both red packets and group splits (49/2001) as kind="red_envelope",
  // which is served under /ledger/red-packets.
  const dest = `/ledger/red-packets${qs({
    month: fmtMonthKey(m.sent_ts),
    highlight: `msg:${m.id}`,
  })}`;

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
      <button type="button" className="rm rm-transfer" onClick={() => navigate(dest)}>
        <span className="row">
          <span className="rm-transfer-orb">¥</span>
          <span className="grow">
            <b className="mny g truncate">{wish}</b>
            <span className="meta truncate">{wish !== '群收款' ? '群收款' : '微信群收款'}</span>
          </span>
        </span>
        <span className="rm-foot">
          <span>群收款</span>
          {statusText && <span className={statusCls}>{statusText}</span>}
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
    <button type="button" className="rm rm-redpacket" onClick={() => navigate(dest)}>
      <span className="row">
        <span className="rm-redpacket-seal" aria-hidden="true">
          <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M7.5 3.5h9a1 1 0 0 1 1 1v15a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1v-15a1 1 0 0 1 1-1ZM6.5 8c1.5 1.3 2.8 2 3.6 2.3M17.5 8c-1.5 1.3-2.8 2-3.6 2.3M12 9a2 2 0 1 0 0 4 2 2 0 0 0 0-4Z" />
          </svg>
        </span>
        <b className="t2">{wish}</b>
      </span>
      <span className="rm-foot">
        <span>微信红包</span>
        <span>{footStatus}</span>
      </span>
    </button>
  );
}
