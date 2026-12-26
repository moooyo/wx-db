import { Calendar, ChevronLeft, ChevronRight, PanelRight, Search, X } from 'lucide-preact';
import { navigate, qs } from '../../lib/api';
import type { AnchorRect, RoomSummary, SenderFilterState } from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';

export interface ChatHeaderProps {
  room: RoomSummary;
  senderFilter: (SenderFilterState & { avatar?: string | null }) | null;
  onClearSenderFilter: () => void;
  onOpenRoomProfile: (rect: AnchorRect) => void;
  onBackMobile: () => void;
}

/**
 * Floating top-left chat title capsule (`.fh` inside `<main>`) + optional "只看某人" capsule.
 */
export function ChatHeader({
  room,
  senderFilter,
  onClearSenderFilter,
  onOpenRoomProfile,
  onBackMobile,
}: ChatHeaderProps) {
  const memberSub =
    room.kind === 'group' && room.member_count > 0 ? `${room.member_count} 人` : null;

  return (
    <div class="fh">
      <button
        type="button"
        class="cap gl icon-btn sm"
        aria-label="返回会话列表"
        style={{ width: '46px', justifyContent: 'center', border: 0 }}
        onClick={onBackMobile}
      >
        <ChevronLeft size={20} aria-hidden="true" />
      </button>

      <button
        type="button"
        class="cap gl who-cap"
        onClick={(e) => onOpenRoomProfile(e.currentTarget.getBoundingClientRect())}
      >
        <span
          style={{
            minWidth: 0,
            display: 'flex',
            flexDirection: 'column',
            justifyContent: 'center',
          }}
        >
          <b
            class="truncate"
            style={{
              display: 'block',
              fontSize: '15.5px',
              fontWeight: 600,
              color: 'var(--ink)',
              lineHeight: 1.25,
            }}
          >
            {room.title}
            <ChevronRight
              size={13}
              aria-hidden="true"
              style={{
                display: 'inline-block',
                verticalAlign: '-1.5px',
                marginLeft: '4px',
                color: 'var(--faint)',
              }}
            />
          </b>
          {memberSub && (
            <span class="micro truncate" style={{ display: 'block', lineHeight: 1.3 }}>
              {memberSub}
            </span>
          )}
        </span>
      </button>

      <span class="grow" />

      {senderFilter && (
        <div class="cap gl onlyc">
          <Avatar
            id={senderFilter.handle}
            name={senderFilter.name}
            sha256={senderFilter.avatar}
            size={28}
          />
          <span>只看 {senderFilter.name}</span>
          <button
            type="button"
            class="icon-btn"
            aria-label="显示全部"
            style={{ width: '28px', height: '28px', borderRadius: '14px' }}
            onClick={onClearSenderFilter}
          >
            <X size={15} aria-hidden="true" />
          </button>
        </div>
      )}
    </div>
  );
}

export interface ChatToolbarProps {
  roomId: string;
  dateLabel: string;
  calendarOpen: boolean;
  infoOpen: boolean;
  onToggleCalendar: () => void;
  onToggleInfo: () => void;
}

/**
 * Fixed top-right 284px Liquid Glass toolbar (sibling of `<main>` & `<aside class="side">`,
 * so it NEVER shifts position when the right pane slides open or closed).
 */
export function ChatToolbar({
  roomId,
  dateLabel,
  calendarOpen,
  infoOpen,
  onToggleCalendar,
  onToggleInfo,
}: ChatToolbarProps) {
  return (
    <div class="cap gl tbar" role="toolbar" aria-label="会话工具">
      <button
        type="button"
        class={`icon-btn datebtn ${calendarOpen ? 'active' : ''}`}
        aria-expanded={calendarOpen}
        aria-label="跳转到日期"
        onClick={onToggleCalendar}
      >
        <Calendar size={16} aria-hidden="true" />
        <span class="mono dlab">
          <span>{dateLabel}</span>
        </span>
      </button>

      <button
        type="button"
        class="icon-btn"
        aria-label="在此会话中检索"
        title="在此会话中检索"
        onClick={() => navigate(`/search${qs({ room: roomId })}`)}
      >
        <Search size={17} aria-hidden="true" />
      </button>

      <button
        type="button"
        class={`icon-btn ptg ${infoOpen ? 'active' : ''}`}
        aria-pressed={infoOpen}
        aria-label="会话资料"
        title="会话资料"
        onClick={onToggleInfo}
      >
        <PanelRight size={17} aria-hidden="true" />
      </button>
    </div>
  );
}
