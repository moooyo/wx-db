import { useRef } from 'preact/hooks';
import { MoreHorizontal } from 'lucide-preact';
import { fmtTime, parseJsonSafe } from '../../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';
import { RichMessageBody } from '../../components/RichMessages';

export interface MessageBubbleProps {
  message: WebMessageRow;
  roomId: string;
  roomKind: string;
  /** True when this message starts a new sender burst (shows avatar/name in groups). */
  isFirstInGroup: boolean;
  isFlashing: boolean;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
  onOpenRoomProfile?: (rect: AnchorRect) => void;
  onOpenMenu: (msg: WebMessageRow, rect: AnchorRect) => void;
  onOpenDetail: (msg: WebMessageRow, rect: AnchorRect) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    rect: AnchorRect,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onJumpToMessage: (msgId: number) => void;
}

export function MessageBubble({
  message: m,
  roomId,
  roomKind,
  isFirstInGroup,
  isFlashing,
  isOcrOpen,
  onToggleOcr,
  onOpenLightbox,
  onOpenProfile,
  onOpenRoomProfile,
  onOpenMenu,
  onOpenDetail,
  onOpenForward,
  onJumpToMessage,
}: MessageBubbleProps) {
  const tags = parseJsonSafe<string[]>(m.tags_json, []);
  const hasAnnotations = Boolean(m.note || tags.length > 0);
  const lastAnnoRef = useRef<{ note: string | null; tags: string[] }>({
    note: m.note,
    tags,
  });
  if (hasAnnotations) {
    lastAnnoRef.current = { note: m.note, tags };
  }

  // System messages
  if (m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system') {
    const sysText = (m.rich?.kind === 'system' ? m.rich.text : m.text) || '';
    if (!sysText) return null;
    return (
      <p class="sys" data-msg-id={m.id}>
        {sysText}
      </p>
    );
  }

  const isGroup = roomKind === 'group';
  const isBiz = roomKind === 'biz';
  const showFaces = isGroup || isBiz;
  const showAvatar = showFaces && !m.outgoing && isFirstInGroup;
  const showGap = showFaces && !m.outgoing && !isFirstInGroup;
  const showSenderName = isGroup && !m.outgoing && isFirstInGroup;

  const displayAnno = hasAnnotations ? { note: m.note, tags } : lastAnnoRef.current;

  return (
    <div
      data-msg-id={m.id}
      class={`msg-row ${m.outgoing ? 'outgoing' : 'incoming'} ${isFirstInGroup ? 'f' : ''} ${
        m.recalled ? 'recalled' : ''
      } ${isFlashing ? 'flash' : ''}`}
      onContextMenu={(e) => {
        e.preventDefault();
        onOpenMenu(m, {
          top: e.clientY,
          bottom: e.clientY,
          left: e.clientX,
          right: e.clientX,
          width: 0,
          height: 0,
        });
      }}
    >
      {showAvatar && (
        <button
          type="button"
          class="msg-avatar-btn"
          aria-label={`查看 ${m.sender_name || m.sender} 的资料`}
          onClick={(e) => {
            const rect = e.currentTarget.getBoundingClientRect();
            if (isBiz && onOpenRoomProfile) onOpenRoomProfile(rect);
            else onOpenProfile(m.sender, rect);
          }}
        >
          <Avatar
            id={m.sender}
            name={m.sender_name || m.sender}
            sha256={m.sender_avatar}
            size={36}
          />
        </button>
      )}
      {showGap && <span class="msg-gap" aria-hidden="true" />}

      <div class="msg-body">
        {showSenderName && (
          <div class="msg-head">
            <span class="msg-sender">{m.sender_name || m.sender}</span>
          </div>
        )}

        <RichMessageBody
          message={m}
          roomId={roomId}
          isOcrOpen={isOcrOpen}
          onToggleOcr={onToggleOcr}
          onOpenLightbox={onOpenLightbox}
          onOpenForward={onOpenForward}
          onOpenProfile={onOpenProfile}
          onJumpToMessage={onJumpToMessage}
        />

        <div class={`exp ${hasAnnotations ? 'on' : ''}`}>
          <div>
            {(displayAnno.note || displayAnno.tags.length > 0) && (
              <div class="msg-annotations">
                <button
                  type="button"
                  class="msg-note-btn"
                  aria-label="编辑备注与标签"
                  onClick={(e) => onOpenDetail(m, e.currentTarget.getBoundingClientRect())}
                >
                  {displayAnno.note && <span class="chip">{displayAnno.note}</span>}
                  {displayAnno.tags.map((t) => (
                    <span key={t} class="chip jade">
                      #{t}
                    </span>
                  ))}
                </button>
              </div>
            )}
          </div>
        </div>
      </div>

      <div class="msg-tools">
        <span class="micro">{fmtTime(m.sent_ts)}</span>
        <button
          type="button"
          class="icon-btn"
          aria-label="更多"
          title="更多"
          onClick={(e) => onOpenMenu(m, e.currentTarget.getBoundingClientRect())}
        >
          <MoreHorizontal size={16} aria-hidden="true" />
        </button>
      </div>
    </div>
  );
}
