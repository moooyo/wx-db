import type { JSX } from 'preact';
import { useCallback, useLayoutEffect, useRef, useState } from 'preact/hooks';
import {
  ChevronLeft,
  ChevronRight,
  ExternalLink,
  MessageSquare,
  Pause,
  Play,
  RotateCw,
  Volume2,
  VolumeX,
  X,
} from 'lucide-preact';
import { blobUrl, fmtFullDateTime, prefersReducedMotion } from '../../lib/api';
import type { AnchorRect, LightboxMedia } from '../../lib/ui-types';
import { Avatar } from '../Motion';

export interface LightboxProps {
  media: LightboxMedia | null;
  onClose: () => void;
  onLocate?: (roomId: string, messageId: number) => void;
}

const EASE = 'cubic-bezier(.32,.72,0,1)';

function fmtClock(sec: number): string {
  const s = Math.max(0, Math.floor(sec || 0));
  const m = Math.floor(s / 60);
  return `${m}:${String(s % 60).padStart(2, '0')}`;
}

function mediaSrcKey(item: LightboxMedia | null | undefined): string {
  if (!item) return '';
  const cover = Boolean(item.coverOnly || (item.kind === 'video' && item.notice));
  return cover && item.thumbSha256 ? item.thumbSha256 : item.sha256;
}

