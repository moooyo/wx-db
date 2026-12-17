import { ArrowLeft, PanelRight, Pin, Search, Users } from 'lucide-preact';
import { navigate } from '../../lib/api';
import type { AnchorRect, RoomSummary, SenderFilterState } from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';

export interface ChatHeaderProps {
  roomId: string;
  activeRoom: RoomSummary | null;
  messageCount: number;
  activePinned: boolean;
  infoOpen: boolean;
  infoTab: string;
  senderFilter: SenderFilterState | null;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
  onTogglePin: () => void;
  onOpenMembers: () => void;
  onToggleInfo: () => void;
  onClearSenderFilter: () => void;
}

export function ChatHeader({
  roomId,
  activeRoom,
  messageCount,
  activePinned,
  infoOpen,
  infoTab,
  senderFilter,
  onOpenProfile,
  onTogglePin,
  onOpenMembers,
  onToggleInfo,
  onClearSenderFilter,
}: ChatHeaderProps) {
  return (
    <>
      <header class="chat-header">
        <div style={{ display: 'flex', alignItems: 'center', gap: '6px', minWidth: 0 }}>
          <button
            type="button"
            class="icon-btn chat-header-back"
            aria-label="返回会话列表"
            onClick={() => navigate('/chat')}
          >
            <ArrowLeft size={17} aria-hidden="true" />
          </button>
          <button
            type="button"
            class="chat-header-id"
            onClick={(e) => onOpenProfile(roomId, e.currentTarget.getBoundingClientRect())}
          >
            <Avatar
              id={roomId}
              name={activeRoom?.title || roomId}
              sha256={activeRoom?.avatar_sha256}
              size={38}
            />
            <div style={{ minWidth: 0 }}>
              <div class="chat-header-title truncate">{activeRoom?.title || roomId}</div>
              <div class="chat-header-sub mono">
                {activeRoom?.kind === 'group' && activeRoom.member_count > 0
                  ? `${activeRoom.member_count} 位成员 · `
                  : ''}
                {(activeRoom?.message_count || messageCount).toLocaleString('en-US')} 条消息
              </div>
            </div>
          </button>
        </div>

        <div class="chat-header-actions">
          <button
            type="button"
            class={`icon-btn press ${activePinned ? 'pin-active' : ''}`}
            aria-label={activePinned ? '取消置顶此会话' : '置顶此会话'}
            aria-pressed={activePinned}
            title={activePinned ? '取消置顶' : '置顶此会话'}
            onClick={onTogglePin}
          >
            <Pin size={16} fill={activePinned ? 'currentColor' : 'none'} aria-hidden="true" />
          </button>
          <button
            type="button"
            class="icon-btn press"
            aria-label="在此会话中检索"
            title="在此会话中检索"
            onClick={() => navigate(`/search?room=${encodeURIComponent(roomId)}`)}
          >
            <Search size={17} aria-hidden="true" />
          </button>
          {activeRoom?.kind === 'group' && (
            <button
              type="button"
              class={`icon-btn press ${infoTab === 'members' && infoOpen ? 'active' : ''}`}
              aria-label="群成员"
              title="群成员"
              onClick={onOpenMembers}
            >
              <Users size={17} aria-hidden="true" />
            </button>
          )}
          <button
            type="button"
            class={`icon-btn press ${infoOpen ? 'active' : ''}`}
            aria-label="切换右侧信息栏"
            title="信息栏"
            onClick={onToggleInfo}
          >
            <PanelRight size={17} aria-hidden="true" />
          </button>
        </div>
      </header>

      {senderFilter && (
        <div class="sender-filter-bar">
          <span>只看 {senderFilter.name} 的发言</span>
          <button type="button" class="btn btn-ghost btn-sm" onClick={onClearSenderFilter}>
            取消筛选
          </button>
        </div>
      )}
    </>
  );
}
