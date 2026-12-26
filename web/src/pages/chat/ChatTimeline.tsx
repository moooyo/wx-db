import type { RefObject } from 'preact';
import { ArrowDown, Loader2 } from 'lucide-preact';
import {
  fmtDateDivider,
  fmtDateKey,
  fmtMonthKey,
  fmtMonthLabel,
  fmtTime,
} from '../../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { EmptyState, LoadingState } from '../../components/Motion';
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
  onOpenMenu,
  onOpenDetail,
  onOpenForward,
  onJumpToMessage,
}: ChatTimelineProps) {
  let prevDayKey = '';
  let prevTs = 0;
  let prevSender = '';
  let prevOutgoing: boolean | null = null;
  let prevWasSystem = true;

  const isSys = (m: WebMessageRow) =>
    m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system';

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
            messages.map((m) => {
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
