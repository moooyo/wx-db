import type { JSX, RefObject } from 'preact';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { fmtDateKey } from '../../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../../lib/ui-types';
import { EmptyState, LoadingState } from '../../components/Motion';
import { MessageBubble } from './MessageBubble';

const VIRTUAL_THRESHOLD = 80;
const OVERSCAN_PX = 900;
const ROW_GAP = 4;
const TIME_DIVIDER_GAP_SECS = 300;

export type DividerKind = 'none' | 'date' | 'time';

export interface ChatTimelineHandle {
  scrollToMessage: (targetId: number) => boolean;
  preparePrependAnchor: () => void;
  releaseBottomPin: () => void;
}

export interface ChatTimelineProps {
  roomId: string;
  isGroup: boolean;
  aroundId: string | null;
  senderFilterHandle: string | null;
  messages: WebMessageRow[];
  loadingMsgs: boolean;
  loadingOlder: boolean;
  hasNewer: boolean;
  flashId: number | null;
  ocrOpen: Record<string, boolean>;
  handleRef: RefObject<ChatTimelineHandle | null>;
  onLoadOlder: () => void;
  onLoadNewer: () => void;
  onToggleOcr: (key: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
  onOpenDetail: (message: WebMessageRow, rect: AnchorRect) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    rect: AnchorRect,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onJumpToMessage: (msgId: number) => void;
}

function estimateRowHeight(m: WebMessageRow, divider: DividerKind, isGroup: boolean): number {
  let h = divider === 'date' ? 46 : divider === 'time' ? 34 : 0;
  const isSystem =
    m.msg_type === 10000 ||
    m.msg_type === 10002 ||
    (m.msg_type === 49 && m.sub_type === 62);
  if (isSystem) return h + 32;

  const hasHead = (isGroup && !m.outgoing) || m.recalled;
  h += hasHead ? 72 : 56;
  if (m.reply_preview) h += 36;
  if (m.sticker_sha256) h += 116;
  else if (m.forwarded_json) h += 126;
  else if (m.rich?.kind === 'transfer' || m.rich?.kind === 'red_packet') h += 124;
  else if (m.rich?.kind === 'location' || m.rich?.kind === 'link_card') h += 130;
  else if (m.articles && m.articles.length > 0) h += 112 + (m.articles.length - 1) * 44;
  else if (m.text) {
    const lines = Math.max(1, Math.min(12, m.text.split('\n').length + Math.floor(m.text.length / 32)));
    h += Math.max(0, lines - 1) * 24;
  }

  for (const a of m.attachments || []) {
    if (a.role === 'live_video' || a.slot === 'main_live_video') continue;
    if (a.role === 'image') h += 224;
    else if (a.role === 'video') h += 168;
    else if (a.role === 'voice') h += 118;
    else h += 76;
  }
  if (m.note || (m.tags_json && m.tags_json.length > 2)) h += 28;
  return h;
}

function findIndexAtOffset(offsets: number[], targetY: number): number {
  let lo = 0;
  let hi = offsets.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >>> 1;
    if (offsets[mid] <= targetY) lo = mid;
    else hi = mid - 1;
  }
  return lo;
}

function scrollElementToCenter(
  scroller: HTMLElement,
  target: HTMLElement,
  behavior: ScrollBehavior
): number {
  const scrollerRect = scroller.getBoundingClientRect();
  const targetRect = target.getBoundingClientRect();
  const targetTopInScroller = targetRect.top - scrollerRect.top + scroller.scrollTop;
  const desiredTop = targetTopInScroller - (scroller.clientHeight - targetRect.height) / 2;
  const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
  const clamped = Math.max(0, Math.min(maxTop, desiredTop));
  if (behavior === 'smooth') {
    scroller.scrollTo({ top: clamped, behavior: 'smooth' });
  } else {
    scroller.scrollTop = clamped;
  }
  return scroller.scrollTop;
}

