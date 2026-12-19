import type { JSX } from 'preact';
import { useCallback, useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { MessageSquare } from 'lucide-preact';
import { apiJson, apiPost, isGroupRoomId, navigate } from '../lib/api';
import { queryClient, useQuery } from '../lib/query';
import type {
  AnchorRect,
  AttachmentRow,
  DirectoryPerson,
  DirectoryResponse,
  ForwardItem,
  ForwardPopoverState,
  LightboxMedia,
  MessageDetailPopoverState,
  ProfilePopoverState,
  RoomPinResponse,
  RoomSummary,
  RoomsPageResponse,
  SenderFilterState,
  ShowToastFn,
  WebMessageRow,
} from '../lib/ui-types';
import { EmptyState } from '../components/Motion';
import {
  ForwardPopover,
  MessageDetailPopover,
  ProfilePopover,
} from '../components/Overlays';
import { RoomListSidebar, type RoomFilterValue } from './chat/RoomListSidebar';
import { ChatHeader } from './chat/ChatHeader';
import { ChatTimeline, type ChatTimelineHandle } from './chat/ChatTimeline';
import { INFO_TABSETS, RoomMediaDrawer, type InfoTabValue } from './chat/RoomMediaDrawer';

const ROOM_PAGE_SIZE = 60;
const MSG_PAGE_SIZE = 50;
const MSG_CONTEXT_HALF = Math.max(1, Math.floor(MSG_PAGE_SIZE / 2));

function isAbortError(err: unknown): boolean {
  return Boolean(err && typeof err === 'object' && (err as { name?: string }).name === 'AbortError');
}

function sortRoomsByPinnedAndLatest(list: RoomSummary[]): RoomSummary[] {
  return [...list].sort((a, b) => {
    const pa = a.pinned_ts && a.pinned_ts > 0 ? 1 : 0;
    const pb = b.pinned_ts && b.pinned_ts > 0 ? 1 : 0;
    if (pb !== pa) return pb - pa;
    const td = (b.last_ts || 0) - (a.last_ts || 0);
    if (td !== 0) return td;
    return String(a.room_id || '').localeCompare(String(b.room_id || ''));
  });
}

export function ChatPage({
  roomId,
  aroundId,
  onOpenLightbox,
  showToast,
}: {
  roomId: string | null;
  aroundId: string | null;
  onOpenLightbox: (media: LightboxMedia) => void;
  showToast: ShowToastFn;
}) {
  const [roomFilter, setRoomFilter] = useState<RoomFilterValue>('all');
  const [findQ, setFindQ] = useState('');
  const [debouncedFindQ, setDebouncedFindQ] = useState('');
  const [searchOpen, setSearchOpen] = useState(false);

  const [rooms, setRooms] = useState<RoomSummary[]>([]);
  const [roomTotal, setRoomTotal] = useState<number | null>(null);
  const [roomNextCursor, setRoomNextCursor] = useState<string | null>(null);
  const [loadingMoreRooms, setLoadingMoreRooms] = useState(false);
  const [roomsMoreError, setRoomsMoreError] = useState(false);
  const [dirPeople, setDirPeople] = useState<DirectoryPerson[]>([]);
  const [activeRoomSnap, setActiveRoomSnap] = useState<RoomSummary | null>(null);

  const [messages, setMessages] = useState<WebMessageRow[]>([]);
  const [loadingMsgs, setLoadingMsgs] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [hasOlder, setHasOlder] = useState(true);
  const [hasNewer, setHasNewer] = useState(false);
  const [senderFilter, setSenderFilter] = useState<SenderFilterState | null>(null);
  const [flashId, setFlashId] = useState<number | null>(null);
  const [ocrOpen, setOcrOpen] = useState<Record<string, boolean>>({});

  const [infoOpen, setInfoOpen] = useState(true);
  const [infoDrawerOpen, setInfoDrawerOpen] = useState(false);
  const [infoTab, setInfoTab] = useState<InfoTabValue>('members');

  const [profilePop, setProfilePop] = useState<ProfilePopoverState | null>(null);
  const [detailPop, setDetailPop] = useState<MessageDetailPopoverState | null>(null);
  const [forwardPop, setForwardPop] = useState<ForwardPopoverState | null>(null);

  const listScrollRef = useRef<HTMLDivElement>(null);
  const timelineHandleRef = useRef<ChatTimelineHandle | null>(null);
  const roomsReqSeqRef = useRef(0);
  const loadingMoreRoomsRef = useRef(false);
  const loadingOlderRef = useRef(false);
  const loadingNewerRef = useRef(false);
  const timelineGenRef = useRef(0);
  const olderAbortRef = useRef<AbortController | null>(null);
  const newerAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    const t = setTimeout(() => setDebouncedFindQ(findQ.trim()), findQ ? 140 : 0);
    return () => clearTimeout(t);
  }, [findQ]);

  const roomsUrl = useMemo(() => {
    const p = new URLSearchParams({ limit: String(ROOM_PAGE_SIZE) });
    if (roomFilter === 'pinned') p.set('pinned', '1');
    else if (roomFilter === 'group') p.set('kind', 'group');
    else if (roomFilter === 'biz') p.set('kind', 'biz');
    if (debouncedFindQ) p.set('q', debouncedFindQ);
    return `/api/rooms?${p.toString()}`;
  }, [roomFilter, debouncedFindQ]);

  const roomsQuery = useQuery<RoomsPageResponse>(
    roomsUrl,
    (signal) => apiJson<RoomsPageResponse>(roomsUrl, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const dirUrl = debouncedFindQ
    ? `/api/directory?q=${encodeURIComponent(debouncedFindQ)}&limit=12`
    : null;
  const dirQuery = useQuery<DirectoryResponse>(
    dirUrl,
    (signal) =>
      apiJson<DirectoryResponse>(dirUrl!, { signal }).catch(() => ({ people: [], rooms: [] })),
    { staleTimeMs: 30_000, enabled: Boolean(dirUrl) }
  );

  useEffect(() => {
    const res = roomsQuery.data;
    if (!res) return;
    roomsReqSeqRef.current += 1;
    loadingMoreRoomsRef.current = false;
    setLoadingMoreRooms(false);
    setRoomsMoreError(false);
    const list = res.items || [];
    setRooms(list);
    setRoomTotal(typeof res.total === 'number' ? res.total : list.length);
    setRoomNextCursor(res.next_cursor || null);
    if (listScrollRef.current) listScrollRef.current.scrollTop = 0;
  }, [roomsQuery.data, roomsUrl]);

  useEffect(() => {
    if (!debouncedFindQ) {
      setDirPeople([]);
      return;
    }
    const roomIds = new Set(rooms.map((r) => r.room_id));
    setDirPeople(
      (dirQuery.data?.people || []).filter((pe) => !pe.dm_room_id || !roomIds.has(pe.dm_room_id))
    );
  }, [debouncedFindQ, dirQuery.data, rooms]);

  const matchedRoom = rooms.find((r) => r.room_id === roomId) || null;
  const activeRoom =
    matchedRoom || (activeRoomSnap && activeRoomSnap.room_id === roomId ? activeRoomSnap : null);
  const activeKind = activeRoom?.kind || 'person';
  const activePinned = Boolean(activeRoom?.pinned_ts && activeRoom.pinned_ts > 0);
  const infoTabs = INFO_TABSETS[activeKind] || INFO_TABSETS.person;

  useEffect(() => {
    if (matchedRoom) setActiveRoomSnap(matchedRoom);
  }, [matchedRoom]);

  useEffect(() => {
    const valid = infoTabs.some((t) => t.value === infoTab);
    if (!valid && infoTabs[0]) setInfoTab(infoTabs[0].value);
  }, [activeKind, infoTab, infoTabs]);

  // Load room messages whenever roomId, aroundId, or senderFilter changes (with AbortController).
  useEffect(() => {
    const gen = ++timelineGenRef.current;
    olderAbortRef.current?.abort();
    olderAbortRef.current = null;
    newerAbortRef.current?.abort();
    newerAbortRef.current = null;
    loadingOlderRef.current = false;
    loadingNewerRef.current = false;
    setLoadingOlder(false);

    if (!roomId) {
      setMessages([]);
      setLoadingMsgs(false);
      setHasOlder(false);
      setHasNewer(false);
      return;
    }

    const ctrl = new AbortController();
    setLoadingMsgs(true);
    setMessages([]);
    setHasOlder(false);
    setHasNewer(false);

    const p = new URLSearchParams({ limit: String(MSG_PAGE_SIZE) });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    if (aroundId) p.set('around', String(aroundId));

    apiJson<WebMessageRow[]>(
      `/api/rooms/${encodeURIComponent(roomId)}/messages?${p.toString()}`,
      { signal: ctrl.signal }
    )
      .then((rows) => {
        if (ctrl.signal.aborted || gen !== timelineGenRef.current) return;
        const list = rows || [];
        const anchorId = aroundId ? Number(aroundId) : null;
        if (anchorId) setFlashId(anchorId);
        setMessages(list);
        if (anchorId) {
          if (senderFilter?.handle) {
            setHasOlder(list.length > 0);
            setHasNewer(list.length > 0);
          } else {
            const anchorIdx = list.findIndex((m) => m.id === anchorId);
            if (anchorIdx >= 0) {
              setHasOlder(anchorIdx >= MSG_CONTEXT_HALF);
              setHasNewer(list.length - 1 - anchorIdx >= MSG_CONTEXT_HALF);
            } else {
              setHasOlder(list.length >= MSG_CONTEXT_HALF);
              setHasNewer(list.length >= MSG_CONTEXT_HALF);
            }
          }
        } else {
          setHasOlder(list.length >= MSG_PAGE_SIZE);
          setHasNewer(false);
        }
        setLoadingMsgs(false);
      })
      .catch((err) => {
        if (ctrl.signal.aborted || isAbortError(err) || gen !== timelineGenRef.current) return;
        setMessages([]);
        setLoadingMsgs(false);
        showToast('加载消息失败', 'error');
      });
    return () => {
      ctrl.abort();
      olderAbortRef.current?.abort();
      olderAbortRef.current = null;
      newerAbortRef.current?.abort();
      newerAbortRef.current = null;
    };
  }, [roomId, aroundId, senderFilter?.handle]);

  const loadMoreRooms = async () => {
    if (!roomNextCursor || roomsQuery.loading || loadingMoreRoomsRef.current) return;
    const reqSeq = roomsReqSeqRef.current;
    loadingMoreRoomsRef.current = true;
    setLoadingMoreRooms(true);
    setRoomsMoreError(false);
    try {
      const p = new URLSearchParams({
        limit: String(ROOM_PAGE_SIZE),
        cursor: String(roomNextCursor),
      });
      if (roomFilter === 'pinned') p.set('pinned', '1');
      else if (roomFilter === 'group') p.set('kind', 'group');
      else if (roomFilter === 'biz') p.set('kind', 'biz');
      if (debouncedFindQ) p.set('q', debouncedFindQ);

      const res = await apiJson<RoomsPageResponse>(`/api/rooms?${p.toString()}`);
      if (reqSeq !== roomsReqSeqRef.current) return;
      const freshItems = res.items || [];
      setRooms((prev) => {
        const seen = new Set(prev.map((r) => r.room_id));
        const next = freshItems.filter((r) => !seen.has(r.room_id));
        return [...prev, ...next];
      });
      if (typeof res.total === 'number') setRoomTotal(res.total);
      setRoomNextCursor(res.next_cursor || null);
    } catch {
      if (reqSeq === roomsReqSeqRef.current) setRoomsMoreError(true);
    } finally {
      if (reqSeq === roomsReqSeqRef.current) {
        loadingMoreRoomsRef.current = false;
        setLoadingMoreRooms(false);
      }
    }
  };

  const loadOlder = async () => {
    if (loadingOlderRef.current || loadingOlder || !hasOlder || !roomId || messages.length === 0) {
      return;
    }
    const gen = timelineGenRef.current;
    const reqRoom = roomId;
    const first = messages[0];
    olderAbortRef.current?.abort();
    const ctrl = new AbortController();
    olderAbortRef.current = ctrl;
    loadingOlderRef.current = true;
    setLoadingOlder(true);
    const p = new URLSearchParams({
      limit: String(MSG_PAGE_SIZE),
      before_ts: String(first.sent_ts),
      before_seq: String(first.sort_seq),
      before_id: String(first.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    try {
      const older = await apiJson<WebMessageRow[]>(
        `/api/rooms/${encodeURIComponent(reqRoom)}/messages?${p.toString()}`,
        { signal: ctrl.signal }
      );
      if (ctrl.signal.aborted || gen !== timelineGenRef.current) return;
      if (!older || older.length === 0) {
        setHasOlder(false);
      } else {
        timelineHandleRef.current?.preparePrependAnchor();
        setMessages((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const uniqueOlder = older.filter((m) => !seen.has(m.id));
          return uniqueOlder.length ? [...uniqueOlder, ...prev] : prev;
        });
        if (older.length < MSG_PAGE_SIZE) setHasOlder(false);
      }
    } catch (err) {
      if (ctrl.signal.aborted || isAbortError(err) || gen !== timelineGenRef.current) return;
      showToast('加载更早消息失败', 'error');
    } finally {
      if (olderAbortRef.current === ctrl) olderAbortRef.current = null;
      if (gen === timelineGenRef.current) {
        loadingOlderRef.current = false;
        setLoadingOlder(false);
      }
    }
  };

  const loadNewer = async () => {
    if (loadingNewerRef.current || !hasNewer || !roomId || messages.length === 0) return;
    const gen = timelineGenRef.current;
    const reqRoom = roomId;
    const last = messages[messages.length - 1];
    newerAbortRef.current?.abort();
    const ctrl = new AbortController();
    newerAbortRef.current = ctrl;
    loadingNewerRef.current = true;
    const p = new URLSearchParams({
      limit: String(MSG_PAGE_SIZE),
      after_ts: String(last.sent_ts),
      after_seq: String(last.sort_seq),
      after_id: String(last.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    try {
      const newer = await apiJson<WebMessageRow[]>(
        `/api/rooms/${encodeURIComponent(reqRoom)}/messages?${p.toString()}`,
        { signal: ctrl.signal }
      );
      if (ctrl.signal.aborted || gen !== timelineGenRef.current) return;
      if (!newer || newer.length === 0) {
        setHasNewer(false);
      } else {
        setMessages((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const uniqueNewer = newer.filter((m) => !seen.has(m.id));
          return uniqueNewer.length ? [...prev, ...uniqueNewer] : prev;
        });
        if (newer.length < MSG_PAGE_SIZE) setHasNewer(false);
      }
    } catch (err) {
      if (ctrl.signal.aborted || isAbortError(err) || gen !== timelineGenRef.current) return;
      showToast('加载更新消息失败', 'error');
    } finally {
      if (newerAbortRef.current === ctrl) newerAbortRef.current = null;
      if (gen === timelineGenRef.current) {
        loadingNewerRef.current = false;
      }
    }
  };

  const openRoom = useCallback(
    (rid: string, around: number | null = null) => {
      setSenderFilter(null);
      if (
        around != null &&
        rid === roomId &&
        aroundId != null &&
        String(around) === aroundId &&
        timelineHandleRef.current?.scrollToMessage(around)
      ) {
        setFlashId(null);
        requestAnimationFrame(() => setFlashId(around));
        return;
      }
      navigate(`/chat/${encodeURIComponent(rid)}${around ? `?around=${around}` : ''}`);
    },
    [roomId, aroundId]
  );

  const toggleRoomPin = async (
    targetRoom: Pick<RoomSummary, 'room_id' | 'pinned_ts'> & Partial<RoomSummary>,
    e?: JSX.TargetedMouseEvent<HTMLButtonElement>
  ) => {
    if (e) {
      e.preventDefault();
      e.stopPropagation();
    }
    if (!targetRoom?.room_id) return;
    const rid = targetRoom.room_id;
    const nextPinned = !(targetRoom.pinned_ts && targetRoom.pinned_ts > 0);
    const optimisticTs = nextPinned ? Math.floor(Date.now() / 1000) : null;

    setRooms((prev) => {
      if (!nextPinned && roomFilter === 'pinned') {
        return prev.filter((r) => r.room_id !== rid);
      }
      return sortRoomsByPinnedAndLatest(
        prev.map((r) => (r.room_id === rid ? { ...r, pinned_ts: optimisticTs } : r))
      );
    });
    if (!nextPinned && roomFilter === 'pinned') {
      setRoomTotal((t) => (typeof t === 'number' ? Math.max(0, t - 1) : t));
    }
    if (activeRoomSnap?.room_id === rid) {
      setActiveRoomSnap((prev) => (prev ? { ...prev, pinned_ts: optimisticTs } : prev));
    }

    try {
      const res = await apiPost<RoomPinResponse>(`/api/rooms/${encodeURIComponent(rid)}/pin`, {
        pinned: nextPinned,
      });
      const confirmedTs = res?.pinned_ts ?? null;
      setRooms((prev) =>
        sortRoomsByPinnedAndLatest(
          prev.map((r) => (r.room_id === rid ? { ...r, pinned_ts: confirmedTs } : r))
        )
      );
      if (activeRoomSnap?.room_id === rid) {
        setActiveRoomSnap((prev) => (prev ? { ...prev, pinned_ts: confirmedTs } : prev));
      }
      // Evict stale `/api/rooms` cache pages silently so switching tabs fetches fresh ordering
      // without clobbering the optimistic list or resetting sidebar scroll position.
      queryClient.evict('/api/rooms');
      showToast(nextPinned ? '已置顶会话' : '已取消置顶', 'success');
    } catch {
      setRooms((prev) => {
        const exists = prev.some((r) => r.room_id === rid);
        if (!exists && !nextPinned && roomFilter === 'pinned' && 'title' in targetRoom) {
          return sortRoomsByPinnedAndLatest([targetRoom as RoomSummary, ...prev]);
        }
        return sortRoomsByPinnedAndLatest(
          prev.map((r) => (r.room_id === rid ? { ...r, pinned_ts: targetRoom.pinned_ts } : r))
        );
      });
      if (!nextPinned && roomFilter === 'pinned') {
        setRoomTotal((t) => (typeof t === 'number' ? t + 1 : t));
      }
      if (activeRoomSnap?.room_id === rid) {
        setActiveRoomSnap((prev) =>
          prev ? { ...prev, pinned_ts: targetRoom.pinned_ts } : prev
        );
      }
      showToast('置顶状态更新失败', 'error');
    }
  };

  const jumpToMessage = useCallback(
    (targetId: number) => {
      if (!targetId) return;
      if (timelineHandleRef.current?.scrollToMessage(targetId)) {
        setFlashId(null);
        requestAnimationFrame(() => setFlashId(targetId));
      } else if (roomId) {
        openRoom(roomId, targetId);
      }
    },
    [roomId, openRoom]
  );

  const handleToggleOcr = useCallback((key: string) => {
    setOcrOpen((prev) => ({ ...prev, [key]: !prev[key] }));
  }, []);

  const handleOpenProfile = useCallback((handle: string, rect: AnchorRect) => {
    setProfilePop({ handle, rect });
  }, []);

  const handleOpenDetail = useCallback((message: WebMessageRow, rect: AnchorRect) => {
    setDetailPop({ message, rect });
  }, []);

  const handleOpenForward = useCallback(
    (
      title: string,
      items: ForwardItem[],
      rect: AnchorRect,
      attachments: AttachmentRow[],
      messageId: number
    ) => {
      setForwardPop({ title, items, rect, attachments, messageId });
    },
    []
  );

  return (
    <div class={`chat-layout ${roomId ? 'has-room' : ''}`}>
      <RoomListSidebar
        roomId={roomId}
        roomFilter={roomFilter}
        onChangeFilter={setRoomFilter}
        findQ={findQ}
        onChangeFindQ={setFindQ}
        searchOpen={searchOpen}
        onChangeSearchOpen={setSearchOpen}
        rooms={rooms}
        roomTotal={roomTotal}
        roomNextCursor={roomNextCursor}
        loadingRooms={roomsQuery.isFetching}
        loadingMoreRooms={loadingMoreRooms}
        roomsMoreError={roomsMoreError}
        dirPeople={dirPeople}
        listScrollRef={listScrollRef}
        onOpenRoom={(rid) => openRoom(rid)}
        onTogglePin={(r, e) => void toggleRoomPin(r, e)}
        onLoadMoreRooms={() => void loadMoreRooms()}
        onOpenProfile={(handle, rect) => setProfilePop({ handle, rect })}
      />

      <main class="chat-main-pane">
        {!roomId ? (
          <EmptyState icon={MessageSquare} text="选择一个会话" />
        ) : (
          <>
            <ChatHeader
              roomId={roomId}
              activeRoom={activeRoom}
              messageCount={messages.length}
              activePinned={activePinned}
              infoOpen={infoOpen}
              infoTab={infoTab}
              senderFilter={senderFilter}
              onOpenProfile={(handle, rect) => setProfilePop({ handle, rect })}
              onTogglePin={() =>
                void toggleRoomPin(activeRoom || { room_id: roomId, pinned_ts: null })
              }
              onOpenMembers={() => {
                setInfoTab('members');
                if (window.innerWidth <= 1180) setInfoDrawerOpen(true);
                else setInfoOpen(true);
              }}
              onToggleInfo={() => {
                if (window.innerWidth <= 1180) setInfoDrawerOpen((v) => !v);
                else setInfoOpen((v) => !v);
              }}
              onClearSenderFilter={() => setSenderFilter(null)}
            />

            <ChatTimeline
              roomId={roomId}
              isGroup={activeKind === 'group' || isGroupRoomId(roomId)}
              aroundId={aroundId}
              senderFilterHandle={senderFilter?.handle ?? null}
              messages={messages}
              loadingMsgs={loadingMsgs}
              loadingOlder={loadingOlder}
              hasNewer={hasNewer}
              flashId={flashId}
              ocrOpen={ocrOpen}
              handleRef={timelineHandleRef}
              onLoadOlder={() => void loadOlder()}
              onLoadNewer={() => void loadNewer()}
              onToggleOcr={handleToggleOcr}
              onOpenLightbox={onOpenLightbox}
              onOpenProfile={handleOpenProfile}
              onOpenDetail={handleOpenDetail}
              onOpenForward={handleOpenForward}
              onJumpToMessage={jumpToMessage}
            />
          </>
        )}
      </main>

      {roomId && (
        <RoomMediaDrawer
          roomId={roomId}
          activeRoom={activeRoom}
          activeKind={activeKind}
          loadingRooms={roomsQuery.loading}
          infoOpen={infoOpen}
          infoDrawerOpen={infoDrawerOpen}
          infoTab={infoTab}
          onChangeTab={setInfoTab}
          onCloseDrawer={() => setInfoDrawerOpen(false)}
          onOpenRoomAt={(rid, mid) => openRoom(rid, mid)}
          onOpenProfile={(handle, rect) => setProfilePop({ handle, rect })}
          onOpenLightbox={onOpenLightbox}
        />
      )}

      {profilePop && (
        <ProfilePopover
          handle={profilePop.handle}
          roomContext={roomId}
          anchorRect={profilePop.rect}
          onClose={() => setProfilePop(null)}
          onFilterSender={(h, name) => setSenderFilter({ handle: h, name })}
          onOpenChat={(rid) => openRoom(rid)}
        />
      )}

      {detailPop && (
        <MessageDetailPopover
          message={detailPop.message}
          anchorRect={detailPop.rect}
          onClose={() => setDetailPop(null)}
          showToast={showToast}
          onUpdated={(updated) =>
            setMessages((prev) => prev.map((m) => (m.id === updated.id ? updated : m)))
          }
        />
      )}

      {forwardPop && roomId && (
        <ForwardPopover
          title={forwardPop.title}
          items={forwardPop.items}
          attachments={forwardPop.attachments}
          roomId={roomId}
          messageId={forwardPop.messageId}
          anchorRect={forwardPop.rect}
          onClose={() => setForwardPop(null)}
          onOpenLightbox={onOpenLightbox}
        />
      )}
    </div>
  );
}
