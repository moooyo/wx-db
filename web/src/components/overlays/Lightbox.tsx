import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import {
  X,
  MapPin,
  ZoomIn,
  ZoomOut,
  CircleDot,
  ExternalLink,
  ChevronLeft,
  ChevronRight,
} from 'lucide-preact';
import { blobUrl } from '../../lib/api';
import type { LightboxMedia } from '../../lib/ui-types';

const MIN_ZOOM = 1;
const DEFAULT_MAX_ZOOM = 8;
const ABSOLUTE_MAX_ZOOM = 16;
const BUTTON_ZOOM_FACTOR = 1.25;
const WHEEL_SENSITIVITY = 0.002;
const PINCH_WHEEL_SENSITIVITY = 0.01;
const DOUBLE_TAP_MS = 300;
const DOUBLE_TAP_DIST_PX = 28;

interface ViewState {
  zoom: number;
  x: number;
  y: number;
}

interface StageMetrics {
  stageW: number;
  stageH: number;
  centerX: number;
  centerY: number;
  baseW: number;
  baseH: number;
}

interface SafariGestureEvent extends UIEvent {
  scale: number;
  clientX: number;
  clientY: number;
}

function clampZoom(zoom: number, maxZoom: number): number {
  if (!Number.isFinite(zoom)) return MIN_ZOOM;
  return Math.max(MIN_ZOOM, Math.min(maxZoom, zoom));
}

function zoomToSlider(zoom: number, maxZoom: number): number {
  if (maxZoom <= MIN_ZOOM) return 0;
  const clamped = clampZoom(zoom, maxZoom);
  return Math.log(clamped / MIN_ZOOM) / Math.log(maxZoom / MIN_ZOOM);
}

function sliderToZoom(value: number, maxZoom: number): number {
  const t = Math.max(0, Math.min(1, value));
  return MIN_ZOOM * Math.pow(maxZoom / MIN_ZOOM, t);
}

function clampPan(
  x: number,
  y: number,
  zoom: number,
  metrics: StageMetrics | null
): { x: number; y: number } {
  if (!metrics || zoom <= MIN_ZOOM + 0.0005) return { x: 0, y: 0 };
  const maxX = Math.max(0, (metrics.baseW * zoom - metrics.stageW) / 2);
  const maxY = Math.max(0, (metrics.baseH * zoom - metrics.stageH) / 2);
  return {
    x: maxX > 0 ? Math.max(-maxX, Math.min(maxX, x)) : 0,
    y: maxY > 0 ? Math.max(-maxY, Math.min(maxY, y)) : 0,
  };
}

function formatTransform(v: ViewState): string {
  return `translate3d(${v.x.toFixed(2)}px, ${v.y.toFixed(2)}px, 0) scale(${v.zoom.toFixed(4)})`;
}

