import { Fragment } from 'preact';
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Pin } from 'lucide-preact';
import { apiJson, apiPost, fmtShortDate, navigate, prefersReducedMotion, qs } from '../../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../../lib/pageMemory';
import { queryClient } from '../../lib/query';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type {
  AnchorRect,
  RoomPinResponse,
  RoomSummary,
  RoomsPageResponse,
  ShowToastFn,
} from '../../lib/ui-types';
import {
  Avatar,
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  type SegmentedItem,
} from '../../components/Motion';
import { ContextMenu } from '../../components/Overlays';

export type RoomFilterKind = 'all' | 'person' | 'group' | 'biz';

const FILTER_ITEMS: SegmentedItem<RoomFilterKind>[] = [
  { value: 'all', label: '全部' },
  { value: 'person', label: '联系人' },
  { value: 'group', label: '群聊' },
  { value: 'biz', label: '公众号' },
];

export interface RoomListSidebarProps {
  activeRoomId: string | null;
  onSelectRoom: (room: RoomSummary) => void;
  onRoomsLoaded?: (rooms: RoomSummary[]) => void;
  showToast: ShowToastFn;
}

export function RoomListSidebar({
  activeRoomId,
  onSelectRoom,
  onRoomsLoaded,
  showToast,
}: RoomListSidebarProps) {
  const [filter, setFilter] = useState<RoomFilterKind>(
    () => getPageState<RoomFilterKind>('chat:filter') || 'all'
  );
  const [pinOverrides, setPinOverrides] = useState<Record<string, number | null>>({});
  const [menu, setMenu] = useState<{ room: RoomSummary; rect: AnchorRect } | null>(null);

  const scrollRef = useRef<HTMLDivElement>(null);
  const flipBeforeRef = useRef<Map<string, number> | null>(null);
  const restoredScrollRef = useRef(false);

  const handleSetFilter = (v: RoomFilterKind) => {
    setFilter(v);
    savePageState('chat:filter', v);
  };

  const queryKey = `/api/rooms${qs({ kind: filter === 'all' ? undefined : filter, limit: 80 })}`;

  const { items, loading, loadingMore, hasMore, nextCursor, moreError, loadMore } =
    useInfiniteQuery<RoomsPageResponse, RoomSummary, string>({
      key: queryKey,
      keepPreviousData: true,
      fetchPage: (cursor, signal) =>
        apiJson<RoomsPageResponse>(
          `/api/rooms${qs({
            kind: filter === 'all' ? undefined : filter,
            cursor: cursor ?? undefined,
            limit: 80,
          })}`,
          { signal }
        ),
      getItems: (p) => p.items || [],
      getNextCursor: (p) => p.next_cursor,
      getItemKey: (r) => r.room_id,
    });

  // Merge optimistic pin overrides and sort pinned first, then last_ts DESC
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
    if (rooms.length > 0) onRoomsLoaded?.(rooms);
  }, [rooms, onRoomsLoaded]);

  // Restore saved scroll position once items arrive
  useLayoutEffect(() => {
    if (restoredScrollRef.current || !rooms.length || !scrollRef.current) return;
    restoredScrollRef.current = true;
    const saved = getSavedScroll('chat:rooms');
    if (saved > 0) scrollRef.current.scrollTop = saved;
  }, [rooms.length]);

  // FLIP smooth row slide after pin toggle (340ms)
  useLayoutEffect(() => {
    const before = flipBeforeRef.current;
    const container = scrollRef.current;
    if (!before || !container) return;
    flipBeforeRef.current = null;
    if (prefersReducedMotion()) return;

    const rows = container.querySelectorAll<HTMLElement>('[data-rid]');
    rows.forEach((el) => {
      const rid = el.dataset.rid;
      if (!rid) return;
      const prevTop = before.get(rid);
      if (prevTop == null) return;
      const dy = prevTop - el.getBoundingClientRect().top;
      if (Math.abs(dy) > 1) {
        el.animate([{ transform: `translateY(${dy}px)` }, { transform: 'none' }], {
          duration: 340,
          easing: 'cubic-bezier(.32,.72,0,1)',
        });
      }
    });
  }, [rooms]);

  const togglePin = useCallback(
    async (room: RoomSummary) => {
      const wasPinned = (room.pinned_ts || 0) > 0;
      const nextPinned = !wasPinned;
      const container = scrollRef.current;
      if (container) {
        const snap = new Map<string, number>();
        container.querySelectorAll<HTMLElement>('[data-rid]').forEach((el) => {
          if (el.dataset.rid) snap.set(el.dataset.rid, el.getBoundingClientRect().top);
        });
        flipBeforeRef.current = snap;
      }
      setPinOverrides((prev) => ({
        ...prev,
        [room.room_id]: nextPinned ? Math.floor(Date.now() / 1000) : null,
      }));
      try {
        const res = await apiPost<RoomPinResponse>(
          `/api/rooms/${encodeURIComponent(room.room_id)}/pin`,
          { pinned: nextPinned }
        );
        setPinOverrides((prev) => ({ ...prev, [room.room_id]: res.pinned_ts }));
        queryClient.invalidate('/api/rooms');
        showToast(nextPinned ? '已置顶' : '已取消置顶');
      } catch {
        setPinOverrides((prev) => {
          const copy = { ...prev };
          delete copy[room.room_id];
          return copy;
        });
        showToast('置顶操作失败', 'error');
      }
    },
    [showToast]
  );

  return (
    <aside class="sheet list" aria-label="会话列表">
      <div
        ref={scrollRef}
        class="scr lscr"
        onScroll={(e) => saveScroll('chat:rooms', e.currentTarget.scrollTop)}
      >
        {loading && rooms.length === 0 ? (
          <LoadingState text="载入会话…" />
        ) : rooms.length === 0 ? (
          <EmptyState text="暂无会话" />
        ) : (
          <>
            {rooms.map((r, i) => {
              const isPinned = (r.pinned_ts || 0) > 0;
              const prevPinned = i > 0 && (rooms[i - 1].pinned_ts || 0) > 0;
              const showDivider = !isPinned && prevPinned;
              const isActive = r.room_id === activeRoomId;
              const previewText = r.last_message
                ? r.kind === 'group' && r.last_message.sender_name
                  ? `${r.last_message.sender_name}：${r.last_message.preview}`
                  : r.last_message.preview
                : r.last_preview || '';
              return (
                <Fragment key={r.room_id}>
                  {showDivider && <div class="room-pin-divider" />}
                  <div
                    class={`room-row ${isPinned ? 'pinned' : ''} ${isActive ? 'active' : ''}`}
                    data-rid={r.room_id}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      setMenu({
                        room: r,
                        rect: {
                          top: e.clientY,
                          bottom: e.clientY,
                          left: e.clientX,
                          right: e.clientX,
                          width: 0,
                          height: 0,
                        },
                      });
                    }}
                  >
                    <button
                      type="button"
                      class="room-row-main"
                      aria-current={isActive ? 'true' : undefined}
                      onClick={() => onSelectRoom(r)}
                    >
                      <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={44} />
                      <div class="room-meta">
                        <div class="room-row1">
                          <span class="room-title truncate">{r.title}</span>
                          <span class="room-time">{fmtShortDate(r.last_ts)}</span>
                        </div>
                        <div class="room-preview">
                          <span class="truncate grow">{previewText}</span>
                          {isPinned && (
                            <Pin class="pinm" size={13} aria-label="已置顶" />
                          )}
                        </div>
                      </div>
                    </button>
                  </div>
                </Fragment>
              );
            })}
            <InfiniteScrollFooter
              hasMore={hasMore}
              loading={loadingMore}
              error={Boolean(moreError)}
              cursor={nextCursor}
              onLoadMore={() => void loadMore()}
              compact
            />
          </>
        )}
      </div>

      <div class="dock">
        <div class="segw">
          <SegmentedControl
            items={FILTER_ITEMS}
            value={filter}
            onChange={handleSetFilter}
            ariaLabel="会话筛选"
          />
        </div>
      </div>

      {menu && (
        <ContextMenu
          anchorRect={menu.rect}
          onClose={() => setMenu(null)}
          items={[
            {
              label: (menu.room.pinned_ts || 0) > 0 ? '取消置顶' : '置顶',
              onSelect: () => void togglePin(menu.room),
            },
            {
              label: '在此会话中检索',
              onSelect: () => navigate(`/search${qs({ room: menu.room.room_id })}`),
            },
          ]}
        />
      )}
    </aside>
  );
}