/**
 * Dynamic-height windowed virtualized chat timeline.
 * Keeps mounted DOM nodes bounded when hundreds/thousands of messages are loaded,
 * while preserving date dividers, jump-to-message scroll targeting, highlight flash,
 * initial bottom pinning while lazy media settles, and prepend-older scroll anchoring.
 */
export function ChatTimeline({
  roomId,
  isGroup,
  aroundId,
  senderFilterHandle,
  messages,
  loadingMsgs,
  loadingOlder,
  hasNewer,
  flashId,
  ocrOpen,
  handleRef,
  onLoadOlder,
  onLoadNewer,
  onToggleOcr,
  onOpenLightbox,
  onOpenProfile,
  onOpenDetail,
  onOpenForward,
  onJumpToMessage,
}: ChatTimelineProps) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const innerRef = useRef<HTMLDivElement>(null);

  const heightsRef = useRef<Map<number, number>>(new Map());
  const rowNodesRef = useRef<Map<number, HTMLDivElement>>(new Map());
  const rowObserverRef = useRef<ResizeObserver | null>(null);
  const measureRafRef = useRef<number | null>(null);
  const scrollRafRef = useRef<number | null>(null);

  const initialBottomRef = useRef(false);
  const pinBottomRef = useRef(false);
  const pendingAroundRef = useRef<number | null>(null);
  const pinTargetRef = useRef<number | null>(null);
  const pendingVirtualTargetRef = useRef<number | null>(null);
  const lastBottomScrollRef = useRef(0);
  const lastPinScrollRef = useRef(0);
  const suppressLoadUntilRef = useRef(0);
  const prependAnchorRef = useRef<{
    prevScrollHeight: number;
    prevScrollTop: number;
    anchorMsgId: number | null;
    anchorOffsetTop: number;
    hasAnchorOffset: boolean;
  } | null>(null);

  const [measureTick, setMeasureTick] = useState(0);
  const [windowRange, setWindowRange] = useState<{ start: number; end: number }>({
    start: 0,
    end: 60,
  });

  const virtualActive = messages.length > VIRTUAL_THRESHOLD;

  // Precompute WeChat-style date/time dividers: new calendar day shows date + time,
  // same-day gaps >= 5 minutes show a centered HH:MM marker.
  const dividers = useMemo<DividerKind[]>(() => {
    const kinds: DividerKind[] = new Array(messages.length);
    let prevDay: string | null = null;
    let lastShownTs: number | null = null;
    for (let i = 0; i < messages.length; i++) {
      const ts = messages[i].sent_ts;
      const dk = fmtDateKey(ts);
      if (dk !== prevDay) {
        kinds[i] = 'date';
        prevDay = dk;
        lastShownTs = ts;
      } else if (lastShownTs == null || ts - lastShownTs >= TIME_DIVIDER_GAP_SECS) {
        kinds[i] = 'time';
        lastShownTs = ts;
      } else {
        kinds[i] = 'none';
      }
    }
    return kinds;
  }, [messages]);

  // Compute cumulative Y offsets from measured heights (with smart estimates for unmeasured rows).
  const layout = useMemo(() => {
    const n = messages.length;
    const offsets = new Array<number>(n);
    const heights = new Array<number>(n);
    let y = 0;
    const cache = heightsRef.current;
    for (let i = 0; i < n; i++) {
      offsets[i] = y;
      const h = cache.get(messages[i].id) ?? estimateRowHeight(messages[i], dividers[i], isGroup);
      heights[i] = h;
      y += h + ROW_GAP;
    }
    return { offsets, heights, totalHeight: Math.max(0, y - (n > 0 ? ROW_GAP : 0)) };
  }, [messages, dividers, isGroup, measureTick]);

  const layoutRef = useRef(layout);
  layoutRef.current = layout;

  const computeWindowForScroll = useCallback(
    (scrollTop: number, viewH: number, count: number): { start: number; end: number } => {
      if (count <= VIRTUAL_THRESHOLD) return { start: 0, end: count };
      const { offsets } = layoutRef.current;
      if (offsets.length !== count) {
        return { start: Math.max(0, count - 50), end: count };
      }
      const startY = Math.max(0, scrollTop - OVERSCAN_PX);
      const endY = scrollTop + viewH + OVERSCAN_PX;
      const start = Math.max(0, findIndexAtOffset(offsets, startY));
      const end = Math.min(count, findIndexAtOffset(offsets, endY) + 2);
      return { start, end };
    },
    []
  );

  const syncWindow = useCallback(() => {
    const scroller = scrollerRef.current;
    if (!scroller || messages.length <= VIRTUAL_THRESHOLD) return;
    const next = computeWindowForScroll(
      scroller.scrollTop,
      scroller.clientHeight || 720,
      messages.length
    );
    setWindowRange((prev) =>
      prev.start === next.start && prev.end === next.end ? prev : next
    );
  }, [messages.length, computeWindowForScroll]);

  const scrollTimelineToBottom = useCallback(() => {
    const el = scrollerRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    lastBottomScrollRef.current = el.scrollTop;
  }, []);

  // Reset measured cache and scroll flags whenever the room/around/sender query changes.
  useLayoutEffect(() => {
    heightsRef.current.clear();
    prependAnchorRef.current = null;
    pendingVirtualTargetRef.current = null;
    suppressLoadUntilRef.current = 0;
    const anchor = aroundId ? Number(aroundId) : null;
    const validAnchor = anchor != null && Number.isFinite(anchor) ? anchor : null;
    initialBottomRef.current = validAnchor == null;
    pinBottomRef.current = validAnchor == null;
    pendingAroundRef.current = validAnchor;
    pinTargetRef.current = validAnchor;
  }, [roomId, aroundId, senderFilterHandle]);

  // Shared ResizeObserver measuring all currently mounted message wrappers.
  useEffect(() => {
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver((entries) => {
      const scroller = scrollerRef.current;
      const scrollerTop = scroller ? scroller.getBoundingClientRect().top : 0;
      let changed = false;
      let aboveDelta = 0;
      const pinned = pinBottomRef.current || pinTargetRef.current != null;

      for (const entry of entries) {
        const el = entry.target as HTMLElement;
        const idAttr = el.dataset.msgId;
        if (!idAttr) continue;
        const id = Number(idAttr);
        const nextH = Math.round(el.offsetHeight);
        if (nextH <= 0) continue;
        const prevH = heightsRef.current.get(id);
        if (prevH !== nextH) {
          heightsRef.current.set(id, nextH);
          changed = true;
          if (scroller && !pinned && prevH !== undefined) {
            if (el.getBoundingClientRect().top < scrollerTop) {
              aboveDelta += nextH - prevH;
            }
          }
        }
      }

      if (aboveDelta !== 0 && scroller && !pinned) {
        scroller.scrollTop += aboveDelta;
      }
      if (changed && measureRafRef.current == null) {
        measureRafRef.current = requestAnimationFrame(() => {
          measureRafRef.current = null;
          setMeasureTick((t) => t + 1);
        });
      }
    });

    rowObserverRef.current = ro;
    rowNodesRef.current.forEach((node) => ro.observe(node));

    return () => {
      ro.disconnect();
      rowObserverRef.current = null;
      if (measureRafRef.current != null) {
        cancelAnimationFrame(measureRafRef.current);
        measureRafRef.current = null;
      }
    };
  }, []);

  const bindRowRef = useCallback((id: number, el: HTMLDivElement | null) => {
    const prev = rowNodesRef.current.get(id);
    if (prev && prev !== el) {
      rowObserverRef.current?.unobserve(prev);
      rowNodesRef.current.delete(id);
    }
    if (el) {
      rowNodesRef.current.set(id, el);
      const h = Math.round(el.offsetHeight);
      if (h > 0 && heightsRef.current.get(id) !== h) {
        heightsRef.current.set(id, h);
      }
      rowObserverRef.current?.observe(el);
    }
  }, []);

  // Scroll to target message (virtualization-aware).
  const scrollToMessage = useCallback(
    (targetId: number, behavior: ScrollBehavior = 'smooth'): boolean => {
      const idx = messages.findIndex((m) => m.id === targetId);
      if (idx === -1) return false;
      pinBottomRef.current = false;
      const scroller = scrollerRef.current;
      if (!scroller) return false;
      const existing = document.getElementById(`msg-${targetId}`);
      if (existing) {
        pendingVirtualTargetRef.current = null;
        if (behavior === 'smooth') {
          pinTargetRef.current = null;
          suppressLoadUntilRef.current = performance.now() + 700;
        }
        lastPinScrollRef.current = scrollElementToCenter(scroller, existing, behavior);
        return true;
      }
      const targetOffset = layoutRef.current.offsets[idx] ?? 0;
      const viewH = scroller.clientHeight || 720;
      if (behavior === 'smooth') {
        pinTargetRef.current = null;
      }
      suppressLoadUntilRef.current = performance.now() + 700;
      pendingVirtualTargetRef.current = targetId;
      scroller.scrollTop = Math.max(0, targetOffset - viewH * 0.42);
      lastPinScrollRef.current = scroller.scrollTop;
      setWindowRange(computeWindowForScroll(scroller.scrollTop, viewH, messages.length));
      return true;
    },
    [messages, computeWindowForScroll]
  );

  // Expose imperative actions to ChatPage.
  useEffect(() => {
    handleRef.current = {
      scrollToMessage: (targetId: number) => scrollToMessage(targetId, 'smooth'),
      preparePrependAnchor: () => {
        const el = scrollerRef.current;
        if (!el) return;
        const firstVisible = messages[0]?.id ?? null;
        const anchorEl =
          firstVisible != null ? document.getElementById(`msg-${firstVisible}`) : null;
        prependAnchorRef.current = {
          prevScrollHeight: el.scrollHeight,
          prevScrollTop: el.scrollTop,
          anchorMsgId: firstVisible,
          anchorOffsetTop: anchorEl
            ? anchorEl.getBoundingClientRect().top - el.getBoundingClientRect().top
            : 0,
          hasAnchorOffset: Boolean(anchorEl),
        };
      },
      releaseBottomPin: () => {
        pinBottomRef.current = false;
        pinTargetRef.current = null;
      },
    };
    return () => {
      handleRef.current = null;
    };
  }, [handleRef, scrollToMessage, messages]);

  // Handle initial bottom scroll, aroundId centering, and prepend-older scroll anchoring.
  useLayoutEffect(() => {
    const el = scrollerRef.current;
    if (!el || loadingMsgs) return;

    if (prependAnchorRef.current) {
      const snap = prependAnchorRef.current;
      prependAnchorRef.current = null;
      pinBottomRef.current = false;
      pinTargetRef.current = null;

      const anchorEl =
        snap.hasAnchorOffset && snap.anchorMsgId != null
          ? document.getElementById(`msg-${snap.anchorMsgId}`)
          : null;
      if (anchorEl) {
        const nextOffsetTop =
          anchorEl.getBoundingClientRect().top - el.getBoundingClientRect().top;
        el.scrollTop += nextOffsetTop - snap.anchorOffsetTop;
        if (messages.length > VIRTUAL_THRESHOLD) {
          setMeasureTick((t) => t + 1);
          setWindowRange(
            computeWindowForScroll(el.scrollTop, el.clientHeight || 720, messages.length)
          );
        }
        return;
      }

      if (messages.length > VIRTUAL_THRESHOLD && snap.anchorMsgId != null) {
        const newIdx = messages.findIndex((m) => m.id === snap.anchorMsgId);
        if (newIdx > 0) {
          const addedHeight = layoutRef.current.offsets[newIdx] ?? 0;
          el.scrollTop = snap.prevScrollTop + addedHeight;
          setWindowRange(
            computeWindowForScroll(el.scrollTop, el.clientHeight || 720, messages.length)
          );
          return;
        }
      }
      el.scrollTop = el.scrollHeight - snap.prevScrollHeight + snap.prevScrollTop;
      syncWindow();
      return;
    }

    if (pendingAroundRef.current != null && messages.length > 0) {
      const targetId = pendingAroundRef.current;
      pendingAroundRef.current = null;
      if (!scrollToMessage(targetId, 'auto')) {
        pinTargetRef.current = null;
      }
      return;
    }

    if (initialBottomRef.current && messages.length > 0) {
      initialBottomRef.current = false;
      if (messages.length > VIRTUAL_THRESHOLD) {
        setWindowRange({ start: Math.max(0, messages.length - 45), end: messages.length });
      }
      scrollTimelineToBottom();
      requestAnimationFrame(() => {
        if (pinBottomRef.current) {
          scrollTimelineToBottom();
          syncWindow();
        }
      });
    } else if (messages.length > VIRTUAL_THRESHOLD) {
      syncWindow();
    }
  }, [messages, loadingMsgs, computeWindowForScroll, scrollTimelineToBottom, scrollToMessage, syncWindow]);

  // Complete virtualized jump-to-message once the target row is mounted into the window.
  useLayoutEffect(() => {
    const targetId = pendingVirtualTargetRef.current;
    if (targetId == null) return;
    const scroller = scrollerRef.current;
    const mounted = document.getElementById(`msg-${targetId}`);
    if (!scroller || !mounted) return;
    pendingVirtualTargetRef.current = null;
    lastPinScrollRef.current = scrollElementToCenter(scroller, mounted, 'auto');
    syncWindow();
  }, [windowRange, messages, syncWindow]);

  // Keep aroundId anchor centered while lazy images/media settle.
  useEffect(() => {
    if (!roomId || loadingMsgs || !aroundId || messages.length === 0) return;
    const scroller = scrollerRef.current;
    const inner = innerRef.current;
    if (!scroller || !inner) return;

    const keepTargetCentered = () => {
      const targetId = pinTargetRef.current;
      if (targetId == null) return;
      const targetEl = document.getElementById(`msg-${targetId}`);
      if (!targetEl) return;
      lastPinScrollRef.current = scrollElementToCenter(scroller, targetEl, 'auto');
    };
    const releasePin = () => {
      pinTargetRef.current = null;
      suppressLoadUntilRef.current = 0;
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (
        e.key === 'ArrowUp' ||
        e.key === 'ArrowDown' ||
        e.key === 'PageUp' ||
        e.key === 'PageDown' ||
        e.key === 'Home' ||
        e.key === 'End' ||
        e.key === ' '
      ) {
        releasePin();
      }
    };

    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(keepTargetCentered);
      ro.observe(inner);
      ro.observe(scroller);
    }
    scroller.addEventListener('load', keepTargetCentered, true);
    scroller.addEventListener('wheel', releasePin, { passive: true });
    scroller.addEventListener('touchstart', releasePin, { passive: true });
    window.addEventListener('keydown', onKeyDown);

    const settleTimer = setTimeout(releasePin, 3000);
    return () => {
      clearTimeout(settleTimer);
      ro?.disconnect();
      scroller.removeEventListener('load', keepTargetCentered, true);
      scroller.removeEventListener('wheel', releasePin);
      scroller.removeEventListener('touchstart', releasePin);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [roomId, aroundId, senderFilterHandle, loadingMsgs, messages.length]);

  // Keep timeline pinned to the bottom while initial lazy images/media settle.
  useEffect(() => {
    if (!roomId || loadingMsgs || aroundId || messages.length === 0) return;
    const scroller = scrollerRef.current;
    const inner = innerRef.current;
    if (!scroller || !inner) return;

    const keepBottom = () => {
      if (pinBottomRef.current) scrollTimelineToBottom();
    };
    const releasePin = () => {
      pinBottomRef.current = false;
    };
    const onWheel = (e: WheelEvent) => {
      if (e.deltaY < 0) releasePin();
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'ArrowUp' || e.key === 'PageUp' || e.key === 'Home') releasePin();
    };

    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(keepBottom);
      ro.observe(inner);
      ro.observe(scroller);
    }
    scroller.addEventListener('load', keepBottom, true);
    scroller.addEventListener('wheel', onWheel, { passive: true });
    scroller.addEventListener('touchstart', releasePin, { passive: true });
    window.addEventListener('keydown', onKeyDown);

    const settleTimer = setTimeout(releasePin, 3000);
    return () => {
      clearTimeout(settleTimer);
      ro?.disconnect();
      scroller.removeEventListener('load', keepBottom, true);
      scroller.removeEventListener('wheel', onWheel);
      scroller.removeEventListener('touchstart', releasePin);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [roomId, aroundId, senderFilterHandle, loadingMsgs, messages.length, scrollTimelineToBottom]);

  // Re-sync visible window on container resize.
  useEffect(() => {
    const el = scrollerRef.current;
    if (!el || !virtualActive || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => syncWindow());
    ro.observe(el);
    return () => ro.disconnect();
  }, [virtualActive, syncWindow]);

  // Clean up any pending scroll window sync rAF on unmount.
  useEffect(() => {
    return () => {
      if (scrollRafRef.current != null) {
        cancelAnimationFrame(scrollRafRef.current);
        scrollRafRef.current = null;
      }
    };
  }, []);

  const handleToggleOcr = useCallback(
    (key: string) => {
      pinBottomRef.current = false;
      pinTargetRef.current = null;
      onToggleOcr(key);
    },
    [onToggleOcr]
  );

  // Collect timeline image/video items so Lightbox supports Prev/Next navigation within the room.
  const timelineGallery = useMemo<LightboxMedia[]>(() => {
    const out: LightboxMedia[] = [];
    for (const m of messages) {
      const atts = m.attachments || [];
      const liveAtt = atts.find(
        (a) => (a.role === 'live_video' || a.slot === 'main_live_video') && a.blob_sha256
      );
      for (const a of atts) {
        if (a.role === 'image' && a.blob_sha256) {
          out.push({
            sha256: a.blob_sha256,
            liveVideoSha256: liveAtt?.blob_sha256 || null,
            kind: 'image',
            roomId,
            messageId: m.id,
            alt: a.filename || `${m.sender_name || '联系人'} 发送的图片`,
          });
        } else if (a.role === 'video' && a.blob_sha256) {
          out.push({
            sha256: a.blob_sha256,
            kind: 'video',
            roomId,
            messageId: m.id,
            alt: a.filename || `${m.sender_name || '联系人'} 发送的视频`,
          });
        }
      }
    }
    return out;
  }, [messages, roomId]);

  const handleOpenLightboxWithGallery = useCallback(
    (media: LightboxMedia) => {
      if (media.items && media.items.length > 1) {
        onOpenLightbox(media);
        return;
      }
      if (timelineGallery.length > 1) {
        const idx = timelineGallery.findIndex(
          (it) =>
            it.sha256 === media.sha256 &&
            (media.messageId == null || it.messageId === media.messageId)
        );
        if (idx >= 0) {
          onOpenLightbox({ ...media, items: timelineGallery, index: idx });
          return;
        }
      }
      onOpenLightbox(media);
    },
    [onOpenLightbox, timelineGallery]
  );

  const handleScroll = (e: JSX.TargetedUIEvent<HTMLDivElement>) => {
    if (loadingMsgs || initialBottomRef.current) return;
    const el = e.currentTarget;
    if (virtualActive && scrollRafRef.current == null) {
      scrollRafRef.current = requestAnimationFrame(() => {
        scrollRafRef.current = null;
        syncWindow();
      });
    }

    if (pinBottomRef.current) {
      if (el.scrollTop < lastBottomScrollRef.current - 8) {
        pinBottomRef.current = false;
      } else {
        lastBottomScrollRef.current = el.scrollTop;
        return;
      }
    }
    if (pinTargetRef.current != null) {
      if (Math.abs(el.scrollTop - lastPinScrollRef.current) > 8) {
        pinTargetRef.current = null;
      } else {
        lastPinScrollRef.current = el.scrollTop;
        return;
      }
    }
    if (performance.now() < suppressLoadUntilRef.current) return;
    if (el.scrollTop < 120) onLoadOlder();
    if (hasNewer && el.scrollHeight - el.scrollTop - el.clientHeight < 120) onLoadNewer();
  };

  const renderStart = virtualActive ? Math.min(windowRange.start, messages.length) : 0;
  const renderEnd = virtualActive
    ? Math.min(Math.max(windowRange.end, renderStart), messages.length)
    : messages.length;

  const topSpacer = virtualActive && renderStart > 0 ? layout.offsets[renderStart] || 0 : 0;
  const renderedBottom =
    virtualActive && renderEnd > 0
      ? (layout.offsets[renderEnd - 1] || 0) + (layout.heights[renderEnd - 1] || 0)
      : 0;
  const bottomSpacer =
    virtualActive && renderEnd < messages.length
      ? Math.max(0, layout.totalHeight - renderedBottom)
      : 0;

  return (
    <div
      ref={scrollerRef}
      class="timeline-scroll"
      onScroll={handleScroll}
      onWheel={() => {
        suppressLoadUntilRef.current = 0;
      }}
      onTouchStart={() => {
        suppressLoadUntilRef.current = 0;
      }}
    >
      <div ref={innerRef} class="timeline-inner">
        {loadingOlder && (
          <div
            class="subtle mono"
            style={{ textAlign: 'center', padding: '10px', fontSize: 'var(--fs-meta)' }}
          >
            正在载入更早的消息…
          </div>
        )}

        {loadingMsgs ? (
          <LoadingState />
        ) : messages.length === 0 ? (
          <EmptyState text="暂无消息" />
        ) : (
          <>
            {topSpacer > 0 && (
              <div style={{ height: `${topSpacer}px`, flexShrink: 0 }} aria-hidden="true" />
            )}

            {messages.slice(renderStart, renderEnd).map((m, offset) => {
              const idx = renderStart + offset;
              const tailIdx = messages.length - 1 - idx;
              const riseDelay =
                !virtualActive && !aroundId && tailIdx < 10 ? (9 - Math.min(9, tailIdx)) * 50 : null;
              return (
                <div
                  key={m.id}
                  data-msg-id={m.id}
                  data-msg-idx={idx}
                  ref={(el) => bindRowRef(m.id, el)}
                >
                  <MessageBubble
                    message={m}
                    roomId={roomId}
                    isGroup={isGroup}
                    dividerKind={dividers[idx]}
                    riseDelay={riseDelay}
                    isFlashing={flashId === m.id}
                    isOcrOpen={Boolean(ocrOpen[String(m.id)])}
                    onToggleOcr={handleToggleOcr}
                    onOpenLightbox={handleOpenLightboxWithGallery}
                    onOpenProfile={onOpenProfile}
                    onOpenDetail={onOpenDetail}
                    onOpenForward={onOpenForward}
                    onJumpToMessage={onJumpToMessage}
                  />
                </div>
              );
            })}

            {bottomSpacer > 0 && (
              <div style={{ height: `${bottomSpacer}px`, flexShrink: 0 }} aria-hidden="true" />
            )}
          </>
        )}

        {hasNewer && (
          <div style={{ textAlign: 'center', padding: '12px' }}>
            <button type="button" class="btn btn-secondary btn-sm press" onClick={onLoadNewer}>
              载入更新的消息
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
