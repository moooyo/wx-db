import type { RefObject } from 'preact';
import { ArrowDown, Loader2, MoreHorizontal } from 'lucide-preact';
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
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar, EmptyState, LoadingState } from '../../components/Motion';
import { MessageBubble } from './MessageBubble';

export interface ChatTimelineProps {
  timelineRef: RefObject<HTMLDivElement>;
  roomId: string;
  roomKind: string;
  firstTs: number | null;
  messages: WebMessageRow[];
  loading: boolean;
  loadingOlder: boolean;
  loadingNewer: boolean;
  hasOlder: boolean;
  hasNewer: boolean;
  awayFromBottom: boolean;
  jumpKey: number;
  jumpDirY: string;
  flashMsgId: number | null;
  ocrOpen: Record<string, boolean>;
  onScroll: () => void;
  onBackToLatest: () => void;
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

function isPlainSingleImage(m: WebMessageRow): AttachmentRow | null {
  if (m.recalled || m.reply_preview || m.text?.trim() || m.note?.trim()) return null;
  if (m.tags_json && parseJsonSafe<string[]>(m.tags_json, []).length > 0) return null;
  const atts = m.attachments || [];
  if (atts.length !== 1) return null;
  const a = atts[0];
  if (a.role !== 'image' || a.ocr_text?.trim()) return null;
  if (!a.blob_sha256 && !a.thumb_sha256) return null;
  return a;
}

export function ChatTimeline({
  timelineRef,
  roomId,
  roomKind,
  firstTs,
  messages,
  loading,
  loadingOlder,
  loadingNewer,
  hasOlder,
  hasNewer,
  awayFromBottom,
  jumpKey,
  jumpDirY,
  flashMsgId,
  ocrOpen,
  onScroll,
  onBackToLatest,
  onToggleOcr,
  onOpenLightbox,
  onOpenProfile,
  onOpenRoomProfile,
  onOpenMenu,
  onOpenDetail,
  onOpenForward,
  onJumpToMessage,
}: ChatTimelineProps) {
  const isSys = (m: WebMessageRow) =>
    m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system';

  // Group consecutive same-sender plain image messages (within 120s, same day, max 9) into `.alb`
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
        class="scr flow"
        onScroll={onScroll}
        tabIndex={0}
        aria-label="消息记录"
      >
        <div
          class={`conv ${jumpKey > 0 ? (jumpKey % 2 ? 'jumpa' : 'jumpb') : ''}`}
          style={{ '--jy': jumpDirY } as Record<string, string>}
        >
          {loadingOlder && (
            <div class="infinite-scroll-status">
              <Loader2 size={14} class="spin" aria-hidden="true" />
              <span>正在载入更早的消息…</span>
            </div>
          )}

          {!hasOlder && !loading && messages.length > 0 && firstTs && (
            <p class="sys mono">{fmtMonthLabel(fmtMonthKey(firstTs))}，最早的一条</p>
          )}

          {loading && messages.length === 0 ? (
            <LoadingState text="正在载入消息…" />
          ) : messages.length === 0 ? (
            <EmptyState text="暂无消息" />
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

                return (
                  <div key={`alb-${first.id}`}>
                    {entry.items.map(({ msg }) => (
                      <span
                        key={msg.id}
                        data-ym={ym}
                        data-day={dk}
                        data-mid={msg.id}
                        data-ts={msg.sent_ts}
                        style={{ display: 'flow-root', height: 0 }}
                      />
                    ))}
                    {isNewDay && <div class="date-divider">{fmtDateDivider(first.sent_ts)}</div>}
                    {isTimeGap && <div class="time-divider">{fmtTime(first.sent_ts)}</div>}
                    <div
                      class={`msg-row ${first.outgoing ? 'outgoing' : 'incoming'} ${isFirstInGroup ? 'f' : ''} ${isFlashing ? 'flash' : ''}`}
                      onContextMenu={(e) => {
                        e.preventDefault();
                        onOpenMenu(first, {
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
                          aria-label={`查看 ${first.sender_name || first.sender} 的资料`}
                          onClick={(e) => {
                            const rect = e.currentTarget.getBoundingClientRect();
                            if (roomKind === 'biz' && onOpenRoomProfile) onOpenRoomProfile(rect);
                            else onOpenProfile(first.sender, rect);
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
                      {showGap && <span class="msg-gap" aria-hidden="true" />}

                      <div class="msg-body">
                        {showSenderName && (
                          <div class="msg-head">
                            <span class="msg-sender">{first.sender_name || first.sender}</span>
                          </div>
                        )}
                        <div class={albClass}>
                          {entry.items.map(({ msg, att }) => {
                            const sha = att.blob_sha256 || att.thumb_sha256!;
                            return (
                              <button
                                key={msg.id}
                                type="button"
                                class="pic"
                                data-thumb-mid={msg.id}
                                data-thumb-sha={att.blob_sha256 || sha}
                                aria-label={`查看${msg.sender_name || ''}发的图片`}
                                onClick={(e) =>
                                  onOpenLightbox({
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
                                  alt="图片"
                                  loading="lazy"
                                />
                              </button>
                            );
                          })}
                        </div>
                      </div>

                      <div class="msg-tools">
                        <span class="micro">{fmtTime(first.sent_ts)}</span>
                        <button
                          type="button"
                          class="icon-btn"
                          aria-label="更多"
                          title="更多"
                          onClick={(e) => onOpenMenu(first, e.currentTarget.getBoundingClientRect())}
                        >
                          <MoreHorizontal size={16} aria-hidden="true" />
                        </button>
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
                  <span
                    data-ym={ym}
                    data-day={dk}
                    data-mid={m.id}
                    data-ts={m.sent_ts}
                    style={{ display: 'flow-root', height: 0 }}
                  />
                  {isNewDay && <div class="date-divider">{fmtDateDivider(m.sent_ts)}</div>}
                  {isTimeGap && <div class="time-divider">{fmtTime(m.sent_ts)}</div>}
                  <MessageBubble
                    message={m}
                    roomId={roomId}
                    roomKind={roomKind}
                    isFirstInGroup={isFirstInGroup}
                    isFlashing={flashMsgId === m.id}
                    isOcrOpen={Boolean(ocrOpen[String(m.id)])}
                    onToggleOcr={onToggleOcr}
                    onOpenLightbox={onOpenLightbox}
                    onOpenProfile={onOpenProfile}
                    onOpenRoomProfile={onOpenRoomProfile}
                    onOpenMenu={onOpenMenu}
                    onOpenDetail={onOpenDetail}
                    onOpenForward={onOpenForward}
                    onJumpToMessage={onJumpToMessage}
                  />
                </div>
              );
            })
          )}

          {loadingNewer && (
            <div class="infinite-scroll-status">
              <Loader2 size={14} class="spin" aria-hidden="true" />
              <span>正在载入更新的消息…</span>
            </div>
          )}
        </div>
      </div>

      {(awayFromBottom || hasNewer) && (
        <button type="button" class="latest gl" onClick={onBackToLatest}>
          <span>回到最新</span>
          <ArrowDown size={15} aria-hidden="true" />
        </button>
      )}
    </>
  );
}
