import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Button,
  ContextMenu,
  Page,
  Popup,
  Toolbar,
  at,
  fail,
  say,
  type Act,
  type At,
  type Tool,
} from '../glass/ui';
import { useFit } from '../hooks/useFit';
import { glide } from '../hooks/useGlide';
import {
  apiJson,
  apiPost,
  dayToLocalUnixStart,
  fmtDateKey,
  fmtFullDate,
  fmtFullDateTime,
  fmtMonthKey,
  isPlayableVideo,
  navigate,
  parseJsonSafe,
  qs,
} from '../lib/api';
import { getPageState, savePageState } from '../lib/pageMemory';
import { queryClient } from '../lib/query';
import type {
  AnchorRect,
  AttachmentRow,
  ContactProfile,
  ForwardItem,
  LightboxMedia,
  RoomMediaPage,
  RoomPinResponse,
  RoomSummary,
  SenderFilterState,
  WebMessageRow,
} from '../lib/ui-types';
import { ForwardContent } from '../components/ForwardContent';
import { Note } from '../components/Note';
import { Person, type PersonAction } from '../components/Person';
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

// In-memory cache of last loaded timeline per room so previously visited rooms stay readable offline.
const roomMessageCache = new Map<string, WebMessageRow[]>();

type ChatPopupState =
  | {
      kind: 'person';
      handle: string;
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
  const [messages, setMessages] = useState<WebMessageRow[]>(() =>
    roomId ? roomMessageCache.get(roomId) || [] : []
  );
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [olderError, setOlderError] = useState(false);
  const [loadingNewer, setLoadingNewer] = useState(false);
  const [newerError, setNewerError] = useState(false);
  const [hasOlder, setHasOlder] = useState(true);
  const [hasNewer, setHasNewer] = useState(false);
  const [awayFromBottom, setAwayFromBottom] = useState(false);

  const [senderFilter, setSenderFilter] = useState<SenderFilterState | null>(null);
  const [calendarOpen, setCalendarOpen] = useState(false);
  const [visibleDay, setVisibleDay] = useState<string | null>(null);
  const [visibleYm, setVisibleYm] = useState<string>(() => fmtMonthKey(Date.now() / 1000));
  const [visibleDateLabel, setVisibleDateLabel] = useState<string>('');
  const [jumpKey, setJumpKey] = useState(0);
  const [jumpDirY, setJumpDirY] = useState('22px');
  const [flashMsgId, setFlashMsgId] = useState<number | null>(null);
  const [ocrOpen, setOcrOpen] = useState<Record<string, boolean>>({});
  const [loadedProfile, setLoadedProfile] = useState<ContactProfile | null>(null);

  const [menu, setMenu] = useState<{ at: At; items: Act[] } | null>(null);
  const [pop, setPop] = useState<ChatPopupState | null>(null);

  const reqSeqRef = useRef(0);
  const flashTimerRef = useRef<number | null>(null);
  const pinnedToBottomRef = useRef(true);
  const pendingScrollRef = useRef<
    | { kind: 'bottom' }
    | { kind: 'msg'; id: number; ratio: number }
    | { kind: 'day'; id: number }
    | { kind: 'keep'; anchorId: number; anchorOffset: number; prevHeight: number; prevTop: number }
    | null
  >(null);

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

  const updateDateFromMessages = useCallback((rows: WebMessageRow[], atBottom: boolean) => {
    const pick = atBottom ? rows[rows.length - 1] : rows[0];
    if (!pick) return;
    setVisibleDay(fmtDateKey(pick.sent_ts));
    setVisibleYm(fmtMonthKey(pick.sent_ts));
    setVisibleDateLabel(fmtFullDate(pick.sent_ts));
  }, []);

  const loadRoomWindow = useCallback(
    async (
      targetRoomId: string,
      opts: {
        around?: number | null;
        sender?: string | null;
        jump?: boolean;
        jumpDir?: 'up' | 'down';
      } = {}
    ) => {
      const seq = ++reqSeqRef.current;
      const cached = !opts.around && !opts.sender ? roomMessageCache.get(targetRoomId) : undefined;
      if (cached && cached.length > 0) {
        setMessages(cached);
        setLoadError(false);
        setLoading(false);
        pendingScrollRef.current = { kind: 'bottom' };
        updateDateFromMessages(cached, true);
      } else {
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
        const list = Array.isArray(rows) ? rows : [];
        if (!opts.around && !opts.sender) {
          roomMessageCache.set(targetRoomId, list);
        }
        if (opts.around) {
          pendingScrollRef.current = { kind: 'msg', id: opts.around, ratio: 0.34 };
          setHasNewer(true);
          setAwayFromBottom(true);
          triggerFlash(opts.around);
        } else {
          pendingScrollRef.current = { kind: 'bottom' };
          setHasNewer(false);
          setAwayFromBottom(false);
        }
        setHasOlder(list.length >= Math.floor(PAGE_LIMIT * 0.5));
        if (opts.jump) {
          setJumpDirY(opts.jumpDir === 'up' ? '-22px' : '22px');
          setJumpKey((k) => k + 1);
        }
        setLoadError(false);
        setMessages(list);
        updateDateFromMessages(list, !opts.around);
      } catch {
        if (seq === reqSeqRef.current && (!cached || cached.length === 0)) {
          setMessages([]);
          setLoadError(true);
        }
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [triggerFlash, updateDateFromMessages]
  );

  // Track roomId transitions so senderFilter resets synchronously without stale fetch
  const prevRoomRef = useRef<string | null>(roomId);
  useEffect(() => {
    setCalendarOpen(false);
    setMenu(null);
    setPop(null);
    setLoadedProfile(null);
    const roomChanged = prevRoomRef.current !== roomId;
    prevRoomRef.current = roomId;
    if (roomChanged && senderFilter) {
      setSenderFilter(null);
      return;
    }
    if (!roomId) {
      setMessages([]);
      setLoadError(false);
      return;
    }
    const anchor = aroundId && /^\d+$/.test(aroundId) ? Number(aroundId) : null;
    void loadRoomWindow(roomId, {
      around: anchor,
      sender: senderFilter?.handle ?? null,
      jump: Boolean(anchor),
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
    if (!sc || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (pinnedToBottomRef.current && !pendingScrollRef.current) {
        sc.scrollTop = sc.scrollHeight;
      }
    });
    ro.observe(sc);
    if (sc.firstElementChild) ro.observe(sc.firstElementChild);
    return () => ro.disconnect();
  }, [roomId, messages.length > 0]);

  useLayoutEffect(() => {
    const sc = timelineRef.current;
    const pend = pendingScrollRef.current;
    if (!sc || !pend) return;
    pendingScrollRef.current = null;

    if (pend.kind === 'bottom') {
      pinnedToBottomRef.current = true;
      sc.scrollTop = sc.scrollHeight;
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
      return;
    }
    if (pend.kind === 'day') {
      const el = sc.querySelector<HTMLElement>(`[data-mid="${pend.id}"]`);
      if (el) {
        sc.scrollTop += el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 68;
      }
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
    }
  }, [messages]);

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
      setSenderFilter(null);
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
        pendingScrollRef.current = { kind: 'day', id: firstTarget.id };
        setHasOlder(prevRows.length >= 16);
        setHasNewer(afterRows.length >= PAGE_LIMIT);
        setAwayFromBottom(afterRows.length >= PAGE_LIMIT);
        setJumpDirY(dir === 'up' ? '-22px' : '22px');
        setJumpKey((k) => k + 1);
        setVisibleDay(ymd);
        setVisibleYm(ym);
        setVisibleDateLabel(fmtFullDate(firstTarget.sent_ts));
        setLoadError(false);
        setMessages(merged);
      } catch {
        if (seq === reqSeqRef.current) fail('没有跳转成功');
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [roomId, visibleDay]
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
        return;
      }
      if (sc) {
        const scTop = sc.getBoundingClientRect().top;
        const anchors = Array.from(sc.querySelectorAll<HTMLElement>('[data-mid]'));
        const visibleAnchor =
          anchors.find((a) => a.getBoundingClientRect().top >= scTop + 40) || anchors[0];
        pendingScrollRef.current = {
          kind: 'keep',
          anchorId: visibleAnchor ? Number(visibleAnchor.dataset.mid) : first.id,
          anchorOffset: visibleAnchor ? visibleAnchor.getBoundingClientRect().top - scTop : 0,
          prevHeight: sc.scrollHeight,
          prevTop: sc.scrollTop,
        };
      }
      setHasOlder(older.length >= PAGE_LIMIT);
      setMessages((prev) => {
        const seen = new Set(prev.map((m) => m.id));
        return [...older.filter((m) => !seen.has(m.id)), ...prev];
      });
    } catch {
      if (seq === reqSeqRef.current) setOlderError(true);
    } finally {
      if (seq === reqSeqRef.current) setLoadingOlder(false);
    }
  }, [roomId, loadingOlder, hasOlder, messages, senderFilter?.handle]);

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
      if (newer.length < PAGE_LIMIT) setHasNewer(false);
      if (newer.length > 0) {
        setMessages((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          return [...prev, ...newer.filter((m) => !seen.has(m.id))];
        });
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

    const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
    const atBottom = !hasNewer && distBottom <= 48;
    pinnedToBottomRef.current = atBottom;
    setAwayFromBottom(hasNewer || distBottom > 220);

    if (atBottom && messages.length > 0) {
      const latest = messages[messages.length - 1];
      const latestDay = fmtDateKey(latest.sent_ts);
      if (latestDay !== visibleDay || !visibleDateLabel) {
        setVisibleDay(latestDay);
        setVisibleYm(fmtMonthKey(latest.sent_ts));
        setVisibleDateLabel(fmtFullDate(latest.sent_ts));
      }
    } else {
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
      if (foundDay && foundDay !== visibleDay) {
        setVisibleDay(foundDay);
        if (foundYm) setVisibleYm(foundYm);
        if (foundTs) setVisibleDateLabel(fmtFullDate(foundTs));
      }
    }

    if (!isOffline && !olderError && sc.scrollTop < 160 && hasOlder && !loadingOlder) {
      void loadOlder();
    } else if (!isOffline && !newerError && distBottom < 260 && hasNewer && !loadingNewer) {
      void loadNewer();
    }
  }, [
    visibleDay,
    visibleDateLabel,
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
        void loadRoomWindow(roomId, {
          around: targetId,
          sender: null,
          jump: true,
        });
      }
    },
    [nar, roomId, loadRoomWindow, triggerFlash]
  );

  // Open viewer immediately, then enrich with full room image/video gallery in background
  const handleOpenRoomViewer = useCallback(
    async (clicked: LightboxMedia, triggerContainer: HTMLElement | null) => {
      const seq = ++viewerSeqRef.current;

      const isVisibleThumb = (el: HTMLElement, box: HTMLElement | null): AnchorRect | null => {
        const r = el.getBoundingClientRect();
        if (r.width <= 4 || r.height <= 4) return null;
        if (box) {
          const br = box.getBoundingClientRect();
          if (r.bottom <= br.top + 40 || r.top >= br.bottom - 20) return null;
        }
        if (r.bottom <= 0 || r.top >= window.innerHeight || r.right <= 0 || r.left >= window.innerWidth) {
          return null;
        }
        return r;
      };

      const findThumb = (scope: ParentNode, clipBox: HTMLElement | null, item: LightboxMedia) => {
        const shas = [item.sha256, item.thumbSha256].filter((s): s is string => Boolean(s));
        if (item.messageId != null) {
          for (const sha of shas) {
            const els = scope.querySelectorAll<HTMLElement>(
              `[data-thumb-mid="${item.messageId}"][data-thumb-sha="${CSS.escape(sha)}"]`
            );
            for (const el of els) {
              const r = isVisibleThumb(el, clipBox);
              if (r) return r;
            }
          }
        }
        for (const sha of shas) {
          const els = scope.querySelectorAll<HTMLElement>(
            `[data-thumb-sha="${CSS.escape(sha)}"]`
          );
          for (const el of els) {
            const r = isVisibleThumb(el, clipBox);
            if (r) return r;
          }
        }
        return null;
      };

      const getThumbRect = (item: LightboxMedia): AnchorRect | null => {
        if (triggerContainer && triggerContainer.isConnected) {
          const inside = findThumb(triggerContainer, triggerContainer, item);
          if (inside) return inside;
        }
        return findThumb(document, null, item);
      };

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
          const playable = kind === 'video' ? isPlayableVideo(it) : false;
          const sha =
            kind === 'video'
              ? playable
                ? it.blob_sha256
                : it.thumb_sha256 || it.blob_sha256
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

  const handleCopyMessage = useCallback((m: WebMessageRow) => {
    const txt =
      m.text || m.attachments?.[0]?.ocr_text || m.attachments?.[0]?.transcript_text || '';
    if (!txt) {
      fail('这条消息没有文字');
      return;
    }
    navigator.clipboard
      ?.writeText(txt)
      .then(() => say('已复制'))
      .catch(() => fail('没有复制'));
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
  const dateBtnText =
    visibleDateLabel || (fallbackRoom?.last_ts ? fmtFullDate(fallbackRoom.last_ts) : '跳转日期');

  const openMsgContextMenu = useCallback(
    (m: WebMessageRow, anchor: At) => {
      const items: Act[] = [
        { n: '复制', go: () => handleCopyMessage(m) },
        { n: '备注与标签', go: () => setPop({ kind: 'note', message: m, at: anchor }) },
      ];
      if (fallbackRoom?.kind === 'group' && !m.outgoing && !senderFilter) {
        const name = m.sender_name || m.sender;
        items.push({
          n: `只看${name}`,
          go: () => setSenderFilter({ handle: m.sender, name }),
        });
      }
      setMenu({ at: anchor, items });
    },
    [fallbackRoom?.kind, senderFilter, handleCopyMessage]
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

  // Build Person popover actions per spec/00-shared.md
  const personActions: PersonAction[] = useMemo(() => {
    if (!pop || pop.kind !== 'person') return [];
    const h = pop.handle;
    const acts: PersonAction[] = [];
    const displayName =
      loadedProfile?.remark || loadedProfile?.nickname || fallbackRoom?.title || h;
    if (isGroup) {
      acts.push({
        n: '只看 TA',
        main: true,
        go: () => {
          setPop(null);
          setSenderFilter({ handle: h, name: displayName });
        },
      });
      if (loadedProfile?.dm_room_id && loadedProfile.dm_room_id !== roomId) {
        const dm = loadedProfile.dm_room_id;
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
    } else {
      acts.push({
        n: '检索 TA',
        main: true,
        go: () => {
          setPop(null);
          navigate(`/search${qs({ sender: h })}`);
        },
      });
    }
    return acts;
  }, [pop, isGroup, loadedProfile, fallbackRoom?.title, roomId]);

  const popLabel = !pop
    ? ''
    : pop.kind === 'note'
      ? '备注与标签'
      : pop.kind === 'forward'
        ? pop.title
        : pop.kind === 'room'
          ? fallbackRoom?.title || '会话信息'
          : '资料';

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
                onBackToLatest={() => {
                  if (!roomId) return;
                  if (aroundId) navigate(`/chat/${encodeURIComponent(roomId)}`, { replace: true });
                  void loadRoomWindow(roomId, {
                    sender: senderFilter?.handle ?? null,
                    jump: hasNewer,
                    jumpDir: 'down',
                  });
                }}
                onToggleOcr={(k) => setOcrOpen((prev) => ({ ...prev, [k]: !prev[k] }))}
                onOpenViewer={(m) => void handleOpenRoomViewer(m, timelineRef.current)}
                onOpenProfile={(handle, anchor) => {
                  setLoadedProfile(null);
                  setPop({ kind: 'person', handle, fromHeader: false, at: anchor, side: 'right' });
                }}
                onOpenRoomProfile={(anchor) =>
                  setPop({ kind: 'room', fromHeader: false, at: anchor, side: 'right' })
                }
                onOpenMenu={openMsgContextMenu}
                onCopy={handleCopyMessage}
                onOpenNote={(m, anchor) => setPop({ kind: 'note', message: m, at: anchor })}
                onOnlySender={(m) =>
                  setSenderFilter({ handle: m.sender, name: m.sender_name || m.sender })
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
                {activeRoom && (
                  <Button
                    text={activeRoom.title}
                    sub={
                      activeRoom.kind === 'group' && activeRoom.member_count > 0
                        ? `${activeRoom.member_count} 人`
                        : undefined
                    }
                    after="more"
                    label="会话信息"
                    onPress={(e) => {
                      const anchor = at(e);
                      if (activeRoom.kind === 'person') {
                        setLoadedProfile(null);
                        setPop({
                          kind: 'person',
                          handle: activeRoom.room_id,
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
                      onPress={() => setSenderFilter(null)}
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
              onOpenViewer={(m) => void handleOpenRoomViewer(m, drawerScrRef.current)}
              onOpenProfile={(handle, anchor) => {
                setLoadedProfile(null);
                setPop({ kind: 'person', handle, fromHeader: false, at: anchor, side: 'right' });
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
              setMessages((prev) => {
                const next = prev.map((m) =>
                  m.id === id
                    ? { ...m, note, tags_json: tags.length ? JSON.stringify(tags) : null }
                    : m
                );
                if (roomId && !senderFilter && !aroundId) {
                  roomMessageCache.set(roomId, next);
                }
                return next;
              });
            }}
          />
        )}
        {pop?.kind === 'forward' && (
          <ForwardContent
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
