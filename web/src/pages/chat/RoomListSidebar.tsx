import type { JSX, RefObject } from 'preact';
import { useEffect, useRef } from 'preact/hooks';
import { MessageSquare, Pin, Search, X } from 'lucide-preact';
import { fmtShortDate } from '../../lib/api';
import type { AnchorRect, DirectoryPerson, RoomSummary } from '../../lib/ui-types';
import {
  Avatar,
  EmptyState,
  HighlightText,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  type SegmentedItem,
} from '../../components/Motion';
import { VirtualSlice } from '../../components/VirtualList';

export type RoomFilterValue = 'all' | 'pinned' | 'group' | 'biz';

const ROOM_FILTER_ITEMS: SegmentedItem<RoomFilterValue>[] = [
  { value: 'all', label: '全部' },
  { value: 'pinned', label: '置顶', Icon: Pin },
  { value: 'group', label: '群聊' },
  { value: 'biz', label: '公众号' },
];

const ROOM_FILTER_LABELS: Record<Exclude<RoomFilterValue, 'all'>, string> = {
  pinned: '仅看置顶',
  group: '仅看群聊',
  biz: '仅看公众号',
};

export interface RoomListSidebarProps {
  roomId: string | null;
  roomFilter: RoomFilterValue;
  onChangeFilter: (f: RoomFilterValue) => void;
  findQ: string;
  onChangeFindQ: (q: string) => void;
  searchOpen: boolean;
  onChangeSearchOpen: (open: boolean) => void;
  rooms: RoomSummary[];
  roomTotal: number | null;
  roomNextCursor: string | null;
  loadingRooms: boolean;
  loadingMoreRooms: boolean;
  roomsMoreError: boolean;
  dirPeople: DirectoryPerson[];
  listScrollRef: RefObject<HTMLDivElement>;
  onOpenRoom: (roomId: string) => void;
  onTogglePin: (room: RoomSummary, e?: JSX.TargetedMouseEvent<HTMLButtonElement>) => void;
  onLoadMoreRooms: () => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
}

