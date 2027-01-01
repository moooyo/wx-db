import { useEffect, useMemo, useRef, type PointerEvent } from 'react';
import { MoreButton, type At } from '../../glass/ui';
import { fmtTime, parseJsonSafe } from '../../lib/api';
import type {
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Common';
import { RichMessageBody } from '../../components/RichMessages';

export interface MessageBubbleProps {
  message: WebMessageRow;
  roomId: string;
  roomKind: string;
  hasSenderFilter: boolean;
  isFirstInGroup: boolean;
  isFlashing: boolean;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenViewer: (media: LightboxMedia) => void;
  onOpenProfile: (
    handle: string,
    anchor: At,
    fallbackName?: string,
    knownMember?: boolean
  ) => void;
  onOpenRoomProfile?: (anchor: At) => void;
  onOpenMenu: (msg: WebMessageRow, anchor: At) => void;
  onCopy: (msg: WebMessageRow) => void;
  onOpenNote: (msg: WebMessageRow, anchor: At) => void;
  onOnlySender: (msg: WebMessageRow) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    anchor: At,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onJumpToMessage: (msgId: number) => void;
}

export function MessageBubble({
  message: m,
  roomId,
  roomKind,
  hasSenderFilter,
  isFirstInGroup,
  isFlashing,
  isOcrOpen,
  onToggleOcr,
  onOpenViewer,
  onOpenProfile,
  onOpenRoomProfile,
  onOpenMenu,
  onCopy,
  onOpenNote,
  onOnlySender,
  onOpenForward,
  onJumpToMessage,
}: MessageBubbleProps) {
  const tags = useMemo(() => parseJsonSafe<string[]>(m.tags_json, []), [m.tags_json]);
  const hasAnnotations = Boolean(m.note || tags.length > 0);
  const lastAnnoRef = useRef<{ note: string | null; tags: string[] }>({
    note: m.note,
    tags,
  });
  if (hasAnnotations) {
    lastAnnoRef.current = { note: m.note, tags };
  }

  // Long-press touch opens the context menu (spec/01-chat.md)
  const lpTimerRef = useRef<number | null>(null);
  const lpOriginRef = useRef<{ x: number; y: number } | null>(null);

  const clearLongPress = () => {
    if (lpTimerRef.current !== null) {
      window.clearTimeout(lpTimerRef.current);
      lpTimerRef.current = null;
    }
    lpOriginRef.current = null;
  };

  useEffect(() => clearLongPress, []);

  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    if (e.pointerType !== 'touch') return;
    clearLongPress();
    const x = e.clientX;
    const y = e.clientY;
    lpOriginRef.current = { x, y };
    lpTimerRef.current = window.setTimeout(() => {
      lpTimerRef.current = null;
      onOpenMenu(m, { x, y });
    }, 520);
  };

  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    const o = lpOriginRef.current;
    if (!o) return;
    if (Math.hypot(e.clientX - o.x, e.clientY - o.y) > 8) {
      clearLongPress();
    }
  };

  // System messages
  if (m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system') {
    const sysText = (m.rich?.kind === 'system' ? m.rich.text : m.text) || '';
    if (!sysText) return null;
    return (
      <p className="sys" data-msg-id={m.id}>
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

  const moreItems: Array<{ n: string; go: (at: At) => void }> = [
    { n: '复制', go: () => onCopy(m) },
    { n: '备注与标签', go: (anchor) => onOpenNote(m, anchor) },
  ];
  if (isGroup && !m.outgoing && !hasSenderFilter) {
    moreItems.push({
      n: `只看${m.sender_name || m.sender}`,
      go: () => onOnlySender(m),
    });
  }

  return (
    <div
      data-msg-id={m.id}
      className={`msg-row ${m.outgoing ? 'outgoing' : 'incoming'}${isFirstInGroup ? ' f' : ''}${
        m.recalled ? ' recalled' : ''
      }${isFlashing ? ' flash' : ''}`}
      onContextMenu={(e) => {
        e.preventDefault();
        const anchor =
          e.clientX === 0 && e.clientY === 0
            ? (() => {
                const rect = e.currentTarget.getBoundingClientRect();
                return { x: rect.left, y: rect.bottom };
              })()
            : { x: e.clientX, y: e.clientY };
        onOpenMenu(m, anchor);
      }}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={clearLongPress}
      onPointerCancel={clearLongPress}
    >
      {showAvatar && (
        <button
          type="button"
          className="msg-avatar-btn"
          aria-label={`查看${m.sender_name || m.sender}的资料`}
          onClick={(e) => {
            const r = e.currentTarget.getBoundingClientRect();
            const anchor = { x: r.left, y: r.top, w: r.width, h: r.height };
            if (isBiz && onOpenRoomProfile) onOpenRoomProfile(anchor);
            else onOpenProfile(m.sender, anchor, m.sender_name || m.sender, true);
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
      {showGap && <span className="msg-gap" aria-hidden="true" />}

      <div className="msg-body">
        {showSenderName && (
          <span className="msg-sender">{m.sender_name || m.sender}</span>
        )}

        <RichMessageBody
          message={m}
          roomId={roomId}
          roomKind={roomKind}
          isOcrOpen={isOcrOpen}
          onToggleOcr={onToggleOcr}
          onOpenViewer={onOpenViewer}
          onOpenForward={onOpenForward}
          onOpenProfile={onOpenProfile}
          onJumpToMessage={onJumpToMessage}
        />

        <div className={`exp${hasAnnotations ? ' on' : ''}`}>
          <div>
            {(displayAnno.note || displayAnno.tags.length > 0) && (
              <button
                type="button"
                className="bare row anno"
                aria-label="编辑备注与标签"
                onClick={(e) => {
                  const r = e.currentTarget.getBoundingClientRect();
                  onOpenNote(m, { x: r.left, y: r.top, w: r.width, h: r.height });
                }}
              >
                {displayAnno.note && <span className="chip">{displayAnno.note}</span>}
                {displayAnno.tags.map((t) => (
                  <span key={t} className="chip tag">
                    #{t}
                  </span>
                ))}
              </button>
            )}
          </div>
        </div>
      </div>

      <div className="msg-tools">
        <span className="micro mono">{fmtTime(m.sent_ts)}</span>
        <MoreButton label="更多" items={moreItems} />
      </div>
    </div>
  );
}
