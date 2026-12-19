import { ExternalLink } from 'lucide-preact';
import { fmtFullDateTime, fmtShortDate, navigate } from '../../lib/api';
import type { ContextDrawerState, SameImageDrawerState } from '../../lib/ui-types';
import { EmptyState, HighlightText, LoadingState } from '../../components/Motion';
import { Drawer } from '../../components/Overlays';

export interface SearchDrawersProps {
  urlQ: string;
  ctxDrawer: ContextDrawerState | null;
  sameImgDrawer: SameImageDrawerState | null;
  onCloseCtx: () => void;
  onCloseSameImg: () => void;
}

export function SearchDrawers({
  urlQ,
  ctxDrawer,
  sameImgDrawer,
  onCloseCtx,
  onCloseSameImg,
}: SearchDrawersProps) {
  return (
    <>
      {ctxDrawer && (
        <Drawer
          title={ctxDrawer.hit.room_title}
          subtitle={fmtFullDateTime(ctxDrawer.hit.sent_ts)}
          onClose={onCloseCtx}
          footer={
            <button
              type="button"
              class="btn btn-primary press"
              onClick={() => {
                const h = ctxDrawer.hit;
                onCloseCtx();
                navigate(`/chat/${encodeURIComponent(h.room_id)}?around=${h.id}`);
              }}
            >
              <ExternalLink size={14} aria-hidden="true" />
              在聊天中打开
            </button>
          }
        >
          {!ctxDrawer.rows ? (
            <LoadingState />
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
              {ctxDrawer.rows.map((m) => {
                const isTarget = m.id === ctxDrawer.hit.id;
                return (
                  <div
                    key={m.id}
                    class={isTarget ? 'flash' : ''}
                    style={{
                      padding: '10px 12px',
                      borderRadius: '12px',
                      background: isTarget ? 'var(--jade-tint)' : 'var(--paper)',
                    }}
                  >
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        marginBottom: '3px',
                      }}
                    >
                      <strong style={{ fontSize: 'var(--fs-meta)' }}>
                        {m.outgoing ? '我' : m.sender_name}
                      </strong>
                      <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                        {fmtShortDate(m.sent_ts)}
                      </span>
                    </div>
                    <div class="msg-text" style={{ fontSize: 'var(--fs-small)' }}>
                      {isTarget ? (
                        <HighlightText text={m.text} query={urlQ} />
                      ) : (
                        m.text || '[媒体消息]'
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </Drawer>
      )}

      {sameImgDrawer && (
        <Drawer
          title="相同图片出现位置"
          subtitle={`SHA-256 ${sameImgDrawer.sha256.slice(0, 12)}…`}
          onClose={onCloseSameImg}
        >
          {!sameImgDrawer.refs ? (
            <LoadingState />
          ) : sameImgDrawer.refs.length === 0 ? (
            <EmptyState text="暂无记录" />
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
              {sameImgDrawer.refs.map((r, i) => (
                <button
                  key={i}
                  type="button"
                  class="room-item"
                  style={{ background: 'var(--paper)' }}
                  onClick={() => {
                    onCloseSameImg();
                    if (r.kind === 'message' && r.room_id) {
                      navigate(`/chat/${encodeURIComponent(r.room_id)}?around=${r.id}`);
                    } else if (r.kind === 'moment' && r.id) {
                      navigate(`/moments?around=${r.id}`);
                    } else {
                      navigate('/moments');
                    }
                  }}
                >
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div style={{ fontWeight: 550 }}>{r.room_title || '朋友圈'}</div>
                    <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                      {r.sender_name} · {fmtFullDateTime(r.ts)}
                    </div>
                  </div>
                  <span class={`chip ${r.role === 'original' ? 'jade' : ''}`}>
                    {r.role === 'original' ? '原图' : r.role === 'moment' ? '朋友圈' : '转发'}
                  </span>
                </button>
              ))}
            </div>
          )}
        </Drawer>
      )}
    </>
  );
}