export function RoomListSidebar({
  roomId,
  roomFilter,
  onChangeFilter,
  findQ,
  onChangeFindQ,
  searchOpen,
  onChangeSearchOpen,
  rooms,
  roomTotal,
  roomNextCursor,
  loadingRooms,
  loadingMoreRooms,
  roomsMoreError,
  dirPeople,
  listScrollRef,
  onOpenRoom,
  onTogglePin,
  onLoadMoreRooms,
  onOpenProfile,
}: RoomListSidebarProps) {
  const searchInputRef = useRef<HTMLInputElement>(null);
  const dockTabsRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (dockTabsRef.current) {
      (dockTabsRef.current as HTMLDivElement & { inert: boolean }).inert = searchOpen;
    }
    if (searchOpen) {
      const id = setTimeout(() => searchInputRef.current?.focus(), 90);
      return () => clearTimeout(id);
    }
  }, [searchOpen]);

  return (
    <aside class="chat-list-pane">
      <div class="chat-list-top">
        <div class="chat-list-head">
          <h1 class="pane-title">聊天</h1>
          {roomFilter !== 'all' ? (
            <button
              type="button"
              class="chat-filter-pill press"
              title="点击返回全部会话"
              aria-label={`当前${ROOM_FILTER_LABELS[roomFilter]}，点击显示全部`}
              onClick={() => onChangeFilter('all')}
            >
              {roomFilter === 'pinned' && <Pin size={12} strokeWidth={2.2} aria-hidden="true" />}
              <span>{ROOM_FILTER_LABELS[roomFilter]}</span>
              {roomTotal != null && <span class="mono">{roomTotal.toLocaleString('en-US')}</span>}
              <X size={12} aria-hidden="true" />
            </button>
          ) : (
            roomTotal != null && (
              <span class="chat-list-count mono">{roomTotal.toLocaleString('en-US')}</span>
            )
          )}
        </div>
      </div>

      <div
        ref={listScrollRef}
        class={`chat-list-scroll with-dock ${loadingRooms && rooms.length > 0 ? 'is-refreshing' : ''}`}
      >
        {loadingRooms && rooms.length === 0 ? (
          <LoadingState />
        ) : rooms.length === 0 && dirPeople.length === 0 ? (
          <EmptyState
            icon={roomFilter === 'pinned' ? Pin : MessageSquare}
            text={findQ ? '无匹配' : roomFilter === 'pinned' ? '暂无置顶会话' : '暂无会话'}
          />
        ) : (
          <>
            <VirtualSlice
              items={rooms}
              scrollRef={listScrollRef}
              rowHeight={62}
              renderItem={(r, idx) => {
                const active = r.room_id === roomId;
                const preview = r.last_message?.preview || r.last_preview || '';
                const isPinned = Boolean(r.pinned_ts && r.pinned_ts > 0);
                const nextRoom = rooms[idx + 1];
                const nextPinned = Boolean(nextRoom?.pinned_ts && nextRoom.pinned_ts > 0);
                const showPinDivider = isPinned && Boolean(nextRoom) && !nextPinned;
                return (
                  <div key={r.room_id}>
                    <div class={`room-row ${isPinned ? 'pinned' : ''} ${active ? 'active' : ''}`}>
                      <button
                        type="button"
                        class="room-row-main"
                        onClick={() => onOpenRoom(r.room_id)}
                      >
                        <Avatar
                          id={r.room_id}
                          name={r.title}
                          sha256={r.avatar_sha256}
                          size={40}
                        />
                        <div class="room-meta">
                          <div class="room-row1">
                            <span class="room-title truncate">
                              <HighlightText text={r.title} query={findQ} />
                            </span>
                            <span class="room-time">{fmtShortDate(r.last_ts)}</span>
                          </div>
                          <div class="room-preview truncate">
                            {findQ && r.match && r.match.field !== 'title' ? (
                              <span class="room-match-reason truncate">{r.match.text}</span>
                            ) : (
                              <span class="truncate">{preview || '—'}</span>
                            )}
                          </div>
                        </div>
                      </button>
                      <button
                        type="button"
                        class={`room-pin-btn press ${isPinned ? 'pinned' : ''}`}
                        aria-label={isPinned ? `取消置顶 ${r.title}` : `置顶 ${r.title}`}
                        aria-pressed={isPinned}
                        title={isPinned ? '取消置顶' : '置顶会话'}
                        onClick={(e) => onTogglePin(r, e)}
                      >
                        <Pin
                          size={14}
                          strokeWidth={2}
                          fill={isPinned ? 'currentColor' : 'none'}
                          aria-hidden="true"
                        />
                      </button>
                    </div>
                    {showPinDivider && <div class="room-pin-divider" aria-hidden="true" />}
                  </div>
                );
              }}
            />

            <InfiniteScrollFooter
              compact
              hasMore={Boolean(roomNextCursor) && !loadingRooms}
              loading={loadingMoreRooms}
              error={roomsMoreError}
              cursor={roomNextCursor}
              onLoadMore={onLoadMoreRooms}
              endText={
                rooms.length > 0 && !findQ.trim()
                  ? `已加载全部 ${(roomTotal ?? rooms.length).toLocaleString('en-US')} 个会话`
                  : ''
              }
            />

            {dirPeople.length > 0 && (
              <>
                <div class="list-section-label">联系人与群成员</div>
                {dirPeople.map((p) => {
                  const sub =
                    p.matched?.field === 'room_nickname'
                      ? `群昵称：${p.matched.text}`
                      : p.matched?.field === 'alias'
                        ? `微信号：${p.matched.text}`
                        : p.matched?.field === 'label'
                          ? `标签：${p.matched.text}`
                          : p.matched?.room_title
                            ? `${p.matched.room_title} 的群成员`
                            : p.handle;
                  return (
                    <button
                      key={p.handle}
                      type="button"
                      class="room-item"
                      onClick={(e) =>
                        onOpenProfile(p.handle, e.currentTarget.getBoundingClientRect())
                      }
                    >
                      <Avatar
                        id={p.handle}
                        name={p.display_name}
                        sha256={p.avatar_sha256}
                        size={36}
                      />
                      <div class="room-meta">
                        <div class="room-title truncate">
                          <HighlightText text={p.display_name} query={findQ} />
                        </div>
                        <div class="room-preview truncate">{sub}</div>
                      </div>
                    </button>
                  );
                })}
              </>
            )}
          </>
        )}
      </div>

      {/* Floating Apple Liquid Glass Bottom Dock */}
      <div class="chat-float-dock">
        {searchOpen && (
          <div class="morph-quick-bar">
            <SegmentedControl
              ariaLabel="搜索范围筛选"
              value={roomFilter}
              onChange={onChangeFilter}
              items={ROOM_FILTER_ITEMS}
            />
          </div>
        )}

        <div class="chat-dock-row">
          <div
            ref={dockTabsRef}
            class={`chat-dock-tabs ${searchOpen ? 'hidden-for-search' : ''}`}
            aria-hidden={searchOpen ? 'true' : undefined}
            style={{ marginRight: '62px' }}
          >
            <SegmentedControl
              ariaLabel="会话筛选"
              value={roomFilter}
              onChange={onChangeFilter}
              items={ROOM_FILTER_ITEMS}
            />
          </div>

          <div class={`morph-search ${searchOpen ? 'expanded' : ''}`}>
            {!searchOpen ? (
              <button
                type="button"
                class="morph-search-trigger press"
                aria-label="展开联系人搜索"
                title="搜索联系人、群、公众号"
                onClick={() => onChangeSearchOpen(true)}
              >
                <Search size={18} strokeWidth={1.9} aria-hidden="true" />
              </button>
            ) : (
              <>
                <Search size={16} class="subtle" style={{ flexShrink: 0 }} aria-hidden="true" />
                <input
                  ref={searchInputRef}
                  type="text"
                  class="morph-search-input"
                  value={findQ}
                  onInput={(e) => onChangeFindQ(e.currentTarget.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Escape') {
                      onChangeFindQ('');
                      onChangeSearchOpen(false);
                    } else if (e.key === 'Enter' && rooms.length > 0) {
                      onOpenRoom(rooms[0].room_id);
                    }
                  }}
                  placeholder="搜索联系人、群、公众号…"
                  aria-label="搜索会话"
                />
                <button
                  type="button"
                  class="morph-search-close press"
                  aria-label="关闭搜索"
                  onClick={() => {
                    onChangeFindQ('');
                    onChangeSearchOpen(false);
                  }}
                >
                  <X size={15} aria-hidden="true" />
                </button>
              </>
            )}
          </div>
        </div>
      </div>
    </aside>
  );
}
