import { useEffect, useRef, type CSSProperties, type PointerEvent, type RefObject } from 'react';
import { Button, MoreButton, type At } from '../../glass/ui';
import {
  blobUrl,
  fmtDateDivider,
  fmtDateKey,
  fmtMonthKey,
  fmtMonthLabel,
  fmtTime,
  parseJsonSafe,
} from '../../lib/api';
import type {
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Common';
import { Skeleton } from '../../components/Skeleton';
import { Status } from '../../components/Status';
import { MessageBubble } from './MessageBubble';

export interface ChatTimelineProps {
  timelineRef: RefObject<HTMLDivElement | null>;
  roomId: string;
  roomKind: string;
  firstTs: number | null;
  hasSenderFilter: boolean;
  messages: WebMessageRow[];
  loading: boolean;
  loadError: boolean;
  loadingOlder: boolean;
  olderError: boolean;
  loadingNewer: boolean;
  newerError: boolean;
  hasOlder: boolean;
  hasNewer: boolean;
  isOffline: boolean;
  awayFromBottom: boolean;
  jumpKey: number;
  jumpDirY: string;
  flashMsgId: number | null;
  ocrOpen: Record<string, boolean>;
  onScroll: () => void;
  onRetryRoom: () => void;
  onRetryOlder: () => void;
  onRetryNewer: () => void;
  onBackToLatest: () => void;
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

function isPlainSingleImage(m: WebMessageRow): AttachmentRow | null {
  if (m.recalled || m.reply_preview || m.text?.trim() || m.note?.trim()) return null;
  if (m.tags_json && parseJsonSafe<string[]>(m.tags_json, []).length > 0) return null;
  const atts = m.attachments || [];
  if (atts.length !== 1) return null;
  const a = atts[0];
  if (a.role !== 'image' || a.ocr_text?.trim()) return null;
  if (a.blob_status === 'missing' || a.blob_status === 'purged') return null;
  if (!a.blob_sha256 && !a.thumb_sha256) return null;
  return a;
}

export function ChatTimeline({
  timelineRef,
  roomId,
  roomKind,
  firstTs,
  hasSenderFilter,
  messages,
  loading,
  loadError,
  loadingOlder,
  olderError,
  loadingNewer,
  newerError,
  hasOlder,
  hasNewer,
  isOffline,
  awayFromBottom,
  jumpKey,
  jumpDirY,
  flashMsgId,
  ocrOpen,
  onScroll,
  onRetryRoom,
  onRetryOlder,
  onRetryNewer,
  onBackToLatest,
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
}: ChatTimelineProps) {
  // Long-press touch opens the context menu on merged album rows as well (spec/01-chat.md)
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

  const startAlbumLongPress = (e: PointerEvent<HTMLDivElement>, msg: WebMessageRow) => {
    if (e.pointerType !== 'touch') return;
    clearLongPress();
    const x = e.clientX;
    const y = e.clientY;
    lpOriginRef.current = { x, y };
    lpTimerRef.current = window.setTimeout(() => {
      lpTimerRef.current = null;
      onOpenMenu(msg, { x, y });
    }, 520);
  };

  const moveAlbumLongPress = (e: PointerEvent<HTMLDivElement>) => {
    const o = lpOriginRef.current;
    if (!o) return;
    if (Math.hypot(e.clientX - o.x, e.clientY - o.y) > 8) {
      clearLongPress();
    }
  };

  if (loadError && messages.length === 0) {
    return <Status kind="miss" onRetry={onRetryRoom} />;
  }

  if (loading && messages.length === 0) {
    return (
      <div className="flow">
        <div className="conv">
          <Skeleton kind="talk" />
        </div>
      </div>
    );
  }

  const isSys = (m: WebMessageRow) =>
    m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system';

  type RenderEntry =
    | { kind: 'single'; msg: WebMessageRow }
    | { kind: 'album'; items: Array<{ msg: WebMessageRow; att: AttachmentRow }> };

  const entries: RenderEntry[] = [];
  for (let i = 0; i < messages.length; ) {
    const m = messages[i];
    const att = isPlainSingleImage(m);
    if (att) {
      const burst: Array<{ msg: WebMessageRow; att: AttachmentRow }> = [{ msg: m, att }];
      const day = fmtDateKey(m.sent_ts);
      let j = i + 1;
      while (j < messages.length && burst.length < 9) {
        const next = messages[j];
        const nextAtt = isPlainSingleImage(next);
        if (
          !nextAtt ||
          next.sender !== m.sender ||
          next.outgoing !== m.outgoing ||
          fmtDateKey(next.sent_ts) !== day ||
          next.sent_ts - burst[burst.length - 1].msg.sent_ts > 120
        ) {
          break;
        }
        burst.push({ msg: next, att: nextAtt });
        j++;
      }
      if (burst.length >= 2) {
        entries.push({ kind: 'album', items: burst });
        i = j;
        continue;
      }
    }
    entries.push({ kind: 'single', msg: m });
    i++;
  }

  let prevDayKey = '';
  let prevTs = 0;
  let prevSender = '';
  let prevOutgoing: boolean | null = null;
  let prevWasSystem = true;
  const isGroupRoom = roomKind === 'group';

  return (
    <>
      <div
        ref={timelineRef}
        className="scr flow"
        onScroll={onScroll}
        tabIndex={0}
        aria-label="消息记录"
      >
        <div
          className={`conv${jumpKey > 0 ? (jumpKey % 2 ? ' jumpa' : ' jumpb') : ''}`}
          style={{ '--jy': jumpDirY } as CSSProperties}
        >
          {!hasOlder && !loading && messages.length > 0 && firstTs && (
            <p className="sys">{fmtMonthLabel(fmtMonthKey(firstTs))}，最早的一条</p>
          )}
          {hasOlder && (loadingOlder || olderError || isOffline) && (
            <Skeleton
              kind="more"
              fail={olderError || isOffline ? onRetryOlder : null}
            />
          )}

          {messages.length === 0 ? (
            <p className="empty">暂无消息</p>
          ) : (
            entries.map((entry) => {
              if (entry.kind === 'album') {
                const first = entry.items[0].msg;
                const last = entry.items[entry.items.length - 1].msg;
                const dk = fmtDateKey(first.sent_ts);
                const ym = fmtMonthKey(first.sent_ts);
                const isNewDay = dk !== prevDayKey;
                const isTimeGap = !isNewDay && prevTs > 0 && first.sent_ts - prevTs > 3600;
                const isFirstInGroup =
                  isNewDay ||
                  isTimeGap ||
                  prevWasSystem ||
                  prevSender !== first.sender ||
                  prevOutgoing !== first.outgoing;

                prevDayKey = dk;
                prevTs = last.sent_ts;
                prevSender = first.sender;
                prevOutgoing = first.outgoing;
                prevWasSystem = false;

                const showFaces = isGroupRoom || roomKind === 'biz';
                const showAvatar = showFaces && !first.outgoing && isFirstInGroup;
                const showGap = showFaces && !first.outgoing && !isFirstInGroup;
                const showSenderName = isGroupRoom && !first.outgoing && isFirstInGroup;
                const isFlashing = entry.items.some((x) => x.msg.id === flashMsgId);
                const n = entry.items.length;
                const albClass = n === 2 || n === 4 ? 'alb n2' : 'alb';

                const moreItems: Array<{ n: string; go: (at: At) => void }> = [
                  { n: '复制', go: () => onCopy(first) },
                  { n: '备注与标签', go: (anchor) => onOpenNote(first, anchor) },
                ];
                if (isGroupRoom && !first.outgoing && !hasSenderFilter) {
                  moreItems.push({
                    n: `只看${first.sender_name || first.sender}`,
                    go: () => onOnlySender(first),
                  });
                }

                return (
                  <div key={`alb-${first.id}`}>
                    {entry.items.map(({ msg }) => (
                      <span
                        key={msg.id}
                        data-ym={ym}
                        data-day={dk}
                        data-mid={msg.id}
                        data-ts={msg.sent_ts}
                      />
                    ))}
                    {isNewDay && <div className="date-divider">{fmtDateDivider(first.sent_ts)}</div>}
                    {isTimeGap && <div className="time-divider">{fmtTime(first.sent_ts)}</div>}
                    <div
                      className={`msg-row ${first.outgoing ? 'outgoing' : 'incoming'}${
                        isFirstInGroup ? ' f' : ''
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
                        onOpenMenu(first, anchor);
                      }}
                      onPointerDown={(e) => startAlbumLongPress(e, first)}
                      onPointerMove={moveAlbumLongPress}
                      onPointerUp={clearLongPress}
                      onPointerCancel={clearLongPress}
                    >
                      {showAvatar && (
                        <button
                          type="button"
                          className="msg-avatar-btn"
                          aria-label={`查看${first.sender_name || first.sender}的资料`}
                          onClick={(e) => {
                            const r = e.currentTarget.getBoundingClientRect();
                            const anchor = { x: r.left, y: r.top, w: r.width, h: r.height };
                            if (roomKind === 'biz' && onOpenRoomProfile) onOpenRoomProfile(anchor);
                            else
                              onOpenProfile(
                                first.sender,
                                anchor,
                                first.sender_name || first.sender,
                                true
                              );
                          }}
                        >
                          <Avatar
                            id={first.sender}
                            name={first.sender_name || first.sender}
                            sha256={first.sender_avatar}
                            size={36}
                          />
                        </button>
                      )}
                      {showGap && <span className="msg-gap" aria-hidden="true" />}

                      <div className="msg-body">
                        {showSenderName && (
                          <span className="msg-sender">{first.sender_name || first.sender}</span>
                        )}
                        <div className={albClass}>
                          {entry.items.map(({ msg, att }) => {
                            const sha = (att.blob_sha256 || att.thumb_sha256)!;
                            return (
                              <button
                                key={msg.id}
                                type="button"
                                className="pic"
                                data-thumb-mid={msg.id}
                                data-thumb-sha={att.blob_sha256 || sha}
                                aria-label="查看图片"
                                onClick={(e) =>
                                  onOpenViewer({
                                    sha256: att.blob_sha256 || sha,
                                    thumbSha256: att.thumb_sha256,
                                    kind: 'image',
                                    roomId,
                                    messageId: msg.id,
                                    senderName: msg.sender_name,
                                    senderAvatar: msg.sender_avatar,
                                    sentTs: msg.sent_ts,
                                    width: att.width,
                                    height: att.height,
                                    originRect: e.currentTarget.getBoundingClientRect(),
                                  })
                                }
                              >
                                <img
                                  src={blobUrl(att.thumb_sha256 || sha, { thumb: 240 })}
                                  alt=""
                                  loading="lazy"
                                />
                              </button>
                            );
                          })}
                        </div>
                      </div>

                      <div className="msg-tools">
                        <span className="micro mono">{fmtTime(first.sent_ts)}</span>
                        <MoreButton label="更多" items={moreItems} />
                      </div>
                    </div>
                  </div>
                );
              }

              const m = entry.msg;
              const dk = fmtDateKey(m.sent_ts);
              const ym = fmtMonthKey(m.sent_ts);
              const isNewDay = dk !== prevDayKey;
              const isTimeGap = !isNewDay && prevTs > 0 && m.sent_ts - prevTs > 3600;
              const sys = isSys(m);
              const isFirstInGroup =
                sys ||
                isNewDay ||
                isTimeGap ||
                prevWasSystem ||
                prevSender !== m.sender ||
                prevOutgoing !== m.outgoing;

              prevDayKey = dk;
              prevTs = m.sent_ts;
              prevSender = m.sender;
              prevOutgoing = m.outgoing;
              prevWasSystem = sys;

              return (
                <div key={m.id}>
                  <span data-ym={ym} data-day={dk} data-mid={m.id} data-ts={m.sent_ts} />
                  {isNewDay && <div className="date-divider">{fmtDateDivider(m.sent_ts)}</div>}
                  {isTimeGap && <div className="time-divider">{fmtTime(m.sent_ts)}</div>}
                  <MessageBubble
                    message={m}
                    roomId={roomId}
                    roomKind={roomKind}
                    hasSenderFilter={hasSenderFilter}
                    isFirstInGroup={isFirstInGroup}
                    isFlashing={flashMsgId === m.id}
                    isOcrOpen={Boolean(ocrOpen[String(m.id)])}
                    onToggleOcr={onToggleOcr}
                    onOpenViewer={onOpenViewer}
                    onOpenProfile={onOpenProfile}
                    onOpenRoomProfile={onOpenRoomProfile}
                    onOpenMenu={onOpenMenu}
                    onCopy={onCopy}
                    onOpenNote={onOpenNote}
                    onOnlySender={onOnlySender}
                    onOpenForward={onOpenForward}
                    onJumpToMessage={onJumpToMessage}
                  />
                </div>
              );
            })
          )}

          {hasNewer && (loadingNewer || newerError || isOffline) && (
            <Skeleton
              kind="more"
              fail={newerError || isOffline ? onRetryNewer : null}
            />
          )}
        </div>
      </div>

      {(awayFromBottom || hasNewer) && (
        <div className="latest">
          <Button size="md" text="回到最新" after="down" onPress={onBackToLatest} />
        </div>
      )}
    </>
  );
}
