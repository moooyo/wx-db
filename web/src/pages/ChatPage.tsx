import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  apiJson,
  dayToLocalUnixStart,
  fmtDateKey,
  fmtFullDate,
  fmtMonthKey,
  isPlayableVideo,
  navigate,
  prefersReducedMotion,
  qs,
} from '../lib/api';
import { getPageState, savePageState } from '../lib/pageMemory';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  ForwardPopoverState,
  LightboxMedia,
  MessageDetailPopoverState,
  ProfilePopoverState,
  RoomMediaPage,
  RoomSummary,
  SenderFilterState,
  ShowToastFn,
  WebMessageRow,
} from '../lib/ui-types';
import { EmptyState } from '../components/Motion';
import {
  ContextMenu,
  ForwardPopover,
  MessageDetailPopover,
  ProfilePopover,
} from '../components/Overlays';
import { ChatHeader, ChatToolbar } from './chat/ChatHeader';
import { ChatTimeline } from './chat/ChatTimeline';
import { RoomCalendarPopover } from './chat/RoomCalendarPopover';
import { RoomListSidebar } from './chat/RoomListSidebar';
import { RoomMediaDrawer } from './chat/RoomMediaDrawer';
import { RoomProfilePopover } from './chat/RoomProfilePopover';

export interface ChatPageProps {
  roomId: string | null;
  aroundId: string | null;
  onOpenLightbox: (media: LightboxMedia) => void;
  showToast: ShowToastFn;
}

const PAGE_LIMIT = 60;
const FAR_MAX_INT = 9_000_000_000_000;

