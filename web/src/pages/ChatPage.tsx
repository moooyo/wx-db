import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Button,
  ContextMenu,
  Page,
  Popup,
  Toolbar,
  at,
  fail,
  place as placeToaster,
  say,
  type Act,
  type At,
  type Tool,
} from '../glass/ui';
import { useFit } from '../hooks/useFit';
import { glide, thumbIn } from '../hooks/useGlide';
import {
  apiJson,
  apiPost,
  copyText,
  dayToLocalUnixStart,
  fmtDateKey,
  fmtFullDate,
  fmtFullDateTime,
  fmtMonthKey,
  isPlayableVideo,
  navigate,
  parseJsonSafe,
  prefersReducedMotion,
  qs,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { queryClient, useQuery } from '../lib/query';
import type {
  AnchorRect,
  AttachmentRow,
  ContactProfile,
  ForwardItem,
  LightboxMedia,
  RoomMediaPage,
  RoomMemberRow,
  RoomPinResponse,
  RoomSummary,
  SenderFilterState,
  WebMessageRow,
} from '../lib/ui-types';
import { ForwardContent } from '../components/ForwardContent';
import { Note } from '../components/Note';
import { Person, type PersonAction } from '../components/Person';
import { MEDIA_PLACEHOLDERS } from '../components/RichMessages';
import { ChatTimeline } from './chat/ChatTimeline';
import { RoomCalendar } from './chat/RoomCalendar';
import { RoomListSidebar } from './chat/RoomListSidebar';
import { RoomMediaDrawer } from './chat/RoomMediaDrawer';

export interface ChatPageProps {
  roomId: string | null;
  aroundId: string | null;
  onOpenViewer: (media: LightboxMedia) => void;
  onToastLiftChange: (lift: number) => void;
  onRetryLink: () => void;
  isOffline: boolean;
}

const PAGE_LIMIT = 60;
const FAR_MAX_INT = 9_000_000_000_000;
const SCROLL_AT_BOTTOM = -1;

interface CachedRoomWindow {
  messages: WebMessageRow[];
  hasOlder: boolean;
  hasNewer: boolean;
}

// In-memory cache of last loaded timeline window per (room, sender) so previously visited
// rooms stay readable offline and preserve scrolled-up history when navigating back.
const roomMessageCache = new Map<string, CachedRoomWindow>();

function roomCacheKey(rid: string, sender: string | null | undefined): string {
  return `${rid}::${sender || ''}`;
}

function getSavedSenderFilter(rid: string | null, around: string | null): SenderFilterState | null {
  if (!rid || around) return null;
  return getPageState<SenderFilterState | null>(`chat:senderFilter:${rid}`) ?? null;
}

type PendingScroll =
  | { kind: 'bottom' }
  | { kind: 'top'; top: number }
  | { kind: 'msg'; id: number; ratio: number }
  | { kind: 'day'; id: number }
  | { kind: 'keep'; anchorId: number; anchorOffset: number; prevHeight: number; prevTop: number };

type ChatPopupState =
  | {
      kind: 'person';
      handle: string;
      fallbackName?: string;
      knownMember: boolean;
      fromHeader: boolean;
      at: At;
      side: 'right' | 'bottom';
    }
  | {
      kind: 'room';
      fromHeader: boolean;
      at: At;
      side: 'right' | 'bottom';
    }
  | {
      kind: 'note';
      message: WebMessageRow;
      at: At;
    }
  | {
      kind: 'forward';
      title: string;
      items: ForwardItem[];
      attachments: AttachmentRow[];
      messageId: number;
      at: At;
    };

export function ChatPage({
  roomId,
  aroundId,
  onOpenViewer,
  onToastLiftChange,
  onRetryLink,
  isOffline,
}: ChatPageProps) {
  const timelineRef = useRef<HTMLDivElement>(null);
  const drawerScrRef = useRef<HTMLDivElement>(null);
  const flipPrepRef = useRef<(() => void) | null>(null);
  const confirmedPinsRef = useRef<Set<string>>(new Set());
  const viewerSeqRef = useRef(0);

  const [infoOpen, setInfoOpen] = useState<boolean>(() => {
    const saved = getPageState<boolean>('chat:infoOpen');
    if (saved !== undefined) return saved;
    return typeof window !== 'undefined' ? window.innerWidth > 1180 : true;
  });
  const [movedSide, setMovedSide] = useState(false);

  const { nar, pageRef } = useFit((isNar) => {
    setInfoOpen(!isNar);
  });

  const [roomsCache, setRoomsCache] = useState<RoomSummary[]>([]);
  const [pinOverrides, setPinOverrides] = useState<Record<string, number | null>>({});
  const [activeRoom, setActiveRoom] = useState<RoomSummary | null>(null);
  const [senderFilter, setSenderFilter] = useState<SenderFilterState | null>(() =>
    getSavedSenderFilter(roomId, aroundId)
  );
  const [messages, setMessages] = useState<WebMessageRow[]>(() => {
    if (!roomId || aroundId) return [];
    const saved = getSavedSenderFilter(roomId, aroundId);
    return roomMessageCache.get(roomCacheKey(roomId, saved?.handle))?.messages || [];
  });
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [olderError, setOlderError] = useState(false);
  const [loadingNewer, setLoadingNewer] = useState(false);
  const [newerError, setNewerError] = useState(false);
  const [hasOlder, setHasOlder] = useState<boolean>(() => {
    if (!roomId || aroundId) return true;
    const saved = getSavedSenderFilter(roomId, aroundId);
    return roomMessageCache.get(roomCacheKey(roomId, saved?.handle))?.hasOlder ?? true;
  });
  const [hasNewer, setHasNewer] = useState<boolean>(() => {
    if (!roomId || aroundId) return false;
    const saved = getSavedSenderFilter(roomId, aroundId);
    return roomMessageCache.get(roomCacheKey(roomId, saved?.handle))?.hasNewer ?? false;
  });
  const [awayFromBottom, setAwayFromBottom] = useState(false);

  const [calendarOpen, setCalendarOpen] = useState(false);
  const [visibleDay, setVisibleDay] = useState<string | null>(null);
  const [visibleYm, setVisibleYm] = useState<string>(() => fmtMonthKey(Date.now() / 1000));
  const [visibleDateLabel, setVisibleDateLabel] = useState<string>('');
  const [jumpKey, setJumpKey] = useState(0);
  const [jumpDirY, setJumpDirY] = useState('22px');
  const [flashMsgId, setFlashMsgId] = useState<number | null>(null);
  const [ocrOpen, setOcrOpen] = useState<Record<string, boolean>>({});
  const [loadedProfile, setLoadedProfile] = useState<ContactProfile | null>(null);
  const [scrollNonce, setScrollNonce] = useState(0);

  const [menu, setMenu] = useState<{ at: At; items: Act[] } | null>(null);
  const [pop, setPop] = useState<ChatPopupState | null>(null);

  const reqSeqRef = useRef(0);
  const flashTimerRef = useRef<number | null>(null);
  const pinnedToBottomRef = useRef(true);
  const scrollingToBottomRef = useRef(0);
  const settledRoomRef = useRef<string | null>(null);
  const messagesRef = useRef(messages);
  messagesRef.current = messages;
  const hasOlderRef = useRef(hasOlder);
  hasOlderRef.current = hasOlder;
  const hasNewerRef = useRef(hasNewer);
  hasNewerRef.current = hasNewer;
  const visibleDayRef = useRef(visibleDay);
  visibleDayRef.current = visibleDay;
  const visibleDateLabelRef = useRef(visibleDateLabel);
  visibleDateLabelRef.current = visibleDateLabel;
  const pendingScrollRef = useRef<PendingScroll | null>(null);

  const scheduleScroll = useCallback((pend: PendingScroll) => {
    pendingScrollRef.current = pend;
    setScrollNonce((n) => n + 1);
  }, []);

  // Re-center active toasts whenever the right side panel toggles or chat layout shifts (SH-08).
  useEffect(() => {
    placeToaster();
    const timer = window.setTimeout(() => placeToaster(), 360);
    return () => window.clearTimeout(timer);
  }, [infoOpen, roomId, loadError]);

  // Report toast lift when "回到最新" pill is visible
  const showBackToLatest = Boolean(roomId && !loadError && (awayFromBottom || hasNewer));
  useEffect(() => {
    onToastLiftChange(showBackToLatest ? 52 : 0);
  }, [showBackToLatest, onToastLiftChange]);

  const handleRegisterFlipPrep = useCallback((fn: () => void) => {
    flipPrepRef.current = fn;
  }, []);

  const handleTogglePin = useCallback(
    async (room: RoomSummary) => {
      const rid = room.room_id;
      const prevTs = rid in pinOverrides ? pinOverrides[rid] : room.pinned_ts;
      const nextPinned = !((prevTs || 0) > 0);
      const optimisticTs = nextPinned ? Math.floor(Date.now() / 1000) : null;

      confirmedPinsRef.current.delete(rid);
      flipPrepRef.current?.();
      setPinOverrides((prev) => ({ ...prev, [rid]: optimisticTs }));
      setActiveRoom((prev) =>
        prev && prev.room_id === rid ? { ...prev, pinned_ts: optimisticTs } : prev
      );

      try {
        const res = await apiPost<RoomPinResponse>(
          `/api/rooms/${encodeURIComponent(rid)}/pin`,
          { pinned: nextPinned }
        );
        confirmedPinsRef.current.add(rid);
        setPinOverrides((prev) => ({ ...prev, [rid]: res.pinned_ts }));
        setActiveRoom((prev) =>
          prev && prev.room_id === rid ? { ...prev, pinned_ts: res.pinned_ts } : prev
        );
        queryClient.invalidate('/api/rooms');
      } catch {
        flipPrepRef.current?.();
        setPinOverrides((prev) => {
          const copy = { ...prev };
          delete copy[rid];
          return copy;
        });
        setActiveRoom((prev) =>
          prev && prev.room_id === rid ? { ...prev, pinned_ts: prevTs ?? null } : prev
        );
        fail('没有置顶', () => void handleTogglePin(room));
      }
    },
    [pinOverrides]
  );

  const handleRoomsLoaded = useCallback(
    (list: RoomSummary[], rawItems: RoomSummary[]) => {
      setRoomsCache(list);
      if (confirmedPinsRef.current.size > 0 && rawItems.length > 0) {
        const byId = new Map(rawItems.map((r) => [r.room_id, r.pinned_ts || null]));
        setPinOverrides((prev) => {
          let changed = false;
          const next = { ...prev };
          for (const rid of Object.keys(prev)) {
            if (
              confirmedPinsRef.current.has(rid) &&
              byId.has(rid) &&
              byId.get(rid) === (prev[rid] || null)
            ) {
              delete next[rid];
              confirmedPinsRef.current.delete(rid);
              changed = true;
            }
          }
          return changed ? next : prev;
        });
      }
      if (!roomId && list.length > 0 && typeof window !== 'undefined' && window.innerWidth > 760) {
        const last = getPageState<string>('chat:lastRoomId');
        const target = list.find((r) => r.room_id === last) || list[0];
        if (target) {
          setActiveRoom(target);
          navigate(`/chat/${encodeURIComponent(target.room_id)}`, { replace: true });
        }
      }
    },
    [roomId]
  );

  useEffect(() => {
    if (!roomId) {
      setActiveRoom(null);
      return;
    }
    savePageState('chat:lastRoomId', roomId);
    const found = roomsCache.find((r) => r.room_id === roomId);
    if (found) {
      setActiveRoom(found);
      return;
    }
    let alive = true;
    apiJson<{ items: RoomSummary[] }>(`/api/rooms${qs({ q: roomId, limit: 10 })}`)
      .then((res) => {
        if (!alive) return;
        const exact = (res.items || []).find((r) => r.room_id === roomId);
        if (exact) setActiveRoom(exact);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [roomId, roomsCache]);

  const triggerFlash = useCallback((id: number) => {
    if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    setFlashMsgId(id);
    flashTimerRef.current = window.setTimeout(() => setFlashMsgId(null), 2200);
  }, []);

  useEffect(() => {
    return () => {
      if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    };
  }, []);

  const updateDateFromMessages = useCallback(
    (rows: WebMessageRow[], atBottom: boolean, targetId?: number | null) => {
      const pick =
        (targetId != null ? rows.find((m) => m.id === targetId) : undefined) ||
        (atBottom ? rows[rows.length - 1] : rows[0]);
      if (!pick) return;
      setVisibleDay(fmtDateKey(pick.sent_ts));
      setVisibleYm(fmtMonthKey(pick.sent_ts));
      setVisibleDateLabel(fmtFullDate(pick.sent_ts));
    },
    []
  );

  const syncVisibleDateFromScroll = useCallback(
    (sc: HTMLElement, rows: WebMessageRow[], atBottom: boolean) => {
      if (atBottom && rows.length > 0) {
        const latest = rows[rows.length - 1];
        const latestDay = fmtDateKey(latest.sent_ts);
        if (latestDay !== visibleDayRef.current || !visibleDateLabelRef.current) {
          setVisibleDay(latestDay);
          setVisibleYm(fmtMonthKey(latest.sent_ts));
          setVisibleDateLabel(fmtFullDate(latest.sent_ts));
        }
        return;
      }
      const top = sc.getBoundingClientRect().top;
      const anchors = sc.querySelectorAll<HTMLElement>('[data-day]');
      let foundDay: string | null = null;
      let foundYm: string | null = null;
      let foundTs = 0;
      for (let i = 0; i < anchors.length; i++) {
        const a = anchors[i];
        if (a.getBoundingClientRect().top - top <= 150) {
          foundDay = a.dataset.day || null;
          foundYm = a.dataset.ym || null;
          foundTs = Number(a.dataset.ts || 0);
        } else {
          break;
        }
      }
      if (!foundDay && anchors.length > 0) {
        foundDay = anchors[0].dataset.day || null;
        foundYm = anchors[0].dataset.ym || null;
        foundTs = Number(anchors[0].dataset.ts || 0);
      }
      if (foundDay && (foundDay !== visibleDayRef.current || !visibleDateLabelRef.current)) {
        setVisibleDay(foundDay);
        if (foundYm) setVisibleYm(foundYm);
        if (foundTs) setVisibleDateLabel(fmtFullDate(foundTs));
      }
    },
    []
  );

  const aroundIdRef = useRef<string | null>(aroundId);
  aroundIdRef.current = aroundId;

  const persistTimelineScroll = useCallback((rid: string | null, atBottom: boolean, top: number) => {
    if (!rid) return;
    savePageState(`chat:tl:end:${rid}`, atBottom);
    saveScroll(`chat:tl:${rid}`, atBottom ? SCROLL_AT_BOTTOM : top);
  }, []);

  const saveCurrentTimelineScroll = useCallback(
    (rid: string | null) => {
      if (!rid || settledRoomRef.current !== rid || aroundIdRef.current) return;
      const sc = timelineRef.current;
      if (!sc || pendingScrollRef.current) return;
      const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
      const atBottom = !hasNewerRef.current && distBottom <= 48;
      persistTimelineScroll(rid, atBottom, sc.scrollTop);
    },
    [persistTimelineScroll]
  );

  // Persist timeline scroll before switching rooms or leaving ChatPage.
  useLayoutEffect(() => {
    return () => {
      saveCurrentTimelineScroll(roomId);
    };
  }, [roomId, saveCurrentTimelineScroll]);

  const applySenderFilter = useCallback(
    (next: SenderFilterState | null) => {
      if (roomId) {
        savePageState(`chat:senderFilter:${roomId}`, next);
        persistTimelineScroll(roomId, true, SCROLL_AT_BOTTOM);
      }
      setSenderFilter(next);
    },
    [roomId, persistTimelineScroll]
  );

  const loadRoomWindow = useCallback(
    async (
      targetRoomId: string,
      opts: {
        around?: number | null;
        sender?: string | null;
        jump?: boolean;
        jumpDir?: 'up' | 'down';
        restoreScroll?: boolean;
        forceLatest?: boolean;
      } = {}
    ) => {
      const seq = ++reqSeqRef.current;
      scrollingToBottomRef.current = 0;
      const cacheKey = roomCacheKey(targetRoomId, opts.sender);
      const cached = !opts.around ? roomMessageCache.get(cacheKey) : undefined;
      const savedEnd = getPageState<boolean>(`chat:tl:end:${targetRoomId}`);
      const savedTop = getSavedScroll(`chat:tl:${targetRoomId}`);
      const shouldRestoreTop = Boolean(
        opts.restoreScroll &&
          !opts.around &&
          !opts.forceLatest &&
          savedEnd === false &&
          savedTop >= 0
      );

      // Returning to a room with a saved non-bottom scroll offset and a cached message window:
      // restore the exact window and scroll offset immediately without clobbering with latest-60.
      if (shouldRestoreTop && cached && cached.messages.length > 0) {
        setMessages(cached.messages);
        setHasOlder(cached.hasOlder);
        setHasNewer(cached.hasNewer);
        hasOlderRef.current = cached.hasOlder;
        hasNewerRef.current = cached.hasNewer;
        setLoadError(false);
        setLoading(false);
        setLoadingOlder(false);
        setOlderError(false);
        setLoadingNewer(false);
        setNewerError(false);
        scheduleScroll({ kind: 'top', top: savedTop });
        return;
      }

      const usableLatestCache =
        cached && cached.messages.length > 0 && !cached.hasNewer && !opts.forceLatest
          ? cached
          : undefined;

      if (usableLatestCache) {
        setMessages(usableLatestCache.messages);
        setHasOlder(usableLatestCache.hasOlder);
        setHasNewer(false);
        hasOlderRef.current = usableLatestCache.hasOlder;
        hasNewerRef.current = false;
        setAwayFromBottom(false);
        setLoadError(false);
        setLoading(false);
        scheduleScroll({ kind: 'bottom' });
        updateDateFromMessages(usableLatestCache.messages, true);
      } else {
        setMessages([]);
        setVisibleDateLabel('');
        setVisibleDay(null);
        setHasOlder(true);
        setHasNewer(false);
        hasOlderRef.current = true;
        hasNewerRef.current = false;
        setAwayFromBottom(false);
        setLoading(true);
        setLoadError(false);
      }
      setLoadingOlder(false);
      setOlderError(false);
      setLoadingNewer(false);
      setNewerError(false);

      try {
        const rows = await apiJson<WebMessageRow[]>(
          `/api/rooms/${encodeURIComponent(targetRoomId)}/messages${qs({
            around: opts.around ?? undefined,
            sender: opts.sender ?? undefined,
            limit: PAGE_LIMIT,
          })}`
        );
        if (seq !== reqSeqRef.current) return;
        // If user already scrolled away from bottom while background refresh was in flight, keep their position.
        if (usableLatestCache && !pinnedToBottomRef.current) return;

        const list = Array.isArray(rows) ? rows : [];
        const nextHasOlder = list.length >= Math.floor(PAGE_LIMIT * 0.5);
        const nextHasNewer = Boolean(opts.around);

        if (opts.around) {
          scheduleScroll({ kind: 'msg', id: opts.around, ratio: 0.34 });
          setHasNewer(true);
          hasNewerRef.current = true;
          setAwayFromBottom(true);
          triggerFlash(opts.around);
        } else if (shouldRestoreTop) {
          scheduleScroll({ kind: 'top', top: savedTop });
          setHasNewer(false);
          hasNewerRef.current = false;
        } else {
          scheduleScroll({ kind: 'bottom' });
          setHasNewer(false);
          hasNewerRef.current = false;
          setAwayFromBottom(false);
          persistTimelineScroll(targetRoomId, true, SCROLL_AT_BOTTOM);
        }
        setHasOlder(nextHasOlder);
        hasOlderRef.current = nextHasOlder;
        // Do not overwrite the room's base latest/browse cache with transient `?around=` slices.
        if (!opts.around) {
          roomMessageCache.set(cacheKey, {
            messages: list,
            hasOlder: nextHasOlder,
            hasNewer: nextHasNewer,
          });
        }
        if (opts.jump) {
          setJumpDirY(opts.jumpDir === 'up' ? '-22px' : '22px');
          setJumpKey((k) => k + 1);
        }
        setLoadError(false);
        setMessages(list);
        if (!shouldRestoreTop) {
          updateDateFromMessages(list, !opts.around, opts.around);
        }
      } catch {
        if (seq === reqSeqRef.current && !usableLatestCache) {
          setMessages([]);
          setLoadError(true);
        }
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [persistTimelineScroll, scheduleScroll, triggerFlash, updateDateFromMessages]
  );

  // Track roomId / aroundId / senderFilter transitions atomically without racing or double-fetching.
  const prevRoomRef = useRef<string | null>(roomId);
  const prevAroundRef = useRef<string | null>(aroundId);
  const prevSenderRef = useRef<string | null>(senderFilter?.handle ?? null);
  const skipNextFilterReloadRef = useRef(false);
  const jumpNextLoadRef = useRef<{
    jump: boolean;
    jumpDir?: 'up' | 'down';
    forceLatest?: boolean;
  } | null>(null);

  useEffect(() => {
    const roomChanged = prevRoomRef.current !== roomId;
    const aroundChanged = prevAroundRef.current !== aroundId;
    const curSenderHandle = senderFilter?.handle ?? null;
    const senderChanged = prevSenderRef.current !== curSenderHandle;
    prevRoomRef.current = roomId;
    prevAroundRef.current = aroundId;
    prevSenderRef.current = curSenderHandle;

    if (!roomChanged && !aroundChanged && skipNextFilterReloadRef.current) {
      skipNextFilterReloadRef.current = false;
      return;
    }

    setCalendarOpen(false);
    setMenu(null);
    setPop(null);
    setLoadedProfile(null);

    if (!roomId) {
      settledRoomRef.current = null;
      setMessages([]);
      setVisibleDateLabel('');
      setVisibleDay(null);
      setLoading(false);
      setLoadError(false);
      return;
    }

    const anchor = aroundId && /^\d+$/.test(aroundId) ? Number(aroundId) : null;
    let effectiveSender: string | null = curSenderHandle;

    if (roomChanged) {
      settledRoomRef.current = null;
      setVisibleDateLabel('');
      setVisibleDay(null);
      const nextFilter = getSavedSenderFilter(roomId, aroundId);
      effectiveSender = nextFilter?.handle ?? null;
      if (effectiveSender !== curSenderHandle) {
        skipNextFilterReloadRef.current = true;
        prevSenderRef.current = effectiveSender;
        setSenderFilter(nextFilter);
      }
    } else if (aroundChanged && anchor != null && senderFilter) {
      // Jumping via URL `around` clears any active sender filter so target message is always visible.
      effectiveSender = null;
      skipNextFilterReloadRef.current = true;
      prevSenderRef.current = null;
      savePageState(`chat:senderFilter:${roomId}`, null);
      setSenderFilter(null);
    }

    const filterOnlyChanged = !roomChanged && !aroundChanged && senderChanged;
    const nextJump = jumpNextLoadRef.current;
    jumpNextLoadRef.current = null;
    const targetAnchor = filterOnlyChanged ? null : anchor;

    void loadRoomWindow(roomId, {
      around: targetAnchor,
      sender: effectiveSender,
      jump: nextJump ? nextJump.jump : Boolean(targetAnchor),
      jumpDir: nextJump?.jumpDir,
      forceLatest: nextJump?.forceLatest,
      restoreScroll: !filterOnlyChanged && !targetAnchor && !nextJump?.forceLatest,
    });
  }, [roomId, aroundId, senderFilter?.handle, loadRoomWindow]);

  // Auto-refetch failed room when server reconnects
  const wasOfflineRef = useRef(isOffline);
  useEffect(() => {
    if (wasOfflineRef.current && !isOffline && loadError && roomId) {
      const anchor = aroundId && /^\d+$/.test(aroundId) ? Number(aroundId) : null;
      void loadRoomWindow(roomId, { around: anchor, sender: senderFilter?.handle ?? null });
    }
    wasOfflineRef.current = isOffline;
  }, [isOffline, loadError, roomId, aroundId, senderFilter?.handle, loadRoomWindow]);

  // Keep latest message pinned at bottom on viewport resize or image load (spec/01-chat.md)
  useEffect(() => {
    const sc = timelineRef.current;
    if (!sc) return;
    const cancelScrollToBottom = () => {
      scrollingToBottomRef.current = 0;
    };
    sc.addEventListener('wheel', cancelScrollToBottom, { passive: true });
    sc.addEventListener('touchstart', cancelScrollToBottom, { passive: true });
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(() => {
        if (pinnedToBottomRef.current && !pendingScrollRef.current) {
          sc.scrollTop = sc.scrollHeight;
        }
      });
      ro.observe(sc);
      if (sc.firstElementChild) ro.observe(sc.firstElementChild);
    }
    return () => {
      sc.removeEventListener('wheel', cancelScrollToBottom);
      sc.removeEventListener('touchstart', cancelScrollToBottom);
      ro?.disconnect();
    };
  }, [roomId, messages.length > 0]);

  useLayoutEffect(() => {
    const sc = timelineRef.current;
    const pend = pendingScrollRef.current;
    if (!sc || !pend) return;
    pendingScrollRef.current = null;
    settledRoomRef.current = roomId;

    if (pend.kind === 'bottom') {
      pinnedToBottomRef.current = true;
      sc.scrollTop = sc.scrollHeight;
      persistTimelineScroll(roomId, true, SCROLL_AT_BOTTOM);
      return;
    }
    if (pend.kind === 'top') {
      const maxTop = Math.max(0, sc.scrollHeight - sc.clientHeight);
      sc.scrollTop = Math.min(pend.top, maxTop);
      const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
      const atBottom = !hasNewerRef.current && distBottom <= 48;
      pinnedToBottomRef.current = atBottom;
      setAwayFromBottom(hasNewerRef.current || distBottom > 220);
      syncVisibleDateFromScroll(sc, messages, atBottom);
      return;
    }
    pinnedToBottomRef.current = false;
    if (pend.kind === 'msg') {
      const el = sc.querySelector<HTMLElement>(`[data-mid="${pend.id}"]`);
      if (el) {
        sc.scrollTop +=
          el.getBoundingClientRect().top -
          sc.getBoundingClientRect().top -
          sc.clientHeight * pend.ratio;
      }
      if (!aroundId) {
        persistTimelineScroll(roomId, false, sc.scrollTop);
      }
      return;
    }
    if (pend.kind === 'day') {
      const el = sc.querySelector<HTMLElement>(`[data-mid="${pend.id}"]`);
      if (el) {
        sc.scrollTop += el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 68;
      }
      persistTimelineScroll(roomId, false, sc.scrollTop);
      return;
    }
    if (pend.kind === 'keep') {
      const el = sc.querySelector<HTMLElement>(`[data-mid="${pend.anchorId}"]`);
      if (el) {
        sc.scrollTop +=
          el.getBoundingClientRect().top - sc.getBoundingClientRect().top - pend.anchorOffset;
      } else {
        sc.scrollTop = pend.prevTop + (sc.scrollHeight - pend.prevHeight);
      }
      const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
      const atBottom = !hasNewerRef.current && distBottom <= 48;
      if (!aroundIdRef.current) {
        persistTimelineScroll(roomId, atBottom, sc.scrollTop);
      }
    }
  }, [messages, scrollNonce, loading, roomId, aroundId, persistTimelineScroll, syncVisibleDateFromScroll]);

  const handlePickCalendarDay = useCallback(
    async (ym: string, d: number) => {
      if (!roomId) return;
      const ymd = `${ym}-${String(d).padStart(2, '0')}`;
      setCalendarOpen(false);
      const dayStart = dayToLocalUnixStart(ymd);
      if (dayStart == null) return;
      const seq = ++reqSeqRef.current;
      const dir = ymd > (visibleDay || '') ? 'down' : 'up';
      setLoading(true);
      if (senderFilter) {
        skipNextFilterReloadRef.current = true;
        prevSenderRef.current = null;
        savePageState(`chat:senderFilter:${roomId}`, null);
        setSenderFilter(null);
      }
      try {
        const afterRows = await apiJson<WebMessageRow[]>(
          `/api/rooms/${encodeURIComponent(roomId)}/messages${qs({
            after_ts: dayStart - 1,
            after_seq: FAR_MAX_INT,
            after_id: FAR_MAX_INT,
            limit: PAGE_LIMIT,
          })}`
        );
        if (seq !== reqSeqRef.current) return;
        const firstTarget = afterRows[0];
        if (!firstTarget) {
          fail('当天没有找到消息');
          setLoading(false);
          return;
        }
        const prevRows = await apiJson<WebMessageRow[]>(
          `/api/rooms/${encodeURIComponent(roomId)}/messages${qs({
            before_ts: firstTarget.sent_ts,
            before_seq: firstTarget.sort_seq,
            before_id: firstTarget.id,
            limit: 16,
          })}`
        ).catch(() => [] as WebMessageRow[]);
        if (seq !== reqSeqRef.current) return;

        const merged = [...prevRows, ...afterRows];
        const nextHasOlder = prevRows.length >= 16;
        const nextHasNewer = afterRows.length >= PAGE_LIMIT;
        scheduleScroll({ kind: 'day', id: firstTarget.id });
        setHasOlder(nextHasOlder);
        setHasNewer(nextHasNewer);
        hasOlderRef.current = nextHasOlder;
        hasNewerRef.current = nextHasNewer;
        setAwayFromBottom(nextHasNewer);
        setJumpDirY(dir === 'up' ? '-22px' : '22px');
        setJumpKey((k) => k + 1);
        setVisibleDay(ymd);
        setVisibleYm(ym);
        setVisibleDateLabel(fmtFullDate(firstTarget.sent_ts));
        setLoadError(false);
        roomMessageCache.set(roomCacheKey(roomId, null), {
          messages: merged,
          hasOlder: nextHasOlder,
          hasNewer: nextHasNewer,
        });
        setMessages(merged);
      } catch {
        if (seq === reqSeqRef.current) fail('没有跳转成功');
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [roomId, visibleDay, senderFilter, scheduleScroll]
  );

  const loadOlder = useCallback(async () => {
    if (!roomId || loadingOlder || !hasOlder || messages.length === 0) return;
    const sc = timelineRef.current;
    const first = messages[0];
    setLoadingOlder(true);
    setOlderError(false);
    const seq = reqSeqRef.current;
    try {
      const older = await apiJson<WebMessageRow[]>(
        `/api/rooms/${encodeURIComponent(roomId)}/messages${qs({
          sender: senderFilter?.handle ?? undefined,
          before_ts: first.sent_ts,
          before_seq: first.sort_seq,
          before_id: first.id,
          limit: PAGE_LIMIT,
        })}`
      );
      if (seq !== reqSeqRef.current) return;
      if (!older.length) {
        setHasOlder(false);
        hasOlderRef.current = false;
        return;
      }
      if (sc) {
        const scTop = sc.getBoundingClientRect().top;
        const anchors = Array.from(sc.querySelectorAll<HTMLElement>('[data-mid]'));
        const visibleAnchor =
          anchors.find((a) => a.getBoundingClientRect().top >= scTop + 40) || anchors[0];
        scheduleScroll({
          kind: 'keep',
          anchorId: visibleAnchor ? Number(visibleAnchor.dataset.mid) : first.id,
          anchorOffset: visibleAnchor ? visibleAnchor.getBoundingClientRect().top - scTop : 0,
          prevHeight: sc.scrollHeight,
          prevTop: sc.scrollTop,
        });
      }
      const nextHasOlder = older.length >= PAGE_LIMIT;
      setHasOlder(nextHasOlder);
      hasOlderRef.current = nextHasOlder;
      const prev = messagesRef.current;
      const seen = new Set(prev.map((m) => m.id));
      const merged = [...older.filter((m) => !seen.has(m.id)), ...prev];
      if (!aroundIdRef.current) {
        roomMessageCache.set(roomCacheKey(roomId, senderFilter?.handle), {
          messages: merged,
          hasOlder: nextHasOlder,
          hasNewer: hasNewerRef.current,
        });
      }
      setMessages(merged);
    } catch {
      if (seq === reqSeqRef.current) setOlderError(true);
    } finally {
      if (seq === reqSeqRef.current) setLoadingOlder(false);
    }
  }, [roomId, loadingOlder, hasOlder, messages, senderFilter?.handle, scheduleScroll]);

  const loadNewer = useCallback(async () => {
    if (!roomId || loadingNewer || !hasNewer || messages.length === 0) return;
    const last = messages[messages.length - 1];
    setLoadingNewer(true);
    setNewerError(false);
    const seq = reqSeqRef.current;
    try {
      const newer = await apiJson<WebMessageRow[]>(
        `/api/rooms/${encodeURIComponent(roomId)}/messages${qs({
          sender: senderFilter?.handle ?? undefined,
          after_ts: last.sent_ts,
          after_seq: last.sort_seq,
          after_id: last.id,
          limit: PAGE_LIMIT,
        })}`
      );
      if (seq !== reqSeqRef.current) return;
      const nextHasNewer = newer.length >= PAGE_LIMIT;
      if (!nextHasNewer) {
        setHasNewer(false);
        hasNewerRef.current = false;
      }
      if (newer.length > 0) {
        const prev = messagesRef.current;
        const seen = new Set(prev.map((m) => m.id));
        const merged = [...prev, ...newer.filter((m) => !seen.has(m.id))];
        if (!aroundIdRef.current) {
          roomMessageCache.set(roomCacheKey(roomId, senderFilter?.handle), {
            messages: merged,
            hasOlder: hasOlderRef.current,
            hasNewer: nextHasNewer,
          });
        }
        setMessages(merged);
      }
    } catch {
      if (seq === reqSeqRef.current) setNewerError(true);
    } finally {
      if (seq === reqSeqRef.current) setLoadingNewer(false);
    }
  }, [roomId, loadingNewer, hasNewer, messages, senderFilter?.handle]);

  const handleTimelineScroll = useCallback(() => {
    const sc = timelineRef.current;
    if (!sc || pendingScrollRef.current) return;
    settledRoomRef.current = roomId;

    const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
    const atBottom = !hasNewer && distBottom <= 48;
    const settlingToBottom = scrollingToBottomRef.current > performance.now();

    if (settlingToBottom) {
      if (atBottom) {
        scrollingToBottomRef.current = 0;
        pinnedToBottomRef.current = true;
        setAwayFromBottom(false);
      }
    } else {
      pinnedToBottomRef.current = atBottom;
      setAwayFromBottom(hasNewer || distBottom > 220);
      if (!aroundIdRef.current) {
        persistTimelineScroll(roomId, atBottom, sc.scrollTop);
      }
    }

    syncVisibleDateFromScroll(sc, messages, atBottom);

    if (!isOffline && !olderError && sc.scrollTop < 160 && hasOlder && !loadingOlder) {
      void loadOlder();
    } else if (!isOffline && !newerError && distBottom < 260 && hasNewer && !loadingNewer) {
      void loadNewer();
    }
  }, [
    roomId,
    messages,
    hasOlder,
    hasNewer,
    loadingOlder,
    loadingNewer,
    olderError,
    newerError,
    isOffline,
    loadOlder,
    loadNewer,
    persistTimelineScroll,
    syncVisibleDateFromScroll,
  ]);

  const handleBackToLatest = useCallback(() => {
    if (!roomId) return;
    persistTimelineScroll(roomId, true, SCROLL_AT_BOTTOM);
    if (!hasNewer && !aroundId) {
      pinnedToBottomRef.current = true;
      setAwayFromBottom(false);
      scrollingToBottomRef.current = performance.now() + 800;
      updateDateFromMessages(messages, true);
      const sc = timelineRef.current;
      if (sc) {
        sc.scrollTo({
          top: sc.scrollHeight,
          behavior: prefersReducedMotion() ? 'auto' : 'smooth',
        });
      }
      return;
    }
    if (aroundId) {
      jumpNextLoadRef.current = { jump: true, jumpDir: 'down', forceLatest: true };
      navigate(`/chat/${encodeURIComponent(roomId)}`, { replace: true });
      return;
    }
    void loadRoomWindow(roomId, {
      sender: senderFilter?.handle ?? null,
      jump: true,
      jumpDir: 'down',
      forceLatest: true,
    });
  }, [
    roomId,
    hasNewer,
    aroundId,
    messages,
    senderFilter?.handle,
    persistTimelineScroll,
    updateDateFromMessages,
    loadRoomWindow,
  ]);

  const handleJumpToMessage = useCallback(
    (targetId: number) => {
      if (nar) setInfoOpen(false);
      const sc = timelineRef.current;
      const existing = sc?.querySelector<HTMLElement>(`[data-mid="${targetId}"]`);
      if (sc && existing) {
        glide(
          sc,
          () => sc.querySelector<HTMLElement>(`[data-mid="${targetId}"]`),
          sc.clientHeight * 0.34
        );
        triggerFlash(targetId);
        return;
      }
      if (roomId) {
        if (senderFilter) {
          skipNextFilterReloadRef.current = true;
          prevSenderRef.current = null;
          savePageState(`chat:senderFilter:${roomId}`, null);
          setSenderFilter(null);
        }
        void loadRoomWindow(roomId, {
          around: targetId,
          sender: null,
          jump: true,
        });
      }
    },
    [nar, roomId, senderFilter, loadRoomWindow, triggerFlash]
  );

  // Open viewer immediately, then enrich with full room image/video gallery in background
  const handleOpenRoomViewer = useCallback(
    async (clicked: LightboxMedia, triggerContainer: HTMLElement | null) => {
      const seq = ++viewerSeqRef.current;

      const findInBox = (box: HTMLElement | null, item: LightboxMedia): AnchorRect | null => {
        if (!box || !box.isConnected) return null;
        const shas = [item.sha256, item.thumbSha256].filter((s): s is string => Boolean(s));
        if (shas.length === 0) return null;
        const shaSet = new Set(shas);
        if (item.messageId != null) {
          const mid = String(item.messageId);
          const exact = thumbIn(
            box,
            '[data-thumb-sha]',
            (el) =>
              el.dataset.thumbMid === mid &&
              Boolean(el.dataset.thumbSha && shaSet.has(el.dataset.thumbSha))
          );
          if (exact) return exact.getBoundingClientRect();
        }
        const bySha = thumbIn(
          box,
          '[data-thumb-sha]',
          (el) => Boolean(el.dataset.thumbSha && shaSet.has(el.dataset.thumbSha))
        );
        return bySha ? bySha.getBoundingClientRect() : null;
      };

      const getThumbRect = (item: LightboxMedia): AnchorRect | null =>
        findInBox(triggerContainer, item) ||
        findInBox(timelineRef.current, item) ||
        findInBox(drawerScrRef.current, item);

      onOpenViewer({ ...clicked, getThumbRect });
      if (!roomId) return;

      try {
        const [imgs, vids] = await Promise.all([
          apiJson<RoomMediaPage>(
            `/api/rooms/${encodeURIComponent(roomId)}/media?kind=image&limit=120&count=0`
          ).catch(() => ({ items: [] as RoomMediaPage['items'], total: null, next_cursor: null })),
          apiJson<RoomMediaPage>(
            `/api/rooms/${encodeURIComponent(roomId)}/media?kind=video&limit=60&count=0`
          ).catch(() => ({ items: [] as RoomMediaPage['items'], total: null, next_cursor: null })),
        ]);
        if (seq !== viewerSeqRef.current || !document.querySelector('.lbv:not(.out)')) return;

        const loadedById = new Map(messages.map((m) => [m.id, m]));
        const combined = [
          ...imgs.items.map((it) => ({ it, kind: 'image' as const })),
          ...vids.items.map((it) => ({ it, kind: 'video' as const })),
        ].sort((a, b) => a.it.sent_ts - b.it.sent_ts || a.it.message_id - b.it.message_id);

        const gallery: LightboxMedia[] = [];
        for (const { it, kind } of combined) {
          const blobGone = it.blob_status === 'missing' || it.blob_status === 'purged';
          const playable = kind === 'video' ? isPlayableVideo(it) : false;
          const sha =
            kind === 'video'
              ? playable
                ? it.blob_sha256
                : it.thumb_sha256 && (!blobGone || it.thumb_sha256 !== it.blob_sha256)
                  ? it.thumb_sha256
                  : !blobGone
                    ? it.blob_sha256
                    : null
              : blobGone
                ? null
                : it.blob_sha256 || it.thumb_sha256;
          if (!sha) continue;
          const loadedMsg = loadedById.get(it.message_id);
          const pairedLiveSha =
            kind === 'image'
              ? it.live_video_sha256 ||
                loadedMsg?.attachments?.find(
                  (a) => (a.role === 'live_video' || a.slot === 'main_live_video') && a.blob_sha256
                )?.blob_sha256 ||
                null
              : null;
          gallery.push({
            sha256: sha,
            thumbSha256: it.thumb_sha256,
            liveVideoSha256: pairedLiveSha,
            kind,
            coverOnly: kind === 'video' && !playable,
            notice: kind === 'video' && !playable ? '视频未保存，只有封面' : undefined,
            durationMs: it.duration_ms,
            roomId,
            messageId: it.message_id,
            senderName: it.sender_name,
            senderAvatar: it.sender_avatar ?? loadedMsg?.sender_avatar ?? null,
            sentTs: it.sent_ts,
            width: it.width,
            height: it.height,
          });
        }

        let foundIdx = gallery.findIndex(
          (g) => g.sha256 === clicked.sha256 && (!clicked.messageId || g.messageId === clicked.messageId)
        );
        if (foundIdx < 0) foundIdx = gallery.findIndex((g) => g.sha256 === clicked.sha256);
        if (foundIdx >= 0) {
          const base = gallery[foundIdx];
          gallery[foundIdx] = {
            ...base,
            ...clicked,
            senderAvatar: clicked.senderAvatar ?? base.senderAvatar,
            liveVideoSha256: clicked.liveVideoSha256 ?? base.liveVideoSha256,
          };
          onOpenViewer({
            ...gallery[foundIdx],
            items: gallery,
            index: foundIdx,
            originRect: clicked.originRect,
            getThumbRect,
          });
        }
      } catch {
        // Keep single-item viewer open
      }
    },
    [roomId, messages, onOpenViewer]
  );

  const handleCopyMessage = useCallback(async (m: WebMessageRow) => {
    const rawText = (m.text || '').trim();
    const usableText = rawText && !MEDIA_PLACEHOLDERS.has(rawText) ? m.text : '';
    const ocrTexts = (m.attachments || [])
      .map((a) => (a.ocr_text || '').trim())
      .filter(Boolean)
      .join('\n\n');
    const transcriptTexts = (m.attachments || [])
      .map((a) => (a.transcript_text || '').trim())
      .filter(Boolean)
      .join('\n\n');
    const txt = usableText || ocrTexts || transcriptTexts || '';
    if (!txt) {
      fail('这条消息没有文字');
      return;
    }
    if (await copyText(txt)) {
      say('已复制');
    } else {
      fail('没有复制');
    }
  }, []);

  const fallbackRoom: RoomSummary | null = useMemo(() => {
    if (activeRoom) {
      return activeRoom.room_id in pinOverrides
        ? { ...activeRoom, pinned_ts: pinOverrides[activeRoom.room_id] }
        : activeRoom;
    }
    if (!roomId) return null;
    const inferredKind =
      roomId.endsWith('@chatroom') || roomId.endsWith('@im.chatroom')
        ? 'group'
        : roomId === 'filehelper'
          ? 'service'
          : roomId.startsWith('gh_')
            ? 'biz'
            : 'person';
    return {
      room_id: roomId,
      title: roomId,
      kind: inferredKind,
      avatar_sha256: null,
      announcement: null,
      announcement_editor: null,
      announcement_ts: null,
      owner: null,
      signature: null,
      region: null,
      labels_json: null,
      pinned_ts: roomId in pinOverrides ? pinOverrides[roomId] : null,
      is_hidden: false,
      draft: null,
      member_count: 0,
      message_count: 0,
      first_ts: null,
      last_ts: 0,
      last_preview: null,
      last_message: null,
      match: null,
    };
  }, [activeRoom, roomId, pinOverrides]);

  const isGroup = fallbackRoom?.kind === 'group';
  const headerRoom = fallbackRoom;
  const dateBtnText =
    visibleDateLabel || (fallbackRoom?.last_ts ? fmtFullDate(fallbackRoom.last_ts) : '跳转日期');

  const openMsgContextMenu = useCallback(
    (m: WebMessageRow, anchor: At) => {
      const items: Act[] = [
        { n: '复制', go: () => void handleCopyMessage(m) },
        { n: '备注与标签', go: () => setPop({ kind: 'note', message: m, at: anchor }) },
      ];
      if (fallbackRoom?.kind === 'group' && !m.outgoing && !senderFilter) {
        const name = m.sender_name || m.sender;
        items.push({
          n: `只看${name}`,
          go: () => applySenderFilter({ handle: m.sender, name }),
        });
      }
      setMenu({ at: anchor, items });
    },
    [fallbackRoom?.kind, senderFilter, handleCopyMessage, applySenderFilter]
  );

  const openRoomContextMenu = useCallback(
    (room: RoomSummary, anchor: At) => {
      const pinned = ((room.room_id in pinOverrides ? pinOverrides[room.room_id] : room.pinned_ts) || 0) > 0;
      setMenu({
        at: anchor,
        items: [
          { n: pinned ? '取消置顶' : '置顶', go: () => void handleTogglePin(room) },
          {
            n: '在此会话中检索',
            go: () => navigate(`/search${qs({ room: room.room_id })}`),
          },
        ],
      });
    },
    [pinOverrides, handleTogglePin]
  );

  const tools: Tool[] = useMemo(() => {
    if (!fallbackRoom) return [];
    return [
      { icon: 'calendar', text: dateBtnText, label: '跳转到日期', pop: true },
      {
        icon: 'search',
        label: '在此会话中检索',
        onPress: () => navigate(`/search${qs({ room: fallbackRoom.room_id })}`),
      },
      {
        icon: 'panel',
        label: isGroup ? '成员与文件' : '图片与文件',
        on: infoOpen,
        onPress: () => {
          setMovedSide(true);
          setInfoOpen((v) => {
            const next = !v;
            savePageState('chat:infoOpen', next);
            return next;
          });
        },
      },
    ];
  }, [fallbackRoom, dateBtnText, isGroup, infoOpen]);

  // Verify group membership when opening a profile from a contact card inside a group chat.
  const { data: groupMembers } = useQuery<RoomMemberRow[]>(
    isGroup && roomId && pop?.kind === 'person' && !pop.knownMember
      ? `/api/rooms/${encodeURIComponent(roomId)}/members`
      : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(`/api/rooms/${encodeURIComponent(roomId!)}/members`, { signal }),
    { staleTimeMs: 60_000 }
  );

  // Build Person popover actions per spec/00-shared.md
  const personActions: PersonAction[] = useMemo(() => {
    if (!pop || pop.kind !== 'person') return [];
    const h = pop.handle;
    const activeProfile = loadedProfile && loadedProfile.handle === h ? loadedProfile : null;
    const acts: PersonAction[] = [];
    const displayName =
      activeProfile?.remark || activeProfile?.nickname || pop.fallbackName || h;
    const isCurrentGroupMember =
      isGroup &&
      (pop.knownMember ||
        Boolean(groupMembers?.some((m) => m.member_id === h)) ||
        Boolean(activeProfile?.shared_rooms?.some(([rid]) => rid === roomId)));

    if (isCurrentGroupMember) {
      acts.push({
        n: '只看 TA',
        go: () => {
          setPop(null);
          applySenderFilter({ handle: h, name: displayName });
        },
      });
    }
    if (activeProfile?.dm_room_id && activeProfile.dm_room_id !== roomId) {
      const dm = activeProfile.dm_room_id;
      acts.push({
        n: '打开会话',
        go: () => {
          setPop(null);
          navigate(`/chat/${encodeURIComponent(dm)}`);
        },
      });
    }
    acts.push({
      n: '检索 TA',
      go: () => {
        setPop(null);
        navigate(`/search${qs({ sender: h })}`);
      },
    });
    if (acts.length > 0) acts[0].main = true;
    return acts;
  }, [pop, isGroup, groupMembers, loadedProfile, roomId, applySenderFilter]);

  const popLabel = !pop
    ? ''
    : pop.kind === 'note'
      ? '备注与标签'
      : pop.kind === 'forward'
        ? pop.title
        : pop.kind === 'room'
          ? fallbackRoom?.title || '会话信息'
          : (loadedProfile?.handle === pop.handle
              ? loadedProfile.remark || loadedProfile.nickname
              : null) ||
            pop.fallbackName ||
            '资料';

  const popSide: 'right' | 'bottom' =
    !pop ? 'right' : pop.kind === 'note' ? 'bottom' : pop.kind === 'forward' ? 'right' : pop.side;
  const popWidth = pop?.kind === 'forward' ? 360 : 326;
  const roomPinned = Boolean((fallbackRoom?.pinned_ts || 0) > 0);

  return (
    <Page ref={pageRef} className={roomId ? 'in' : undefined}>
      <div className={`stage${movedSide ? ' mv' : ''}`}>
        <RoomListSidebar
          activeRoomId={roomId}
          pinOverrides={pinOverrides}
          isOffline={isOffline}
          onRetryLink={onRetryLink}
          onRegisterFlipPrep={handleRegisterFlipPrep}
          onSelectRoom={(r) => {
            setActiveRoom(r);
            navigate(`/chat/${encodeURIComponent(r.room_id)}`);
          }}
          onRoomContextMenu={openRoomContextMenu}
          onRoomsLoaded={handleRoomsLoaded}
        />

        <main
          className={`main hasp tb${infoOpen && !loadError ? '' : ' off'}`}
          aria-label={fallbackRoom?.title || '聊天'}
        >
          {fallbackRoom ? (
            <>
              <ChatTimeline
                timelineRef={timelineRef}
                roomId={fallbackRoom.room_id}
                roomKind={fallbackRoom.kind}
                firstTs={fallbackRoom.first_ts}
                hasSenderFilter={Boolean(senderFilter)}
                messages={messages}
                loading={loading}
                loadError={loadError}
                loadingOlder={loadingOlder}
                olderError={olderError}
                loadingNewer={loadingNewer}
                newerError={newerError}
                hasOlder={hasOlder}
                hasNewer={hasNewer}
                isOffline={isOffline}
                awayFromBottom={awayFromBottom}
                jumpKey={jumpKey}
                jumpDirY={jumpDirY}
                flashMsgId={flashMsgId}
                ocrOpen={ocrOpen}
                onScroll={handleTimelineScroll}
                onRetryRoom={() => {
                  onRetryLink();
                  if (roomId) {
                    const anchor = aroundId && /^\d+$/.test(aroundId) ? Number(aroundId) : null;
                    void loadRoomWindow(roomId, { around: anchor, sender: senderFilter?.handle ?? null });
                  }
                }}
                onRetryOlder={() => void loadOlder()}
                onRetryNewer={() => void loadNewer()}
                onBackToLatest={handleBackToLatest}
                onToggleOcr={(k) => setOcrOpen((prev) => ({ ...prev, [k]: !prev[k] }))}
                onOpenViewer={(m) => void handleOpenRoomViewer(m, timelineRef.current)}
                onOpenProfile={(handle, anchor, fallbackName, knownMember = true) => {
                  setLoadedProfile((prev) => (prev?.handle === handle ? prev : null));
                  setPop({
                    kind: 'person',
                    handle,
                    fallbackName,
                    knownMember,
                    fromHeader: false,
                    at: anchor,
                    side: 'right',
                  });
                }}
                onOpenRoomProfile={(anchor) =>
                  setPop({ kind: 'room', fromHeader: false, at: anchor, side: 'right' })
                }
                onOpenMenu={openMsgContextMenu}
                onCopy={(m) => void handleCopyMessage(m)}
                onOpenNote={(m, anchor) => setPop({ kind: 'note', message: m, at: anchor })}
                onOnlySender={(m) =>
                  applySenderFilter({ handle: m.sender, name: m.sender_name || m.sender })
                }
                onOpenForward={(title, items, anchor, attachments, messageId) =>
                  setPop({ kind: 'forward', title, items, attachments, messageId, at: anchor })
                }
                onJumpToMessage={handleJumpToMessage}
              />

              <span className="fade" aria-hidden="true" />
              <div className="fh">
                <div className="sm">
                  <Button
                    icon="back"
                    label="返回会话列表"
                    onPress={() => {
                      setCalendarOpen(false);
                      navigate('/chat');
                    }}
                  />
                </div>
                {headerRoom && (
                  <Button
                    text={headerRoom.title}
                    sub={
                      isGroup && headerRoom.member_count > 0
                        ? `${headerRoom.member_count} 人`
                        : ''
                    }
                    after="more"
                    label="会话信息"
                    onPress={(e) => {
                      const anchor = at(e);
                      if (headerRoom.kind === 'person') {
                        setLoadedProfile((prev) =>
                          prev?.handle === headerRoom.room_id ? prev : null
                        );
                        setPop({
                          kind: 'person',
                          handle: headerRoom.room_id,
                          fallbackName: headerRoom.title,
                          knownMember: false,
                          fromHeader: true,
                          at: anchor,
                          side: 'bottom',
                        });
                      } else {
                        setPop({ kind: 'room', fromHeader: true, at: anchor, side: 'bottom' });
                      }
                    }}
                  />
                )}
                {senderFilter && (
                  <div className="onlyc">
                    <Button
                      size="md"
                      text={`只看${senderFilter.name}`}
                      after="close"
                      label="显示全部"
                      onPress={() => applySenderFilter(null)}
                    />
                  </div>
                )}
              </div>
            </>
          ) : (
            <div className="empty">选择一个会话开始浏览</div>
          )}
        </main>

        {fallbackRoom && !loadError && (
          <>
            <RoomMediaDrawer
              room={fallbackRoom}
              open={infoOpen}
              nar={nar}
              isOffline={isOffline}
              scrollRef={drawerScrRef}
              onRetryLink={onRetryLink}
              onOpenViewer={(m) => void handleOpenRoomViewer(m, drawerScrRef.current)}
              onOpenProfile={(handle, anchor, fallbackName, knownMember = true) => {
                setLoadedProfile((prev) => (prev?.handle === handle ? prev : null));
                setPop({
                  kind: 'person',
                  handle,
                  fallbackName,
                  knownMember,
                  fromHeader: false,
                  at: anchor,
                  side: 'right',
                });
              }}
              onJumpToMessage={handleJumpToMessage}
            />

            <div className="tools w">
              <Toolbar
                items={tools}
                label="会话工具"
                fill
                open={calendarOpen}
                onOpen={setCalendarOpen}
              >
                <RoomCalendar
                  roomId={fallbackRoom.room_id}
                  activeYm={visibleYm}
                  activeDay={visibleDay}
                  onPickDay={(ym, d) => void handlePickCalendarDay(ym, d)}
                />
              </Toolbar>
            </div>
          </>
        )}
      </div>

      <ContextMenu
        at={menu ? menu.at : null}
        items={menu ? menu.items : []}
        onClose={() => setMenu(null)}
      />

      <Popup
        at={pop ? pop.at : null}
        side={popSide}
        width={popWidth}
        label={popLabel}
        onClose={() => setPop(null)}
      >
        {pop?.kind === 'person' && (
          <Person
            handle={pop.handle}
            fallbackName={pop.fallbackName}
            room={pop.fromHeader ? fallbackRoom : null}
            pinned={pop.fromHeader ? roomPinned : null}
            onTogglePin={
              pop.fromHeader && fallbackRoom ? () => void handleTogglePin(fallbackRoom) : undefined
            }
            onOpenRoom={(rid) => {
              setPop(null);
              navigate(`/chat/${encodeURIComponent(rid)}`);
            }}
            actions={personActions}
            onProfileLoaded={setLoadedProfile}
          />
        )}
        {pop?.kind === 'room' && fallbackRoom && (
          <Person
            room={fallbackRoom}
            pinned={pop.fromHeader ? roomPinned : null}
            onTogglePin={pop.fromHeader ? () => void handleTogglePin(fallbackRoom) : undefined}
            onJumpToMessage={(mid) => {
              setPop(null);
              handleJumpToMessage(mid);
            }}
          />
        )}
        {pop?.kind === 'note' && (
          <Note
            kind="message"
            id={pop.message.id}
            note={pop.message.note}
            tags={parseJsonSafe<string[]>(pop.message.tags_json, [])}
            details={{
              time: fmtFullDateTime(pop.message.sent_ts, { compactThisYear: true }),
              id: pop.message.id,
              proto: pop.message.sub_type
                ? `${pop.message.msg_type} / ${pop.message.sub_type}`
                : String(pop.message.msg_type),
            }}
            onSaved={(note, tags) => {
              const id = pop.message.id;
              const next = messagesRef.current.map((m) =>
                m.id === id
                  ? { ...m, note, tags_json: tags.length ? JSON.stringify(tags) : null }
                  : m
              );
              setMessages(next);
              if (roomId && next.length > 0 && next[0].room_id === roomId) {
                roomMessageCache.set(roomCacheKey(roomId, senderFilter?.handle), {
                  messages: next,
                  hasOlder: hasOlderRef.current,
                  hasNewer: hasNewerRef.current,
                });
              }
            }}
          />
        )}
        {pop?.kind === 'forward' && (
          <ForwardContent
            key={pop.messageId}
            title={pop.title}
            items={pop.items}
            attachments={pop.attachments}
            messageId={pop.messageId}
            roomId={roomId}
            onOpenViewer={(m) => {
              setPop(null);
              void handleOpenRoomViewer(m, null);
            }}
          />
        )}
      </Popup>
    </Page>
  );
}
