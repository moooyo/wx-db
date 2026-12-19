import { memo } from 'preact/compat';
import { useMemo } from 'preact/hooks';
import { Info } from 'lucide-preact';
import { fmtDateDivider, fmtTime, parseJsonSafe } from '../../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar, KindChip } from '../../components/Motion';
import { RichMessageBody } from '../../components/RichMessages';
import type { DividerKind } from './ChatTimeline';

export interface MessageBubbleProps {
  message: WebMessageRow;
  roomId: string;
  isGroup: boolean;
  dividerKind: DividerKind;
  riseDelay: number | null;
  isFlashing: boolean;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
  onOpenDetail: (message: WebMessageRow, rect: AnchorRect) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    rect: AnchorRect,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onJumpToMessage: (msgId: number) => void;
}

export const MessageBubble = memo(function MessageBubble({
  message: m,
  roomId,
  isGroup,
  dividerKind,
  riseDelay,
  isFlashing,
  isOcrOpen,
  onToggleOcr,
  onOpenLightbox,
  onOpenProfile,
  onOpenDetail,
  onOpenForward,
  onJumpToMessage,
}: MessageBubbleProps) {
  const isSystem =
    m.msg_type === 10000 ||
    m.msg_type === 10002 ||
    (m.msg_type === 49 && m.sub_type === 62);
  const tags = useMemo(() => parseJsonSafe<string[]>(m.tags_json, []), [m.tags_json]);
  const showSender = isGroup && !m.outgoing;
  const showHead = showSender || m.recalled;
  const timeLabel = fmtTime(m.sent_ts);

  return (
    <>
      {dividerKind === 'date' && (
        <div class="date-divider">
          {fmtDateDivider(m.sent_ts)}
          {timeLabel ? ` ${timeLabel}` : ''}
        </div>
      )}
      {dividerKind === 'time' && timeLabel && <div class="time-divider">{timeLabel}</div>}

      {isSystem ? (
        <div id={`msg-${m.id}`} class="msg-row system">
          {m.text}
        </div>
      ) : (
        <div
          id={`msg-${m.id}`}
          class={`msg-row ${m.outgoing ? 'outgoing' : 'incoming'} ${riseDelay != null ? 'rise' : ''} ${
            m.recalled ? 'recalled' : ''
          } ${isFlashing ? 'flash' : ''}`}
          style={riseDelay != null ? { animationDelay: `${riseDelay}ms` } : undefined}
        >
          <button
            type="button"
            class="msg-avatar-btn"
            aria-label={`查看 ${m.sender_name} 资料`}
            onClick={(e) => onOpenProfile(m.sender, e.currentTarget.getBoundingClientRect())}
          >
            <Avatar id={m.sender} name={m.sender_name} sha256={m.sender_avatar} size={36} />
          </button>

          <div class="msg-body">
            {showHead && (
              <div class="msg-head">
                {showSender && <span class="msg-sender">{m.sender_name}</span>}
                {m.recalled && <KindChip kind="recalled" />}
              </div>
            )}

            <RichMessageBody
              message={m}
              roomId={roomId}
              isOcrOpen={isOcrOpen}
              onToggleOcr={onToggleOcr}
              onOpenLightbox={onOpenLightbox}
              onOpenForward={onOpenForward}
              onJumpToMessage={onJumpToMessage}
            />

            {(m.note || tags.length > 0) && (
              <div class="msg-annotations">
                {m.note && <span class="chip">备注：{m.note}</span>}
                {tags.map((t) => (
                  <span key={t} class="chip jade">
                    {t}
                  </span>
                ))}
              </div>
            )}
          </div>

          <div class="msg-tools">
            <button
              type="button"
              class="icon-btn"
              aria-label="消息详情"
              title="详情与备注"
              onClick={(e) => onOpenDetail(m, e.currentTarget.getBoundingClientRect())}
            >
              <Info size={15} aria-hidden="true" />
            </button>
          </div>
        </div>
      )}
    </>
  );
});
