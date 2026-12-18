import { Gift } from 'lucide-preact';
import { navigate } from '../../lib/api';
import type { WebMessageRow } from '../../lib/ui-types';
import { SheenCard } from '../Motion';

export function TransferCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const amount = (rich?.kind === 'transfer' && rich.amount) || m.text || '转账';
  const memo = (rich?.kind === 'transfer' && rich.memo) || '';
  const info = m.transfer_info;
  const dir = info?.direction || (m.outgoing ? 'out' : 'in');
  const statusText = info?.status_text || m.transfer_status;
  const payerLabel = info ? (info.payer_is_self ? '我' : info.payer_name) : null;
  const receiverLabel = info ? (info.receiver_is_self ? '我' : info.receiver_name) : null;
  const isReceipt = info?.pay_subtype === '3';
  const isRefund = info?.pay_subtype === '4';
  const isOther = dir === 'other';

  let targetLine = '';
  if (isReceipt) {
    if (isOther && receiverLabel) targetLine = `${receiverLabel} 已收款`;
    else if (payerLabel) targetLine = `来自 ${payerLabel}`;
  } else if (isRefund) {
    if (payerLabel) targetLine = `已退还给 ${payerLabel}`;
  } else if (receiverLabel) {
    targetLine = `转给 ${receiverLabel}`;
  }
  const subline =
    targetLine && memo ? `${targetLine} · ${memo}` : targetLine || memo || '微信转账';

  const roleText = dir === 'out' ? '转出' : dir === 'in' ? '收到' : '群内转账';
  const statusCls = statusText === '已收款' ? 'jade' : statusText === '待收款' ? 'warn' : '';
  const hasFlowPair = Boolean(payerLabel && receiverLabel);

  return (
    <SheenCard
      as={isOther ? 'div' : 'button'}
      className={`rm-transfer ${isOther ? 'rm-transfer-other' : ''}`}
      onClick={isOther ? undefined : () => navigate('/ledger/transfers')}
    >
      <div class="rm-transfer-top">
        <span class="rm-transfer-orb">¥</span>
        <div style={{ flex: 1, minWidth: 0 }}>
          <div
            class="mono"
            style={{
              fontSize: '20px',
              fontWeight: 600,
              color: isOther ? 'var(--subtle)' : 'var(--ink)',
            }}
          >
            {amount}
          </div>
          <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
            {subline}
          </div>
        </div>
        {statusText && <span class={`chip ${statusCls}`}>{statusText}</span>}
      </div>
      <div class="rm-transfer-flow">
        <span>微信转账 · {roleText}</span>
        {hasFlowPair ? (
          <span class="rm-transfer-parties truncate">
            {payerLabel} → {receiverLabel}
          </span>
        ) : (
          <span class="rm-flow-dots" aria-hidden="true">
            <i />
            <i />
            <i />
          </span>
        )}
      </div>
    </SheenCard>
  );
}

export function RedPacketCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const isGroupSplit = rich?.kind === 'red_packet' ? rich.is_group_split : false;
  const wish =
    (rich?.kind === 'red_packet' && rich.wish) ||
    (isGroupSplit ? '群收款' : '恭喜发财，大吉大利');
  const cardLabel = isGroupSplit ? '群收款' : '微信红包';
  return (
    <SheenCard className="rm-redpacket" onClick={() => navigate('/ledger/red-packets')}>
      <div class="rm-redpacket-body">
        <span class="rm-redpacket-seal">
          <Gift size={19} aria-hidden="true" />
        </span>
        <div style={{ flex: 1, minWidth: 0 }}>
          <div style={{ fontSize: 'var(--fs-h2)', fontWeight: 600 }}>{wish}</div>
          <div style={{ fontSize: 'var(--fs-meta)', opacity: 0.82, marginTop: '2px' }}>
            {m.transfer_status || cardLabel}
          </div>
        </div>
      </div>
      <div class="rm-redpacket-foot">
        <span>{cardLabel}</span>
        <span>{m.outgoing ? '我发出' : '查看详情 ↗'}</span>
      </div>
    </SheenCard>
  );
}
