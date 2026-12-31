import { Fragment, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Tabs, type At, type Item } from '../../glass/ui';
import { flipPost, flipPre } from '../../hooks/useGlide';
import { apiJson, fmtShortDate, qs } from '../../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../../lib/pageMemory';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type { RoomSummary, RoomsPageResponse } from '../../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../../components/Common';
import { Skeleton } from '../../components/Skeleton';

export type RoomFilterKind = 'all' | 'person' | 'group' | 'biz';

const FILTER_ITEMS: Item[] = [
  { v: 'all', n: '全部' },
  { v: 'person', n: '联系人' },
  { v: 'group', n: '群聊' },
  { v: 'biz', n: '公众号' },
];

export interface RoomListSidebarProps {
  activeRoomId: string | null;
  pinOverrides: Record<string, number | null>;
  isOffline: boolean;
  onRegisterFlipPrep?: (fn: () => void) => void;
  onSelectRoom: (room: RoomSummary) => void;
  onRoomContextMenu: (room: RoomSummary, anchor: At) => void;
  onRoomsLoaded?: (rooms: RoomSummary[], rawItems: RoomSummary[]) => void;
}

export function RoomListSidebar({
  activeRoomId,
  pinOverrides,
  isOffline,
  onRegisterFlipPrep,
  onSelectRoom,
  onRoomContextMenu,
  onRoomsLoaded,
}: RoomListSidebarProps) {
  const [filter, setFilter] = useState<RoomFilterKind>(
    () => getPageState<RoomFilterKind>('chat:filter') || 'all'
  );

  const scrollRef = useRef<HTMLDivElement>(null);
  const flipBeforeRef = useRef<Record<string, number> | null>(null);
  const restoredScrollRef = useRef(false);

  const handleSetFilter = (v: string) => {
    const next = v as RoomFilterKind;
    setFilter(next);
    savePageState('chat:filter', next);
  };

  useEffect(() => {
    if (!onRegisterFlipPrep) return;
    onRegisterFlipPrep(() => {
      flipBeforeRef.current = flipPre(scrollRef.current, 'rid');
    });
  }, [onRegisterFlipPrep]);

  const queryKey = `/api/rooms${qs({ kind: filter === 'all' ? undefined : filter, limit: 200 })}`;

  const { items, loading, loadingMore, hasMore, nextCursor, moreError, loadMore } =
    useInfiniteQuery<RoomsPageResponse, RoomSummary, string>({
      key: queryKey,
      keepPreviousData: true,
      fetchPage: (cursor, signal) =>
        apiJson<RoomsPageResponse>(
          `/api/rooms${qs({
            kind: filter === 'all' ? undefined : filter,
            cursor: cursor ?? undefined,
            limit: 200,
          })}`,
          { signal }
        ),
      getItems: (p) => p.items || [],
      getNextCursor: (p) => p.next_cursor,
      getItemKey: (r) => r.room_id,
    });

  const rooms = useMemo(() => {
    const merged = items.map((r) =>
      r.room_id in pinOverrides ? { ...r, pinned_ts: pinOverrides[r.room_id] } : r
    );
    return merged.sort((a, b) => {
      const pa = (a.pinned_ts || 0) > 0 ? 1 : 0;
      const pb = (b.pinned_ts || 0) > 0 ? 1 : 0;
      if (pa !== pb) return pb - pa;
      return (b.last_ts || 0) - (a.last_ts || 0);
    });
  }, [items, pinOverrides]);

  useLayoutEffect(() => {
    if (rooms.length > 0) onRoomsLoaded?.(rooms, items);
  }, [rooms, items, onRoomsLoaded]);

  useLayoutEffect(() => {
    if (restoredScrollRef.current || !rooms.length || !scrollRef.current) return;
    restoredScrollRef.current = true;
    const saved = getSavedScroll('chat:rooms');
    if (saved > 0) scrollRef.current.scrollTop = saved;
  }, [rooms.length]);

  useLayoutEffect(() => {
    const before = flipBeforeRef.current;
    if (!before || !scrollRef.current) return;
    flipBeforeRef.current = null;
    flipPost(scrollRef.current, 'rid', before);
  }, [rooms]);

  return (
    <aside className="list" aria-label="会话列表">
      <div
        ref={scrollRef}
        className="scr lscr"
        tabIndex={0}
        aria-label="会话列表"
        onScroll={(e) => saveScroll('chat:rooms', e.currentTarget.scrollTop)}
      >
        {loading && rooms.length === 0 ? (
          <Skeleton kind="rooms" />
        ) : rooms.length === 0 ? (
          <p className="empty">暂无会话</p>
        ) : (
          <>
            {rooms.map((r, i) => {
              const isPinned = (r.pinned_ts || 0) > 0;
              const prevPinned = i > 0 && (rooms[i - 1].pinned_ts || 0) > 0;
              const showDivider = !isPinned && prevPinned;
              const isActive = r.room_id === activeRoomId;
              const previewText = r.last_message
                ? r.kind === 'group' &&
                  r.last_message.sender_name &&
                  r.last_message.sender_name !== '我'
                  ? `${r.last_message.sender_name}：${r.last_message.preview}`
                  : r.last_message.preview
                : r.last_preview || '';
              return (
                <Fragment key={r.room_id}>
                  {showDivider && <div className="room-pin-divider" />}
                  <div
                    className={`room-row${isActive ? ' active' : ''}`}
                    data-rid={r.room_id}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      onRoomContextMenu(r, { x: e.clientX, y: e.clientY });
                    }}
                  >
                    <button
                      type="button"
                      className="room-row-main"
                      aria-current={isActive ? 'true' : undefined}
                      onClick={() => onSelectRoom(r)}
                    >
                      <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={44} />
                      <div className="room-meta">
                        <div className="room-row1">
                          <span className="room-title truncate">{r.title}</span>
                          <span className="room-time">{fmtShortDate(r.last_ts)}</span>
                        </div>
                        <div className="room-preview">
                          <span className="truncate grow">{previewText}</span>
                          {isPinned && (
                            <svg
                              className="i pinm"
                              viewBox="0 0 24 24"
                              role="img"
                              aria-label="已置顶"
                            >
                              <path d="M9 4h6l-1 6 3 3H7l3-3-1-6ZM12 13v7" />
                            </svg>
                          )}
                        </div>
                      </div>
                    </button>
                  </div>
                </Fragment>
              );
            })}
            <InfiniteSentinel
              hasMore={hasMore}
              loading={loadingMore}
              error={Boolean(moreError)}
              offline={isOffline}
              cursor={nextCursor}
              onLoadMore={() => void loadMore()}
            />
          </>
        )}
      </div>

      <span className="fade" aria-hidden="true" />
      <div className="dock">
        <div className="grow">
          <Tabs
            items={FILTER_ITEMS}
            value={filter}
            onPick={handleSetFilter}
            label="会话筛选"
            fill
            className="grow"
          />
        </div>
      </div>
    </aside>
  );
}