export function Lightbox({ media, onClose, onLocate }: LightboxProps) {
  const items: LightboxMedia[] =
    media?.items && media.items.length > 0 ? media.items : media ? [media] : [];
  const initIdx = media ? Math.max(0, Math.min(items.length - 1, media.index ?? 0)) : 0;

  const [idxState, setIdxState] = useState<{ media: LightboxMedia | null; idx: number }>({
    media: null,
    idx: 0,
  });
  const [zoomed, setZoomed] = useState(false);
  const [liveOn, setLiveOn] = useState(false);
  const [closing, setClosing] = useState(false);
  const [playing, setPlaying] = useState(false);
  const [muted, setMuted] = useState(false);
  const [vidTime, setVidTime] = useState(0);
  const [vidDur, setVidDur] = useState(0);
  const [aspectMap, setAspectMap] = useState<Record<string, number>>({});

  const rootRef = useRef<HTMLDivElement>(null);
  const bgRef = useRef<HTMLDivElement>(null);
  const mediaRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const prevFocusRef = useRef<HTMLElement | null>(null);
  const isOpenRef = useRef(false);
  const activeKeyRef = useRef<{ src: string; messageId?: number | null } | null>(null);
  const heldAtRef = useRef(0);
  const closingRef = useRef(false);
  const tfRef = useRef({ z: 1, x: 0, y: 0, r: 0 });
  const dragRef = useRef<{
    x: number;
    y: number;
    ox: number;
    oy: number;
    mv: boolean;
    dx: number;
    dy: number;
    ax: '' | 'x' | 'y';
  } | null>(null);

  // Resolve index synchronously on prop updates so dynamic gallery enrichment never flashes items[0]
  let idx = initIdx;
  if (media && idxState.media === media) {
    idx = Math.max(0, Math.min(items.length - 1, idxState.idx));
  } else if (media && isOpenRef.current && activeKeyRef.current) {
    const prev = activeKeyRef.current;
    const target = items[initIdx];
    const matchesPrev = (it: LightboxMedia | undefined) =>
      Boolean(
        it &&
          mediaSrcKey(it) === prev.src &&
          (!prev.messageId || !it.messageId || it.messageId === prev.messageId)
      );
    if (matchesPrev(target)) {
      idx = initIdx;
    } else {
      const found = items.findIndex((it) => matchesPrev(it));
      if (found >= 0) idx = found;
    }
  }

  const cur = items[idx] || null;
  const isVideo = cur?.kind === 'video';
  const isCoverOnly = Boolean(cur && (cur.coverOnly || (isVideo && cur.notice)));
  const isPlayableVideo = Boolean(cur && isVideo && !isCoverOnly);
  const hasLive = Boolean(cur && !isVideo && cur.liveVideoSha256);

  const ratio = cur
    ? aspectMap[cur.sha256] ||
      (cur.width && cur.height && cur.width > 0 && cur.height > 0 ? cur.width / cur.height : 1.4)
    : 1.4;

  const computeThumbKeyframe = useCallback((r: AnchorRect) => {
    const m = mediaRef.current;
    const root = rootRef.current;
    if (!m || !root || !m.offsetWidth || !m.offsetHeight) {
      return { transform: 'scale(.94)', opacity: 0 };
    }
    const w = m.offsetWidth;
    const h = m.offsetHeight;
    const R = root.getBoundingClientRect();
    const k = R.width / (root.offsetWidth || 1) || 1;
    const tw = r.width / k;
    const th = r.height / k;
    const s = Math.max(tw / w, th / h);
    const cx = (r.left + r.width / 2 - R.left) / k - root.offsetWidth / 2;
    const cy = (r.top + r.height / 2 - R.top) / k - root.offsetHeight / 2;
    const a = Math.max(0, (h * s - th) / 2 / s);
    const b = Math.max(0, (w * s - tw) / 2 / s);
    return {
      transform: `translate(${cx}px,${cy}px) scale(${s})`,
      clipPath: `inset(${a}px ${b}px round ${8 / Math.max(0.05, s)}px)`,
    };
  }, []);

  // Open / dynamic gallery enrichment lifecycle & thumbnail expand animation
  useLayoutEffect(() => {
    if (!media) {
      isOpenRef.current = false;
      activeKeyRef.current = null;
      closingRef.current = false;
      return;
    }

    const active = items[idx] || media;
    const nextSrc = mediaSrcKey(active);
    const prev = activeKeyRef.current;
    const isSameActive = Boolean(
      isOpenRef.current &&
        prev &&
        prev.src === nextSrc &&
        (!prev.messageId || !active.messageId || prev.messageId === active.messageId)
    );

    setIdxState({ media, idx });
    activeKeyRef.current = { src: nextSrc, messageId: active.messageId };

    // Dynamic gallery enrichment for the already-open active media: keep zoom/pan/rotation and skip open animation
    if (isSameActive) {
      return;
    }

    isOpenRef.current = true;
    closingRef.current = false;
    setClosing(false);
    setZoomed(false);
    setLiveOn(false);
    setVidTime(0);
    setVidDur(active?.durationMs ? active.durationMs / 1000 : 0);
    setPlaying(Boolean(active && active.kind === 'video' && !active.coverOnly && !active.notice));
    tfRef.current = { z: 1, x: 0, y: 0, r: 0 };

    prevFocusRef.current = document.activeElement as HTMLElement | null;
    const root = rootRef.current;
    const bg = bgRef.current;
    const m = mediaRef.current;
    if (!root || !bg || !m) return;
    m.style.transition = 'none';
    m.style.transform = 'none';
    root.focus({ preventScroll: true });

    const calm = prefersReducedMotion();
    bg.animate([{ opacity: 0 }, { opacity: 1 }], { duration: calm ? 1 : 260, easing: 'ease-out' });
    root.querySelectorAll('.lb-ui').forEach((el) =>
      el.animate([{ opacity: 0 }, { opacity: 1 }], {
        duration: calm ? 1 : 220,
        delay: calm ? 0 : 120,
        fill: 'backwards',
        easing: 'ease-out',
      })
    );
    if (!calm) {
      const from = media.originRect;
      m.animate(
        from
          ? [computeThumbKeyframe(from), { transform: 'none', clipPath: 'inset(0px round 10px)' }]
          : [
              { transform: 'scale(.95)', opacity: 0 },
              { transform: 'none', opacity: 1 },
            ],
        { duration: 360, easing: EASE }
      );
      m.animate(
        [
          { boxShadow: '0 0 0 rgba(0,0,0,0)' },
          { boxShadow: '0 24px 70px -18px rgba(0,0,0,.34)' },
        ],
        { duration: 260, delay: 340, fill: 'backwards' }
      );
    }
  }, [media, computeThumbKeyframe]);

  const fitScale = () => {
    const m = mediaRef.current;
    const q = rootRef.current;
    if (!m || !q || Math.round(tfRef.current.r / 90) % 2 === 0) return 1;
    return Math.min(
      (q.offsetWidth - 40) / Math.max(1, m.offsetHeight),
      (q.offsetHeight - 152) / Math.max(1, m.offsetWidth),
      1.6
    );
  };

  const tfString = () => {
    const T = tfRef.current;
    if (T.z === 1 && !T.x && !T.y && !T.r) return 'none';
    return `translate(${T.x}px,${T.y}px) rotate(${T.r}deg) scale(${T.z * fitScale()})`;
  };

  const paint = (ms: number) => {
    const m = mediaRef.current;
    if (!m) return;
    m.style.transition = ms && !prefersReducedMotion() ? `transform ${ms}ms ${EASE}` : 'none';
    m.style.transform = tfString();
  };

  const clampPan = () => {
    const T = tfRef.current;
    const m = mediaRef.current;
    const q = rootRef.current;
    if (!m || !q) return;
    const X = Math.max(0, (m.offsetWidth * T.z - q.offsetWidth) / 2 + 40);
    const Y = Math.max(0, (m.offsetHeight * T.z - q.offsetHeight) / 2 + 84);
    T.x = Math.max(-X, Math.min(X, T.x));
    T.y = Math.max(-Y, Math.min(Y, T.y));
  };

  const zoomTo = (nextZ: number, e: { clientX: number; clientY: number } | null, ms: number) => {
    const T = tfRef.current;
    const q = rootRef.current;
    if (!q) return;
    const R = q.getBoundingClientRect();
    const k = R.width / (q.offsetWidth || 1) || 1;
    const px = e ? (e.clientX - R.left) / k - q.offsetWidth / 2 : 0;
    const py = e ? (e.clientY - R.top) / k - q.offsetHeight / 2 : 0;
    const z = Math.max(1, Math.min(4, nextZ));
    const f = z / T.z;
    T.x = px - (px - T.x) * f;
    T.y = py - (py - T.y) * f;
    T.z = z;
    if (z === 1) {
      T.x = 0;
      T.y = 0;
    } else {
      clampPan();
    }
    paint(ms);
    setZoomed(z > 1);
  };

  const closeAnimated = useCallback(() => {
    if (closingRef.current || !media) return;
    closingRef.current = true;
    setClosing(true);

    const m = mediaRef.current;
    const bg = bgRef.current;
    const calm = prefersReducedMotion();
    const dur = calm ? 1 : 300;
    const activeItem = items[idx] || media;
    const targetRect = media.getThumbRect ? media.getThumbRect(activeItem) : null;
    const isVisibleRect =
      targetRect &&
      targetRect.width > 0 &&
      targetRect.height > 0 &&
      targetRect.bottom > 0 &&
      targetRect.top < window.innerHeight &&
      targetRect.right > 0 &&
      targetRect.left < window.innerWidth;

    if (m && !calm) {
      const now = getComputedStyle(m).transform;
      m.style.transition = 'none';
      m.animate(
        isVisibleRect && targetRect
          ? [{ transform: now, clipPath: 'inset(0px round 10px)' }, computeThumbKeyframe(targetRect)]
          : [
              { transform: now, opacity: 1 },
              { transform: `${now === 'none' ? '' : now} scale(.94)`, opacity: 0 },
            ],
        { duration: dur, easing: EASE, fill: 'forwards' }
      );
    }
    if (bg) {
      bg.animate([{ opacity: getComputedStyle(bg).opacity }, { opacity: 0 }], {
        duration: dur,
        easing: 'ease-in',
        fill: 'forwards',
      });
    }

    const restoreEl = prevFocusRef.current;
    setTimeout(() => {
      onClose();
      if (restoreEl && restoreEl.isConnected && typeof restoreEl.focus === 'function') {
        restoreEl.focus({ preventScroll: true });
      }
    }, dur);
  }, [media, items, idx, computeThumbKeyframe, onClose]);

  const stepItem = useCallback(
    (delta: number) => {
      if (!media || items.length < 2 || closingRef.current) return;
      const next = (idx + delta + items.length) % items.length;
      tfRef.current = { z: 1, x: 0, y: 0, r: 0 };
      paint(0);
      if (bgRef.current) bgRef.current.style.opacity = '';
      const item = items[next];
      activeKeyRef.current = { src: mediaSrcKey(item), messageId: item?.messageId };
      setIdxState({ media, idx: next });
      setZoomed(false);
      setLiveOn(false);
      setVidTime(0);
      setVidDur(item?.durationMs ? item.durationMs / 1000 : 0);
      setPlaying(Boolean(item && item.kind === 'video' && !item.coverOnly && !item.notice));
      if (!prefersReducedMotion()) {
        requestAnimationFrame(() => {
          mediaRef.current?.animate(
            [
              { transform: `translateX(${delta * 48}px)`, opacity: 0 },
              { transform: 'none', opacity: 1 },
            ],
            { duration: 260, easing: EASE }
          );
        });
      }
    },
    [media, items, idx]
  );

  const togglePlay = useCallback(() => {
    const v = videoRef.current;
    if (!v) return;
    if (v.paused) {
      if (v.ended) v.currentTime = 0;
      void v.play().catch(() => {});
    } else {
      v.pause();
    }
  }, []);

  if (!media || !cur) return null;

  const imgSrc =
    isCoverOnly && cur.thumbSha256 ? blobUrl(cur.thumbSha256) : blobUrl(cur.sha256);
  const rawUrl = blobUrl(cur.sha256, { raw: false });

  const handlePointerDown = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    const target = e.target as HTMLElement | null;
    if (target?.closest('button,input,.lb-play')) return;
    dragRef.current = {
      x: e.clientX,
      y: e.clientY,
      ox: tfRef.current.x,
      oy: tfRef.current.y,
      mv: false,
      dx: 0,
      dy: 0,
      ax: '',
    };
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // ignore synthetic events
    }
  };

  const handlePointerMove = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    const g = dragRef.current;
    const root = rootRef.current;
    const m = mediaRef.current;
    if (!g || !root || !m) return;
    const k = root.getBoundingClientRect().width / (root.offsetWidth || 1) || 1;
    const dx = (e.clientX - g.x) / k;
    const dy = (e.clientY - g.y) / k;
    if (!g.mv && Math.hypot(dx, dy) < 6) return;
    g.mv = true;
    g.dx = dx;
    g.dy = dy;

    if (tfRef.current.z > 1) {
      tfRef.current.x = g.ox + dx;
      tfRef.current.y = g.oy + dy;
      clampPan();
      paint(0);
      return;
    }

    if (!g.ax) g.ax = Math.abs(dx) > Math.abs(dy) ? 'x' : 'y';
    m.style.transition = 'none';
    if (g.ax === 'x') {
      m.style.transform = `translateX(${items.length > 1 ? dx : dx * 0.25}px)`;
    } else {
      const d = Math.max(0, dy);
      m.style.transform = `translate(${dx * 0.6}px,${dy < 0 ? dy * 0.25 : dy}px) scale(${1 - Math.min(0.3, d / 1400)})`;
      if (bgRef.current) bgRef.current.style.opacity = String(1 - Math.min(0.7, d / 500));
    }
  };

  const handlePointerUp = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    const g = dragRef.current;
    dragRef.current = null;
    if (!g) return;
    heldAtRef.current = performance.now();

    if (!g.mv) {
      if (e.type === 'pointercancel') return;
      if (isVideo) {
        if (isPlayableVideo) togglePlay();
      } else {
        zoomTo(tfRef.current.z > 1 ? 1 : 2.2, e, 320);
      }
      return;
    }
    if (tfRef.current.z > 1) return;
    if (g.ax === 'x' && Math.abs(g.dx) > 70 && items.length > 1) {
      stepItem(g.dx < 0 ? 1 : -1);
      return;
    }
    if (g.ax === 'y' && g.dy > 90) {
      closeAnimated();
      return;
    }
    if (bgRef.current) bgRef.current.style.opacity = '';
    paint(280);
  };

  const handleBgClick = (e: JSX.TargetedMouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest('.lb-m,button,a,input') || performance.now() - heldAtRef.current < 60) {
      return;
    }
    closeAnimated();
  };

  const handleWheel = (e: JSX.TargetedWheelEvent<HTMLDivElement>) => {
    if (isVideo || closingRef.current) return;
    e.preventDefault();
    zoomTo(tfRef.current.z * Math.exp(-e.deltaY * 0.0022), e, 90);
  };

  const handleKeyDown = (e: JSX.TargetedKeyboardEvent<HTMLDivElement>) => {
    e.stopPropagation();
    const k = e.key;
    if (k === 'Escape') {
      e.preventDefault();
      closeAnimated();
      return;
    }
    if ((e.target as HTMLElement)?.tagName === 'INPUT') return;
    if (k === 'ArrowLeft') stepItem(-1);
    else if (k === 'ArrowRight') stepItem(1);
    else if (k === ' ' && e.target === rootRef.current) {
      e.preventDefault();
      if (isPlayableVideo) togglePlay();
      else closeAnimated();
    } else if (!isVideo && (k === '+' || k === '=')) {
      zoomTo(tfRef.current.z * 1.3, null, 200);
    } else if (!isVideo && k === '-') {
      zoomTo(tfRef.current.z / 1.3, null, 200);
    } else if (!isVideo && k === '0') {
      zoomTo(1, null, 260);
    } else if (k === 'Tab' && rootRef.current) {
      const focusables = Array.from(
        rootRef.current.querySelectorAll<HTMLElement>('button,a[href],input')
      ).filter((el) => el.offsetWidth > 0);
      const curIdx = focusables.indexOf(document.activeElement as HTMLElement);
      if (
        focusables.length &&
        ((e.shiftKey && curIdx <= 0) || (!e.shiftKey && curIdx === focusables.length - 1))
      ) {
        e.preventDefault();
        focusables[e.shiftKey ? focusables.length - 1 : 0]?.focus();
      }
    }
  };

  const sliderPct = vidDur > 0 ? `${Math.min(100, (vidTime / vidDur) * 100).toFixed(2)}%` : '0%';
  const showInfo = Boolean(cur.senderName || cur.sentTs);

  return (
    <div
      ref={rootRef}
      class={`lbv ${closing ? 'out' : ''}`}
      role="dialog"
      aria-modal="true"
      aria-label={isVideo ? '视频预览' : '图片预览'}
      tabIndex={-1}
      onClick={handleBgClick}
      onKeyDown={handleKeyDown}
      onWheel={handleWheel}
    >
      <div ref={bgRef} class="lb-bg" />

      <div
        ref={mediaRef}
        class={`lb-m ${isVideo ? (isCoverOnly ? 'c' : 'v') : zoomed ? 'zin' : ''}`}
        style={{ '--q': String(ratio), aspectRatio: String(ratio) } as JSX.CSSProperties}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={handlePointerUp}
        onPointerCancel={handlePointerUp}
      >
        {isPlayableVideo ? (
          <video
            key={cur.sha256}
            ref={videoRef}
            src={blobUrl(cur.sha256)}
            poster={cur.thumbSha256 ? blobUrl(cur.thumbSha256) : undefined}
            autoPlay
            playsInline
            muted={muted}
            onPlay={() => setPlaying(true)}
            onPause={() => setPlaying(false)}
            onEnded={() => setPlaying(false)}
            onTimeUpdate={(e) => setVidTime(e.currentTarget.currentTime)}
            onLoadedMetadata={(e) => {
              const v = e.currentTarget;
              if (v.duration && isFinite(v.duration)) setVidDur(v.duration);
              if (v.videoWidth > 0 && v.videoHeight > 0) {
                setAspectMap((prev) => ({
                  ...prev,
                  [cur.sha256]: v.videoWidth / v.videoHeight,
                }));
              }
            }}
          />
        ) : liveOn && cur.liveVideoSha256 ? (
          <video
            key={`live-${cur.liveVideoSha256}`}
            src={blobUrl(cur.liveVideoSha256)}
            poster={imgSrc}
            autoPlay
            loop
            playsInline
          />
        ) : (
          <img
            key={cur.sha256}
            src={imgSrc}
            alt={cur.alt || (isVideo ? '视频封面' : '图片')}
            draggable={false}
            onLoad={(e) => {
              const img = e.currentTarget;
              if (img.naturalWidth > 0 && img.naturalHeight > 0) {
                const r = img.naturalWidth / img.naturalHeight;
                setAspectMap((prev) =>
                  prev[cur.sha256] === r ? prev : { ...prev, [cur.sha256]: r }
                );
              }
            }}
          />
        )}

        {hasLive && (
          <button
            type="button"
            class={`lb-live ${liveOn ? 'on' : ''}`}
            aria-pressed={liveOn}
            onClick={(e) => {
              e.stopPropagation();
              setLiveOn((v) => !v);
            }}
          >
            实况
          </button>
        )}

        {isCoverOnly && (
          <p class="lb-note">{cur.notice || '视频没有存下来，只有封面'}</p>
        )}

        {isPlayableVideo && (
          <>
            <span class={`lb-big gl ${playing ? 'hide' : ''}`} aria-hidden="true">
              <Play size={28} fill="currentColor" strokeWidth={1.5} style={{ marginLeft: '3px' }} />
            </span>
            <div class="lb-play" onClick={(e) => e.stopPropagation()}>
              <button
                type="button"
                class="icon-btn"
                aria-label={playing ? '暂停' : '播放'}
                onClick={togglePlay}
              >
                {playing ? (
                  <Pause size={18} fill="currentColor" strokeWidth={1.5} />
                ) : (
                  <Play size={18} fill="currentColor" strokeWidth={1.5} />
                )}
              </button>
              <span class="lb-t">{fmtClock(vidTime)}</span>
              <input
                type="range"
                class="lb-zoom-slider"
                min={0}
                max={Math.max(0.1, vidDur)}
                step={0.1}
                value={vidTime}
                aria-label="播放进度"
                style={{ '--slider-pct': sliderPct } as JSX.CSSProperties}
                onInput={(e) => {
                  const val = Number(e.currentTarget.value);
                  setVidTime(val);
                  if (videoRef.current) videoRef.current.currentTime = val;
                }}
              />
              <span class="lb-t">{fmtClock(vidDur)}</span>
              <button
                type="button"
                class="icon-btn"
                aria-label={muted ? '取消静音' : '静音'}
                aria-pressed={muted}
                onClick={() => {
                  setMuted((m) => {
                    if (videoRef.current) videoRef.current.muted = !m;
                    return !m;
                  });
                }}
              >
                {muted ? <VolumeX size={18} /> : <Volume2 size={18} />}
              </button>
            </div>
          </>
        )}
      </div>

      {showInfo && (
        <div class="lb-info cap gl lb-ui">
          <Avatar
            id={cur.senderName || cur.sha256}
            name={cur.senderName || '?'}
            sha256={cur.senderAvatar}
            size={34}
            round
          />
          <span style={{ minWidth: 0 }}>
            <b class="truncate">{cur.senderName || '未知'}</b>
            {cur.sentTs ? (
              <span class="truncate">{fmtFullDateTime(cur.sentTs, { compactThisYear: true })}</span>
            ) : null}
          </span>
        </div>
      )}

      <div class="lb-acts lb-ui">
        <div class="cap gl">
          {!isVideo && (
            <button
              type="button"
              class="icon-btn"
              aria-label="旋转"
              title="旋转"
              onClick={() => {
                tfRef.current.r += 90;
                tfRef.current.z = 1;
                tfRef.current.x = 0;
                tfRef.current.y = 0;
                setZoomed(false);
                paint(320);
              }}
            >
              <RotateCw size={17} />
            </button>
          )}
          {onLocate && cur.roomId && cur.messageId ? (
            <button
              type="button"
              class="icon-btn"
              aria-label="在聊天中定位"
              title="在聊天中定位"
              onClick={() => {
                const rid = cur.roomId!;
                const mid = cur.messageId!;
                onClose();
                onLocate(rid, mid);
              }}
            >
              <MessageSquare size={17} />
            </button>
          ) : null}
          <a
            class="icon-btn"
            href={rawUrl}
            target="_blank"
            rel="noopener noreferrer"
            aria-label="打开原文件"
            title="打开原文件"
          >
            <ExternalLink size={17} />
          </a>
        </div>
        <button
          type="button"
          class="cap gl lb-x"
          aria-label="关闭"
          title="关闭"
          onClick={closeAnimated}
        >
          <X size={18} />
        </button>
      </div>

      {items.length > 1 && (
        <>
          <button
            type="button"
            class="lb-ar p gl lb-ui"
            aria-label="上一个"
            onClick={() => stepItem(-1)}
          >
            <ChevronLeft size={20} />
          </button>
          <button
            type="button"
            class="lb-ar n gl lb-ui"
            aria-label="下一个"
            onClick={() => stepItem(1)}
          >
            <ChevronRight size={20} />
          </button>
          <div class="lb-cnt gl lb-ui">
            {idx + 1} / {items.length}
          </div>
        </>
      )}
    </div>
  );
}
