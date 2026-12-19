import { ExternalLink } from 'lucide-preact';
import {
  fmtDateKey,
  fmtFullDate,
  fmtFullDateTime,
  fmtTime,
  isGroupRoomId,
  navigate,
} from '../../lib/api';
import type { ContextDrawerState, SameImageDrawerState } from '../../lib/ui-types';
import { Avatar, EmptyState, HighlightText, KindChip, LoadingState } from '../../components/Motion';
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
            <div class="ctx-msg-list">
              {(() => {
                const isGroup = isGroupRoomId(ctxDrawer.hit.room_id);
                let prevDay: string | null = null;
                let lastShownTs: number | null = null;
                return ctxDrawer.rows.map((m) => {
                  const isTarget = m.id === ctxDrawer.hit.id;
                  const dk = fmtDateKey(m.sent_ts);
                  let dividerText: string | null = null;
                  if (dk !== prevDay) {
                    const t = fmtTime(m.sent_ts);
                    dividerText = t ? `${fmtFullDate(m.sent_ts)} ${t}` : fmtFullDate(m.sent_ts);
                    prevDay = dk;
                    lastShownTs = m.sent_ts;
                  } else if (lastShownTs == null || m.sent_ts - lastShownTs >= 300) {
                    dividerText = fmtTime(m.sent_ts) || null;
                    lastShownTs = m.sent_ts;
                  }
                  const isSystem =
                    m.msg_type === 10000 ||
                    m.msg_type === 10002 ||
                    (m.msg_type === 49 && m.sub_type === 62);
                  const showSender = isGroup && !m.outgoing;
                  const showHead = showSender || m.recalled;
                  const bodyText = m.text || '[媒体消息]';
                  return (
                    <div key={m.id}>
                      {dividerText && <div class="time-divider ctx-time-divider">{dividerText}</div>}
                      {isSystem ? (
                        <div class={`msg-row system ${isTarget ? 'ctx-target flash' : ''}`}>
                          {m.text}
                        </div>
                      ) : (
                        <div
                          class={`msg-row ctx-msg-row ${m.outgoing ? 'outgoing' : 'incoming'} ${
                            m.recalled ? 'recalled' : ''
                          } ${isTarget ? 'ctx-target flash' : ''}`}
                        >
                          <Avatar
                            id={m.sender}
                            name={m.sender_name}
                            sha256={m.sender_avatar}
                            size={30}
                          />
                          <div class="msg-body">
                            {showHead && (
                              <div class="msg-head">
                                {showSender && <span class="msg-sender">{m.sender_name}</span>}
                                {m.recalled && <KindChip kind="recalled" />}
                              </div>
                            )}
                            <div
                              class={`msg-text msg-bubble ${m.recalled ? 'rm-recalled-veil' : ''}`}
                            >
                              {isTarget ? (
                                <HighlightText text={bodyText} query={urlQ} />
                              ) : (
                                bodyText
                              )}
                            </div>
                          </div>
                        </div>
                      )}
                    </div>
                  );
                });
              })()}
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
              {sameImgDrawer.refs.map((r, i) => {
                const refTitle =
                  r.kind === 'article'
                    ? r.room_title || r.sender_name || '公众号文章'
                    : r.kind === 'moment'
                      ? '朋友圈'
                      : r.kind === 'contact'
                        ? r.sender_name || '联系人头像'
                        : r.kind === 'emoticon'
                          ? r.sender_name || '收藏表情'
                          : r.kind === 'statement'
                            ? r.sender_name || '账单文件'
                            : r.room_title || '会话消息';
                const roleLabel =
                  r.kind === 'article'
                    ? r.role === 'article_html'
                      ? '文章正文'
                      : '文章配图'
                    : r.kind === 'moment'
                      ? '朋友圈'
                      : r.kind === 'contact'
                        ? '头像'
                        : r.kind === 'emoticon'
                          ? '表情'
                          : r.kind === 'statement'
                            ? '账单'
                            : r.role === 'original'
                              ? '原图'
                              : '转发';
                return (
                  <button
                    key={i}
                    type="button"
                    class="room-item"
                    style={{ background: 'var(--card-inset)' }}
                    onClick={() => {
                      onCloseSameImg();
                      if (r.kind === 'message' && r.room_id) {
                        navigate(`/chat/${encodeURIComponent(r.room_id)}?around=${r.id}`);
                      } else if (r.kind === 'moment' && r.id) {
                        navigate(`/moments?around=${r.id}`);
                      } else if (r.kind === 'article' && r.id) {
                        navigate(`/articles/${r.id}`);
                      } else if (r.kind === 'statement') {
                        navigate('/ledger');
                      } else if (r.kind === 'emoticon' || r.kind === 'contact') {
                        navigate('/archive');
                      } else {
                        navigate('/moments');
                      }
                    }}
                  >
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div class="truncate" style={{ fontWeight: 550 }}>
                        {refTitle}
                      </div>
                      <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                        {r.sender_name}
                        {r.ts > 0 ? ` · ${fmtFullDateTime(r.ts)}` : ''}
                      </div>
                    </div>
                    <span class={`chip ${r.role === 'original' ? 'jade' : ''}`}>{roleLabel}</span>
                  </button>
                );
              })}
            </div>
          )}
        </Drawer>
      )}
    </>
  );
}