export function ChatPage({ roomId, aroundId, onOpenLightbox, showToast }: ChatPageProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const timelineRef = useRef<HTMLDivElement>(null);

  const [roomsCache, setRoomsCache] = useState<RoomSummary[]>([]);
  const [activeRoom, setActiveRoom] = useState<RoomSummary | null>(null);
  const [messages, setMessages] = useState<WebMessageRow[]>([]);
  const [loading, setLoading] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [loadingNewer, setLoadingNewer] = useState(false);
  const [hasOlder, setHasOlder] = useState(true);
  const [hasNewer, setHasNewer] = useState(false);
  const [awayFromBottom, setAwayFromBottom] = useState(false);

  const [senderFilter, setSenderFilter] = useState<
    (SenderFilterState & { avatar?: string | null }) | null
  >(null);
  const [infoOpen, setInfoOpen] = useState<boolean>(() => {
    const saved = getPageState<boolean>('chat:infoOpen');
    if (saved !== undefined) return saved;
    return typeof window !== 'undefined' ? window.innerWidth > 1180 : true;
  });
  const [movedSide, setMovedSide] = useState(false);
  const [calendarOpen, setCalendarOpen] = useState(false);
  const [visibleDay, setVisibleDay] = useState<string | null>(null);
  const [visibleYm, setVisibleYm] = useState<string>(() => fmtMonthKey(Date.now() / 1000));
  const [visibleDateLabel, setVisibleDateLabel] = useState<string>('');
  const [jumpKey, setJumpKey] = useState(0);
  const [jumpDirY, setJumpDirY] = useState('22px');

  const [flashMsgId, setFlashMsgId] = useState<number | null>(null);
  const [ocrOpen, setOcrOpen] = useState<Record<string, boolean>>({});
  const [msgMenu, setMsgMenu] = useState<{ message: WebMessageRow; rect: AnchorRect } | null>(null);
  const [detailPop, setDetailPop] = useState<MessageDetailPopoverState | null>(null);
  const [profilePop, setProfilePop] = useState<ProfilePopoverState | null>(null);
  const [roomProfileRect, setRoomProfileRect] = useState<AnchorRect | null>(null);
  const [forwardPop, setForwardPop] = useState<ForwardPopoverState | null>(null);

  const reqSeqRef = useRef(0);
  const flashTimerRef = useRef<number | null>(null);
  const narrowRef = useRef<boolean | undefined>(undefined);
  const pinnedToBottomRef = useRef(true);
  const pendingScrollRef = useRef<
    | { kind: 'bottom' }
    | { kind: 'msg'; id: number; ratio: number }
    | { kind: 'day'; id: number }
    | { kind: 'keep'; anchorId: number; anchorOffset: number; prevHeight: number; prevTop: number }
    | null
  >(null);

  // Sync responsive info drawer state on width crossing 1180px
  useEffect(() => {
    const el = rootRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      const narrow = el.offsetWidth <= 1180;
      const first = narrowRef.current === undefined;
      if (narrow === narrowRef.current) return;
      narrowRef.current = narrow;
      if (narrow || !first) {
        setInfoOpen(!narrow);
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  // Auto-select first room on desktop when landing at /chat
  const handleRoomsLoaded = useCallback(
    (list: RoomSummary[]) => {
      setRoomsCache(list);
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

  // Keep activeRoom synced with roomId + roomsCache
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
    if (flashTimerRef.current) window.clearTimeout(flashTimerRef.current);
    setFlashMsgId(id);
    flashTimerRef.current = window.setTimeout(() => setFlashMsgId(null), 2200);
  }, []);

  const updateDateFromMessages = useCallback((rows: WebMessageRow[], atBottom: boolean) => {
    const pick = atBottom ? rows[rows.length - 1] : rows[0];
    if (!pick) return;
    setVisibleDay(fmtDateKey(pick.sent_ts));
    setVisibleYm(fmtMonthKey(pick.sent_ts));
    setVisibleDateLabel(fmtFullDate(pick.sent_ts));
  }, []);

  // Load initial messages (either latest or around anchor)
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
      setLoading(true);
      setLoadingOlder(false);
      setLoadingNewer(false);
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
        setMessages(list);
        updateDateFromMessages(list, !opts.around);
      } catch {
        if (seq === reqSeqRef.current) setMessages([]);
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [triggerFlash, updateDateFromMessages]
  );

  // Reload whenever roomId, aroundId, or senderFilter changes
  useEffect(() => {
    setCalendarOpen(false);
    setMsgMenu(null);
    setDetailPop(null);
    setProfilePop(null);
    setRoomProfileRect(null);
    setForwardPop(null);
    if (!roomId) {
      setMessages([]);
      return;
    }
    const anchor = aroundId && /^\d+$/.test(aroundId) ? Number(aroundId) : null;
    void loadRoomWindow(roomId, {
      around: anchor,
      sender: senderFilter?.handle ?? null,
      jump: Boolean(anchor),
    });
  }, [roomId, aroundId, senderFilter?.handle, loadRoomWindow]);

  // Reset sender filter when changing rooms
  useEffect(() => {
    setSenderFilter(null);
  }, [roomId]);

  // Keep latest message fully in view if the timeline resizes while pinned at bottom
  useEffect(() => {
    const sc = timelineRef.current;
    if (!sc || typeof ResizeObserver === 'undefined') return;
    let prevW = sc.clientWidth;
    let prevH = sc.clientHeight;
    const ro = new ResizeObserver(() => {
      if (sc.clientWidth === prevW && sc.clientHeight === prevH) return;
      prevW = sc.clientWidth;
      prevH = sc.clientHeight;
      if (pinnedToBottomRef.current && !pendingScrollRef.current) {
        sc.scrollTop = sc.scrollHeight;
      }
    });
    ro.observe(sc);
    return () => ro.disconnect();
  }, [roomId]);

  // Settle scroll position synchronously after messages render (zero visible jump!)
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
          el.getBoundingClientRect().top - sc.getBoundingClientRect().top - sc.clientHeight * pend.ratio;
      }
      return;
    }
    if (pend.kind === 'day') {
      const el = sc.querySelector<HTMLElement>(`[data-mid="${pend.id}"]`);
      if (el) {
        sc.scrollTop += el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 72;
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

  // Jump to a specific calendar day (`YYYY-MM-DD`) using after_ts + older backfill
  const handlePickCalendarDay = useCallback(
    async (ymd: string) => {
      if (!roomId) return;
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
          showToast('当天没有找到消息');
          setLoading(false);
          return;
        }
        // Backfill one small page above so the user can scroll up immediately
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
        setVisibleYm(ymd.slice(0, 7));
        setVisibleDateLabel(fmtFullDate(firstTarget.sent_ts));
        setMessages(merged);
      } finally {
        if (seq === reqSeqRef.current) setLoading(false);
      }
    },
    [roomId, visibleDay, showToast]
  );

  // Prepend older messages preserving exact viewport anchor
  const loadOlder = useCallback(async () => {
    if (!roomId || loadingOlder || !hasOlder || messages.length === 0) return;
    const sc = timelineRef.current;
    const first = messages[0];
    setLoadingOlder(true);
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
        const fresh = older.filter((m) => !seen.has(m.id));
        return [...fresh, ...prev];
      });
    } finally {
      setLoadingOlder(false);
    }
  }, [roomId, loadingOlder, hasOlder, messages, senderFilter?.handle]);

  // Append newer messages when browsing history
  const loadNewer = useCallback(async () => {
    if (!roomId || loadingNewer || !hasNewer || messages.length === 0) return;
    const last = messages[messages.length - 1];
    setLoadingNewer(true);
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
    } finally {
      setLoadingNewer(false);
    }
  }, [roomId, loadingNewer, hasNewer, messages, senderFilter?.handle]);

  // Track visible message date & edge infinite pagination on scroll
  const handleTimelineScroll = useCallback(() => {
    const sc = timelineRef.current;
    if (!sc || pendingScrollRef.current) return;
    const top = sc.getBoundingClientRect().top;
    const anchors = sc.querySelectorAll<HTMLElement>('[data-day]');
    let foundDay: string | null = null;
    let foundYm: string | null = null;
    let foundTs = 0;
    for (let i = 0; i < anchors.length; i++) {
      const a = anchors[i];
      if (a.getBoundingClientRect().top - top <= 140) {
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

    const distBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight;
    pinnedToBottomRef.current = !hasNewer && distBottom <= 48;
    setAwayFromBottom(hasNewer || distBottom > 180);

    if (sc.scrollTop < 160 && hasOlder && !loadingOlder) {
      void loadOlder();
    } else if (distBottom < 260 && hasNewer && !loadingNewer) {
      void loadNewer();
    }
  }, [visibleDay, hasOlder, hasNewer, loadingOlder, loadingNewer, loadOlder, loadNewer]);

  // Jump to quote / drawer message: smooth scroll if loaded, else load around anchor with fade-in
  const handleJumpToMessage = useCallback(
    (targetId: number) => {
      if (rootRef.current && rootRef.current.offsetWidth < 1180) {
        setInfoOpen(false);
      }
      const sc = timelineRef.current;
      const existing = sc?.querySelector<HTMLElement>(`[data-mid="${targetId}"]`);
      if (sc && existing) {
        const delta =
          existing.getBoundingClientRect().top -
          sc.getBoundingClientRect().top -
          sc.clientHeight * 0.34;
        sc.scrollBy({
          top: delta,
          behavior: prefersReducedMotion() ? 'auto' : 'smooth',
        });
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
    [roomId, loadRoomWindow, triggerFlash]
  );

  // Room-wide Lightbox opener (fetches room image+video list so Prev/Next spans the whole conversation!)
  const handleOpenRoomLightbox = useCallback(
    async (clicked: LightboxMedia) => {
      const getThumbRect = (item: LightboxMedia): AnchorRect | null => {
        const root = rootRef.current;
        if (!root) return null;
        const el =
          root.querySelector<HTMLElement>(`[data-thumb-sha="${CSS.escape(item.sha256)}"]`) ||
          (item.thumbSha256
            ? root.querySelector<HTMLElement>(`[data-thumb-sha="${CSS.escape(item.thumbSha256)}"]`)
            : null);
        return el ? el.getBoundingClientRect() : null;
      };

      // Open immediately with clicked item, then enrich gallery across room if available
      if (!roomId) {
        onOpenLightbox({ ...clicked, getThumbRect });
        return;
      }

      try {
        const [imgs, vids] = await Promise.all([
          apiJson<RoomMediaPage>(
            `/api/rooms/${encodeURIComponent(roomId)}/media?kind=image&limit=120&count=0`
          ).catch(() => ({ items: [] as RoomMediaPage['items'], total: null, next_cursor: null })),
          apiJson<RoomMediaPage>(
            `/api/rooms/${encodeURIComponent(roomId)}/media?kind=video&limit=60&count=0`
          ).catch(() => ({ items: [] as RoomMediaPage['items'], total: null, next_cursor: null })),
        ]);

        const gallery: LightboxMedia[] = [];
        const combined = [
          ...imgs.items.map((it) => ({ it, kind: 'image' as const })),
          ...vids.items.map((it) => ({ it, kind: 'video' as const })),
        ].sort((a, b) => a.it.sent_ts - b.it.sent_ts || a.it.message_id - b.it.message_id);

        // Cross-enrich gallery items with liveVideoSha256 & senderAvatar from loaded messages
        const loadedById = new Map<number, WebMessageRow>();
        for (const msg of messages) loadedById.set(msg.id, msg);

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
            kind === 'image' && loadedMsg
              ? loadedMsg.attachments?.find(
                  (a) => (a.role === 'live_video' || a.slot === 'main_live_video') && a.blob_sha256
                )?.blob_sha256 || null
              : null;
          gallery.push({
            sha256: sha,
            thumbSha256: it.thumb_sha256,
            liveVideoSha256: pairedLiveSha,
            kind,
            coverOnly: kind === 'video' && !playable,
            notice: kind === 'video' && !playable ? '视频没有存下来，只有封面' : undefined,
            durationMs: it.duration_ms,
            roomId,
            messageId: it.message_id,
            senderName: it.sender_name,
            senderAvatar: loadedMsg?.sender_avatar ?? null,
            sentTs: it.sent_ts,
            width: it.width,
            height: it.height,
          });
        }

        let foundIdx = gallery.findIndex(
          (g) => g.sha256 === clicked.sha256 && (!clicked.messageId || g.messageId === clicked.messageId)
        );
        if (foundIdx < 0) {
          foundIdx = gallery.findIndex((g) => g.sha256 === clicked.sha256);
        }
        if (foundIdx >= 0) {
          // Preserve liveVideoSha256 / senderAvatar from clicked item
          gallery[foundIdx] = { ...gallery[foundIdx], ...clicked };
          onOpenLightbox({
            ...gallery[foundIdx],
            items: gallery,
            index: foundIdx,
            originRect: clicked.originRect,
            getThumbRect,
          });
          return;
        }
      } catch {
        // fall through to single-item open
      }

      onOpenLightbox({ ...clicked, getThumbRect });
    },
    [roomId, messages, onOpenLightbox]
  );

  const handleCopyMessage = useCallback(
    (m: WebMessageRow) => {
      const txt = m.text || m.attachments?.[0]?.ocr_text || m.attachments?.[0]?.transcript_text || '';
      if (!txt) {
        showToast('这条消息没有文字');
        return;
      }
      navigator.clipboard
        ?.writeText(txt)
        .then(() => showToast('已复制'))
        .catch(() => showToast('复制失败', 'error'));
    },
    [showToast]
  );

  const msgMenuItems = useMemo(() => {
    if (!msgMenu) return [];
    const m = msgMenu.message;
    const rect = msgMenu.rect;
    const items = [
      { label: '复制', onSelect: () => handleCopyMessage(m) },
      { label: '备注与标签', onSelect: () => setDetailPop({ message: m, rect }) },
    ];
    if (activeRoom?.kind === 'group' && !m.outgoing && !senderFilter) {
      const name = m.sender_name || m.sender;
      items.push({
        label: `只看${name}`,
        onSelect: () =>
          setSenderFilter({ handle: m.sender, name, avatar: m.sender_avatar }),
      });
    }
    return items;
  }, [msgMenu, activeRoom?.kind, senderFilter, handleCopyMessage]);

  const fallbackRoom: RoomSummary | null = useMemo(() => {
    if (activeRoom) return activeRoom;
    if (!roomId) return null;
    return {
      room_id: roomId,
      title: roomId,
      kind: roomId.endsWith('@chatroom') || roomId.endsWith('@im.chatroom') ? 'group' : 'person',
      avatar_sha256: null,
      announcement: null,
      announcement_editor: null,
      announcement_ts: null,
      owner: null,
      signature: null,
      region: null,
      labels_json: null,
      pinned_ts: null,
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
  }, [activeRoom, roomId]);

  const dateBtnText =
    visibleDateLabel || (fallbackRoom?.last_ts ? fmtFullDate(fallbackRoom.last_ts) : '跳转日期');

  return (
    <div ref={rootRef} class={`wx ${roomId ? 'in' : ''}`}>
      <div class={`stage ${movedSide ? 'mv' : ''}`}>
        <RoomListSidebar
          activeRoomId={roomId}
          onSelectRoom={(r) => {
            setActiveRoom(r);
            navigate(`/chat/${encodeURIComponent(r.room_id)}`);
          }}
          onRoomsLoaded={handleRoomsLoaded}
          showToast={showToast}
        />

        <main
          class={`main hasp tb ${infoOpen ? '' : 'off'}`}
          aria-label={fallbackRoom?.title || '聊天'}
        >
          {fallbackRoom ? (
            <>
              <ChatTimeline
                timelineRef={timelineRef}
                roomId={fallbackRoom.room_id}
                roomKind={fallbackRoom.kind}
                firstTs={fallbackRoom.first_ts}
                messages={messages}
                loading={loading}
                loadingOlder={loadingOlder}
                loadingNewer={loadingNewer}
                hasOlder={hasOlder}
                hasNewer={hasNewer}
                awayFromBottom={awayFromBottom}
                jumpKey={jumpKey}
                jumpDirY={jumpDirY}
                flashMsgId={flashMsgId}
                ocrOpen={ocrOpen}
                onScroll={handleTimelineScroll}
                onBackToLatest={() => {
                  if (!roomId) return;
                  if (aroundId) {
                    navigate(`/chat/${encodeURIComponent(roomId)}`, { replace: true });
                  }
                  void loadRoomWindow(roomId, {
                    sender: senderFilter?.handle ?? null,
                    jump: hasNewer,
                    jumpDir: 'down',
                  });
                }}
                onToggleOcr={(k) => setOcrOpen((prev) => ({ ...prev, [k]: !prev[k] }))}
                onOpenLightbox={(m) => void handleOpenRoomLightbox(m)}
                onOpenProfile={(handle, rect) => setProfilePop({ handle, rect })}
                onOpenMenu={(m, rect) => setMsgMenu({ message: m, rect })}
                onOpenDetail={(m, rect) => setDetailPop({ message: m, rect })}
                onOpenForward={(title, items, rect, attachments, messageId) =>
                  setForwardPop({ title, items, rect, attachments, messageId })
                }
                onJumpToMessage={handleJumpToMessage}
              />

              <ChatHeader
                room={fallbackRoom}
                senderFilter={senderFilter}
                onClearSenderFilter={() => setSenderFilter(null)}
                onOpenRoomProfile={(rect) => setRoomProfileRect(rect)}
                onBackMobile={() => navigate('/chat')}
              />
            </>
          ) : (
            <EmptyState text="选择一个会话开始浏览" />
          )}
        </main>

        {fallbackRoom && (
          <>
            <RoomMediaDrawer
              room={fallbackRoom}
              open={infoOpen}
              onOpenLightbox={(m) => void handleOpenRoomLightbox(m)}
              onOpenProfile={(handle, rect) => setProfilePop({ handle, rect })}
              onJumpToMessage={handleJumpToMessage}
            />

            <ChatToolbar
              roomId={fallbackRoom.room_id}
              dateLabel={dateBtnText}
              calendarOpen={calendarOpen}
              infoOpen={infoOpen}
              onToggleCalendar={() => setCalendarOpen((v) => !v)}
              onToggleInfo={() => {
                setMovedSide(true);
                setInfoOpen((v) => {
                  const next = !v;
                  savePageState('chat:infoOpen', next);
                  return next;
                });
              }}
            />

            {calendarOpen && (
              <RoomCalendarPopover
                roomId={fallbackRoom.room_id}
                activeYm={visibleYm}
                activeDay={visibleDay}
                onPickDay={(ymd) => void handlePickCalendarDay(ymd)}
                onClose={() => setCalendarOpen(false)}
              />
            )}
          </>
        )}
      </div>

      {msgMenu && (
        <ContextMenu
          anchorRect={msgMenu.rect}
          items={msgMenuItems}
          onClose={() => setMsgMenu(null)}
        />
      )}

      {detailPop && (
        <MessageDetailPopover
          message={detailPop.message}
          anchorRect={detailPop.rect}
          onClose={() => setDetailPop(null)}
          onSaved={({ note, tags }) => {
            const id = detailPop.message.id;
            setMessages((prev) =>
              prev.map((m) =>
                m.id === id
                  ? { ...m, note, tags_json: tags.length ? JSON.stringify(tags) : null }
                  : m
              )
            );
          }}
        />
      )}

      {profilePop && (
        <ProfilePopover
          handle={profilePop.handle}
          anchorRect={profilePop.rect}
          onClose={() => setProfilePop(null)}
          onOnlySender={
            activeRoom?.kind === 'group'
              ? (handle, name) => setSenderFilter({ handle, name })
              : undefined
          }
        />
      )}

      {roomProfileRect && fallbackRoom && (
        <RoomProfilePopover
          room={fallbackRoom}
          anchorRect={roomProfileRect}
          onClose={() => setRoomProfileRect(null)}
          onPinnedChange={(pinned_ts) =>
            setActiveRoom((prev) => (prev ? { ...prev, pinned_ts } : prev))
          }
          showToast={showToast}
        />
      )}

      {forwardPop && (
        <ForwardPopover
          title={forwardPop.title}
          items={forwardPop.items}
          attachments={forwardPop.attachments}
          messageId={forwardPop.messageId}
          roomId={roomId}
          anchorRect={forwardPop.rect}
          onClose={() => setForwardPop(null)}
          onOpenLightbox={(m) => void handleOpenRoomLightbox(m)}
        />
      )}
    </div>
  );
}