export function Lightbox({
  media,
  onClose,
  onLocate,
}: {
  media: LightboxMedia | null;
  onClose: () => void;
  onLocate?: (roomId: string, messageId: number) => void;
}) {
  const gallery = media?.items && media.items.length > 1 ? media.items : null;
  const initialIndex = gallery
    ? Math.max(0, Math.min(gallery.length - 1, media?.index ?? 0))
    : 0;
  const [activeIdx, setActiveIdx] = useState(initialIndex);
  const [uiView, setUiView] = useState<ViewState>({ zoom: 1, x: 0, y: 0 });
  const [maxZoom, setMaxZoom] = useState(DEFAULT_MAX_ZOOM);
  const [pannable, setPannable] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [animating, setAnimating] = useState(false);
  const [liveMode, setLiveMode] = useState(false);

  const rootRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const viewRef = useRef<ViewState>({ zoom: 1, x: 0, y: 0 });
  const maxZoomRef = useRef(DEFAULT_MAX_ZOOM);
  const rafRef = useRef(0);
  const suppressClickUntilRef = useRef(0);
  const pointersRef = useRef<Map<number, { x: number; y: number }>>(new Map());
  const dragRef = useRef({
    active: false,
    pointerId: -1,
    startX: 0,
    startY: 0,
    baseX: 0,
    baseY: 0,
    moved: false,
  });
  const pinchRef = useRef({
    active: false,
    prevDist: 0,
    prevMidX: 0,
    prevMidY: 0,
  });
  const lastTapRef = useRef({ time: 0, x: 0, y: 0 });
  const safariGestureRef = useRef({ active: false, lastScale: 1 });

  useEffect(() => {
    setActiveIdx(initialIndex);
  }, [media, initialIndex]);

  const currentMedia = gallery ? gallery[activeIdx] || media : media;
  const hasLive = Boolean(currentMedia?.liveVideoSha256);
  const isVideo = Boolean(
    currentMedia && (currentMedia.kind === 'video' || (hasLive && liveMode))
  );

  const readMetrics = useCallback((): StageMetrics | null => {
    const stage = stageRef.current;
    const img = imgRef.current;
    if (!stage || !img) return null;
    const rect = stage.getBoundingClientRect();
    const baseW = img.offsetWidth;
    const baseH = img.offsetHeight;
    if (rect.width <= 0 || rect.height <= 0 || baseW <= 0 || baseH <= 0) return null;
    return {
      stageW: rect.width,
      stageH: rect.height,
      centerX: rect.left + rect.width / 2,
      centerY: rect.top + rect.height / 2,
      baseW,
      baseH,
    };
  }, []);

  const isMetricsPannable = (zoom: number, metrics: StageMetrics | null): boolean => {
    if (!metrics || zoom <= MIN_ZOOM + 0.001) return false;
    return (
      metrics.baseW * zoom > metrics.stageW + 1 ||
      metrics.baseH * zoom > metrics.stageH + 1
    );
  };

  const commitView = useCallback(
    (next: ViewState, animate = false, metricsOverride?: StageMetrics | null) => {
      viewRef.current = next;
      const img = imgRef.current;
      if (img) {
        if (animate) img.classList.add('animating');
        else img.classList.remove('animating');
        img.style.transform = formatTransform(next);
      }
      const nextPannable = isMetricsPannable(
        next.zoom,
        metricsOverride !== undefined ? metricsOverride : readMetrics()
      );
      setAnimating(animate);
      if (animate) {
        if (rafRef.current) {
          cancelAnimationFrame(rafRef.current);
          rafRef.current = 0;
        }
        setPannable(nextPannable);
        setUiView(next);
      } else if (!rafRef.current) {
        rafRef.current = requestAnimationFrame(() => {
          rafRef.current = 0;
          const cur = viewRef.current;
          setPannable(isMetricsPannable(cur.zoom, readMetrics()));
          setUiView({ ...cur });
        });
      }
    },
    [readMetrics]
  );

  const resetViewImmediate = useCallback(() => {
    pointersRef.current.clear();
    dragRef.current.active = false;
    pinchRef.current.active = false;
    safariGestureRef.current.active = false;
    setDragging(false);
    if (rafRef.current) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = 0;
    }
    const zero: ViewState = { zoom: 1, x: 0, y: 0 };
    viewRef.current = zero;
    const img = imgRef.current;
    if (img) {
      img.classList.remove('animating');
      img.style.transform = formatTransform(zero);
    }
    setAnimating(false);
    setPannable(false);
    setUiView(zero);
  }, []);

  const recomputeMaxZoom = useCallback(() => {
    const img = imgRef.current;
    if (!img || !img.naturalWidth || !img.naturalHeight) {
      maxZoomRef.current = DEFAULT_MAX_ZOOM;
      setMaxZoom(DEFAULT_MAX_ZOOM);
      return;
    }
    const baseW = img.offsetWidth;
    const baseH = img.offsetHeight;
    if (baseW <= 0 || baseH <= 0) return;
    const nativeRatio = Math.max(1, img.naturalWidth / baseW, img.naturalHeight / baseH);
    const nextMax = Math.min(ABSOLUTE_MAX_ZOOM, Math.max(DEFAULT_MAX_ZOOM, Math.ceil(nativeRatio * 2)));
    maxZoomRef.current = nextMax;
    setMaxZoom(nextMax);
  }, []);

  const zoomAtPoint = useCallback(
    (nextZoomRaw: number, clientX: number, clientY: number, animate = false) => {
      const metrics = readMetrics();
      const nextZoom = clampZoom(nextZoomRaw, maxZoomRef.current);
      const cur = viewRef.current;
      if (!metrics || nextZoom <= MIN_ZOOM + 0.0005) {
        commitView({ zoom: nextZoom, x: 0, y: 0 }, animate, metrics);
        return;
      }
      const ox = clientX - metrics.centerX;
      const oy = clientY - metrics.centerY;
      const ratio = nextZoom / cur.zoom;
      const rawX = ox - (ox - cur.x) * ratio;
      const rawY = oy - (oy - cur.y) * ratio;
      const clamped = clampPan(rawX, rawY, nextZoom, metrics);
      commitView({ zoom: nextZoom, x: clamped.x, y: clamped.y }, animate, metrics);
    },
    [commitView, readMetrics]
  );

  const zoomCentered = useCallback(
    (nextZoomRaw: number, animate = false) => {
      const metrics = readMetrics();
      if (!metrics) {
        const z = clampZoom(nextZoomRaw, maxZoomRef.current);
        commitView({ zoom: z, x: 0, y: 0 }, animate, null);
        return;
      }
      zoomAtPoint(nextZoomRaw, metrics.centerX, metrics.centerY, animate);
    },
    [commitView, readMetrics, zoomAtPoint]
  );

  const toggleSmartZoomAt = useCallback(
    (clientX: number, clientY: number) => {
      const cur = viewRef.current;
      if (cur.zoom > 1.05) {
        commitView({ zoom: 1, x: 0, y: 0 }, true);
        return;
      }
      const metrics = readMetrics();
      let target = 2.5;
      if (metrics && imgRef.current && imgRef.current.naturalWidth > metrics.baseW) {
        const fitWidth = (metrics.stageW * 0.78) / metrics.baseW;
        if (metrics.baseW < metrics.stageW * 0.55 && fitWidth > target) {
          target = Math.min(5, fitWidth);
        }
      }
      zoomAtPoint(Math.min(maxZoomRef.current, target), clientX, clientY, true);
    },
    [commitView, readMetrics, zoomAtPoint]
  );

  useEffect(() => {
    resetViewImmediate();
    maxZoomRef.current = DEFAULT_MAX_ZOOM;
    setMaxZoom(DEFAULT_MAX_ZOOM);
    setLiveMode(false);
  }, [currentMedia?.sha256, currentMedia?.liveVideoSha256, resetViewImmediate]);

  useEffect(() => {
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
    };
  }, []);

  // Re-clamp pan and refresh maxZoom on viewport resize.
  useEffect(() => {
    if (!currentMedia || isVideo) return;
    const onResize = () => {
      recomputeMaxZoom();
      const metrics = readMetrics();
      const cur = viewRef.current;
      const z = clampZoom(cur.zoom, maxZoomRef.current);
      const clamped = clampPan(cur.x, cur.y, z, metrics);
      commitView({ zoom: z, x: clamped.x, y: clamped.y }, false, metrics);
    };
    window.addEventListener('resize', onResize);
    return () => window.removeEventListener('resize', onResize);
  }, [currentMedia, isVideo, recomputeMaxZoom, readMetrics, commitView]);

  // Stepless wheel & trackpad pinch (non-passive so browser page zoom is suppressed).
  useEffect(() => {
    if (!currentMedia || isVideo) return;
    const root = rootRef.current;
    const stage = stageRef.current;
    if (!root || !stage) return;

    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      if (safariGestureRef.current.active && e.ctrlKey) return;
      let dy = e.deltaY;
      if (e.deltaMode === 1) dy *= 32;
      else if (e.deltaMode === 2) dy *= 300;
      if (dy === 0) return;

      const sensitivity = e.ctrlKey ? PINCH_WHEEL_SENSITIVITY : WHEEL_SENSITIVITY;
      const clampLimit = e.ctrlKey ? 80 : 150;
      const clampedDy = Math.max(-clampLimit, Math.min(clampLimit, dy));
      const factor = Math.exp(-clampedDy * sensitivity);
      const onToolbar = Boolean((e.target as HTMLElement | null)?.closest('.lb-pill'));
      if (onToolbar) {
        zoomCentered(viewRef.current.zoom * factor, false);
      } else {
        zoomAtPoint(viewRef.current.zoom * factor, e.clientX, e.clientY, false);
      }
    };

    const onGestureStart = (ev: Event) => {
      const e = ev as SafariGestureEvent;
      e.preventDefault();
      safariGestureRef.current = { active: true, lastScale: 1 };
    };

    const onGestureChange = (ev: Event) => {
      const e = ev as SafariGestureEvent;
      e.preventDefault();
      const g = safariGestureRef.current;
      if (!g.active || !Number.isFinite(e.scale) || e.scale <= 0) return;
      const factor = e.scale / g.lastScale;
      g.lastScale = e.scale;
      zoomAtPoint(viewRef.current.zoom * factor, e.clientX, e.clientY, false);
    };

    const onGestureEnd = () => {
      safariGestureRef.current.active = false;
    };

    root.addEventListener('wheel', onWheel, { passive: false });
    stage.addEventListener('gesturestart', onGestureStart, { passive: false });
    stage.addEventListener('gesturechange', onGestureChange, { passive: false });
    stage.addEventListener('gestureend', onGestureEnd);
    return () => {
      root.removeEventListener('wheel', onWheel);
      stage.removeEventListener('gesturestart', onGestureStart);
      stage.removeEventListener('gesturechange', onGestureChange);
      stage.removeEventListener('gestureend', onGestureEnd);
    };
  }, [currentMedia, isVideo, zoomAtPoint, zoomCentered]);

  // Global pointer tracking for smooth 1-finger pan and 2-finger pinch+pan.
  useEffect(() => {
    if (!currentMedia || isVideo) return;

    const getTwoPointers = () => {
      const iter = pointersRef.current.values();
      const a = iter.next().value;
      const b = iter.next().value;
      if (!a || !b) return null;
      return {
        dist: Math.hypot(b.x - a.x, b.y - a.y),
        midX: (a.x + b.x) / 2,
        midY: (a.y + b.y) / 2,
      };
    };

    const onPointerMove = (e: PointerEvent) => {
      if (!pointersRef.current.has(e.pointerId)) return;
      pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });

      if (pointersRef.current.size >= 2) {
        const pair = getTwoPointers();
        if (!pair) return;
        const pinch = pinchRef.current;
        if (!pinch.active || pinch.prevDist <= 0) {
          pinchRef.current = {
            active: true,
            prevDist: pair.dist,
            prevMidX: pair.midX,
            prevMidY: pair.midY,
          };
          dragRef.current.active = false;
          setDragging(false);
          return;
        }
        const metrics = readMetrics();
        const cur = viewRef.current;
        const scaleRatio = pair.dist > 1 ? pair.dist / pinch.prevDist : 1;
        const nextZoom = clampZoom(cur.zoom * scaleRatio, maxZoomRef.current);
        if (metrics) {
          const ox1 = pinch.prevMidX - metrics.centerX;
          const oy1 = pinch.prevMidY - metrics.centerY;
          const ox2 = pair.midX - metrics.centerX;
          const oy2 = pair.midY - metrics.centerY;
          const appliedRatio = nextZoom / cur.zoom;
          const rawX = ox2 - (ox1 - cur.x) * appliedRatio;
          const rawY = oy2 - (oy1 - cur.y) * appliedRatio;
          const clamped = clampPan(rawX, rawY, nextZoom, metrics);
          commitView({ zoom: nextZoom, x: clamped.x, y: clamped.y }, false, metrics);
        }
        pinchRef.current = {
          active: true,
          prevDist: pair.dist,
          prevMidX: pair.midX,
          prevMidY: pair.midY,
        };
        suppressClickUntilRef.current = performance.now() + 300;
        return;
      }

      const dg = dragRef.current;
      if (!dg.active || dg.pointerId !== e.pointerId) return;
      const dx = e.clientX - dg.startX;
      const dy = e.clientY - dg.startY;
      if (!dg.moved && (Math.abs(dx) > 3 || Math.abs(dy) > 3)) {
        dg.moved = true;
        setDragging(true);
      }
      if (!dg.moved) return;
      const metrics = readMetrics();
      const cur = viewRef.current;
      const clamped = clampPan(dg.baseX + dx, dg.baseY + dy, cur.zoom, metrics);
      commitView({ zoom: cur.zoom, x: clamped.x, y: clamped.y }, false, metrics);
    };

    const onPointerEnd = (e: PointerEvent) => {
      if (!pointersRef.current.has(e.pointerId)) return;
      pointersRef.current.delete(e.pointerId);

      if (pinchRef.current.active) {
        suppressClickUntilRef.current = performance.now() + 300;
        if (pointersRef.current.size < 2) {
          pinchRef.current.active = false;
          // Seamlessly hand off remaining finger to 1-finger pan if zoomed in.
          if (pointersRef.current.size === 1) {
            const entry = pointersRef.current.entries().next().value;
            if (entry && isMetricsPannable(viewRef.current.zoom, readMetrics())) {
              const [remId, remPt] = entry;
              dragRef.current = {
                active: true,
                pointerId: remId,
                startX: remPt.x,
                startY: remPt.y,
                baseX: viewRef.current.x,
                baseY: viewRef.current.y,
                moved: true,
              };
              setDragging(true);
            }
          }
        }
        return;
      }

      const dg = dragRef.current;
      if (dg.active && dg.pointerId === e.pointerId) {
        const wasMoved = dg.moved;
        dg.active = false;
        setDragging(false);
        if (wasMoved) {
          suppressClickUntilRef.current = performance.now() + 300;
          return;
        }
      }

      // Touch double-tap zoom (since touch-action: none suppresses native dblclick on mobile).
      if (e.pointerType === 'touch' && pointersRef.current.size === 0 && e.type === 'pointerup') {
        const img = imgRef.current;
        if (img && e.target === img) {
          const now = performance.now();
          const last = lastTapRef.current;
          const dist = Math.hypot(e.clientX - last.x, e.clientY - last.y);
          if (now - last.time < DOUBLE_TAP_MS && dist < DOUBLE_TAP_DIST_PX) {
            lastTapRef.current = { time: 0, x: 0, y: 0 };
            toggleSmartZoomAt(e.clientX, e.clientY);
          } else {
            lastTapRef.current = { time: now, x: e.clientX, y: e.clientY };
          }
        }
      }
    };

    window.addEventListener('pointermove', onPointerMove);
    window.addEventListener('pointerup', onPointerEnd);
    window.addEventListener('pointercancel', onPointerEnd);
    return () => {
      window.removeEventListener('pointermove', onPointerMove);
      window.removeEventListener('pointerup', onPointerEnd);
      window.removeEventListener('pointercancel', onPointerEnd);
    };
  }, [currentMedia, isVideo, readMetrics, commitView, toggleSmartZoomAt]);

  const stepGallery = useCallback(
    (delta: number) => {
      if (!gallery) return;
      setActiveIdx((i) => (i + delta + gallery.length) % gallery.length);
    },
    [gallery]
  );

  useEffect(() => {
    if (!currentMedia) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        onClose();
        return;
      }
      const inSlider = (e.target as HTMLElement | null)?.classList?.contains('lb-zoom-slider');
      if (gallery && !inSlider && e.key === 'ArrowLeft') {
        e.preventDefault();
        stepGallery(-1);
      } else if (gallery && !inSlider && e.key === 'ArrowRight') {
        e.preventDefault();
        stepGallery(1);
      } else if (!isVideo && (e.key === '+' || e.key === '=')) {
        e.preventDefault();
        zoomCentered(viewRef.current.zoom * BUTTON_ZOOM_FACTOR, true);
      } else if (!isVideo && (e.key === '-' || e.key === '_')) {
        e.preventDefault();
        zoomCentered(viewRef.current.zoom / BUTTON_ZOOM_FACTOR, true);
      } else if (
        !isVideo &&
        (e.key === '0' || (!e.metaKey && !e.ctrlKey && !e.altKey && e.key.toLowerCase() === 'r'))
      ) {
        e.preventDefault();
        commitView({ zoom: 1, x: 0, y: 0 }, true);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [currentMedia, gallery, isVideo, stepGallery, onClose, zoomCentered, commitView]);

  if (!currentMedia) return null;
  const src = blobUrl(currentMedia.sha256);
  const videoSrc = currentMedia.kind === 'video' ? src : blobUrl(currentMedia.liveVideoSha256);
  const sliderVal = zoomToSlider(uiView.zoom, maxZoom);
  const zoomPct = Math.round(uiView.zoom * 100);
  const isZoomed = uiView.zoom > 1.005;

  const handleStagePointerDown = (e: PointerEvent) => {
    if (isVideo) return;
    if (e.pointerType === 'mouse' && e.button !== 0) return;

    pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (pointersRef.current.size === 2) {
      const iter = pointersRef.current.values();
      const a = iter.next().value!;
      const b = iter.next().value!;
      pinchRef.current = {
        active: true,
        prevDist: Math.hypot(b.x - a.x, b.y - a.y),
        prevMidX: (a.x + b.x) / 2,
        prevMidY: (a.y + b.y) / 2,
      };
      dragRef.current.active = false;
      setDragging(false);
      suppressClickUntilRef.current = performance.now() + 300;
      return;
    }

    if (pointersRef.current.size === 1 && isMetricsPannable(viewRef.current.zoom, readMetrics())) {
      dragRef.current = {
        active: true,
        pointerId: e.pointerId,
        startX: e.clientX,
        startY: e.clientY,
        baseX: viewRef.current.x,
        baseY: viewRef.current.y,
        moved: false,
      };
    }
  };

  return (
    <div
      ref={rootRef}
      class="lightbox scrim-in"
      role="dialog"
      aria-modal="true"
      aria-label="媒体预览"
      onClick={(e) => {
        if (performance.now() < suppressClickUntilRef.current) return;
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <button
        type="button"
        class="lb-close press"
        aria-label="关闭预览"
        title="关闭 (Esc)"
        onClick={onClose}
      >
        <X size={18} strokeWidth={2} aria-hidden="true" />
      </button>

      {gallery && (
        <>
          <button
            type="button"
            class="lb-nav lb-prev press"
            aria-label="上一张"
            title="上一张 (←)"
            onClick={(e) => {
              e.stopPropagation();
              stepGallery(-1);
            }}
          >
            <ChevronLeft size={20} strokeWidth={2} aria-hidden="true" />
          </button>
          <button
            type="button"
            class="lb-nav lb-next press"
            aria-label="下一张"
            title="下一张 (→)"
            onClick={(e) => {
              e.stopPropagation();
              stepGallery(1);
            }}
          >
            <ChevronRight size={20} strokeWidth={2} aria-hidden="true" />
          </button>
        </>
      )}

      <div
        ref={stageRef}
        class="lb-stage"
        onPointerDown={handleStagePointerDown}
        onClick={(e) => {
          if (performance.now() < suppressClickUntilRef.current) return;
          if (e.target === e.currentTarget) onClose();
        }}
      >
        {isVideo ? (
          <video
            key={videoSrc}
            src={videoSrc}
            controls
            autoPlay
            loop={hasLive && liveMode}
            playsInline
          />
        ) : (
          <img
            ref={imgRef}
            src={src}
            alt={currentMedia.alt || '原图预览'}
            draggable={false}
            class={`lb-img ${isZoomed ? 'zoomed' : ''} ${pannable ? 'pannable' : ''} ${dragging ? 'dragging' : ''} ${animating ? 'animating' : ''}`}
            style={{
              transform: formatTransform(viewRef.current),
            }}
            onLoad={recomputeMaxZoom}
            onTransitionEnd={(e) => {
              if (e.propertyName === 'transform') setAnimating(false);
            }}
            onDblClick={(e) => {
              e.stopPropagation();
              toggleSmartZoomAt(e.clientX, e.clientY);
            }}
          />
        )}
      </div>

      <div class="lb-pill pop-in" role="toolbar" aria-label="媒体工具条">
        {gallery && (
          <>
            <span class="lb-counter mono">
              {activeIdx + 1} / {gallery.length}
            </span>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {currentMedia.notice && (
          <>
            <span class="lb-notice">{currentMedia.notice}</span>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {hasLive && (
          <>
            <button
              type="button"
              class={`lb-btn press ${liveMode ? 'live-on' : ''}`}
              aria-pressed={liveMode}
              onClick={() => {
                setLiveMode((v) => !v);
                resetViewImmediate();
              }}
            >
              <CircleDot size={14} aria-hidden="true" />
              <span>{liveMode ? '静态图' : '实况'}</span>
            </button>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {!isVideo && (
          <>
            <button
              type="button"
              class="lb-btn icon-only press"
              aria-label="缩小"
              title="缩小 (-)"
              disabled={uiView.zoom <= MIN_ZOOM + 0.001}
              onClick={() => zoomCentered(viewRef.current.zoom / BUTTON_ZOOM_FACTOR, true)}
            >
              <ZoomOut size={15} aria-hidden="true" />
            </button>
            <input
              type="range"
              class="lb-zoom-slider"
              min="0"
              max="1"
              step="0.001"
              value={sliderVal}
              aria-label="无级缩放"
              aria-valuetext={`${zoomPct}%`}
              title="拖动无级缩放（滚轮或双指捏合也可缩放）"
              style={{ '--slider-pct': `${(sliderVal * 100).toFixed(2)}%` } as Record<string, string>}
              onInput={(e) => {
                const raw = parseFloat((e.currentTarget as HTMLInputElement).value);
                zoomCentered(sliderToZoom(raw, maxZoomRef.current), false);
              }}
              onPointerUp={(e) => {
                e.currentTarget.blur();
              }}
            />
            <button
              type="button"
              class="lb-btn icon-only press"
              aria-label="放大"
              title="放大 (+)"
              disabled={uiView.zoom >= maxZoom - 0.001}
              onClick={() => zoomCentered(viewRef.current.zoom * BUTTON_ZOOM_FACTOR, true)}
            >
              <ZoomIn size={15} aria-hidden="true" />
            </button>
            <button
              type="button"
              class={`lb-btn lb-pct mono press ${isZoomed ? 'zoomed' : ''}`}
              aria-label="重置缩放"
              title="点击恢复 100% (0)"
              onClick={() => commitView({ zoom: 1, x: 0, y: 0 }, true)}
            >
              {zoomPct}%
            </button>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {currentMedia.roomId && currentMedia.messageId != null && onLocate && (
          <button
            type="button"
            class="lb-btn press"
            onClick={() => {
              if (currentMedia.roomId && currentMedia.messageId != null) {
                onLocate(currentMedia.roomId, currentMedia.messageId);
              }
              onClose();
            }}
          >
            <MapPin size={14} aria-hidden="true" />
            定位消息
          </button>
        )}
        <a
          href={blobUrl(currentMedia.sha256, { raw: true })}
          target="_blank"
          rel="noopener noreferrer"
          class="lb-btn"
        >
          <ExternalLink size={14} aria-hidden="true" />
          原文件
        </a>
      </div>
    </div>
  );
}
