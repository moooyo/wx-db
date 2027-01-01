import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type MouseEvent,
  type PointerEvent,
  type WheelEvent,
} from 'react';
import { Button, Slider, Surface, Toolbar, type Tool } from '../glass/ui';
import { blobUrl, fmtFullDateTime, prefersReducedMotion } from '../lib/api';
import type { AnchorRect, LightboxMedia } from '../lib/ui-types';
import { Avatar } from './Common';

export interface ViewerProps {
  media: LightboxMedia;
  onClose: () => void;
  onLocate?: (roomId: string, messageId: number) => void;
}

const EASE = 'cubic-bezier(.32,.72,0,1)';

function fmtSec(sec: number): string {
  const s = Math.max(0, Math.floor(sec || 0));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

/**
 * Full-screen Liquid Glass image, Live Photo, and video viewer.
 * Mirrors `design/Viewer.dc.html` and `spec/07-viewer.md`.
 */
export function Viewer({ media, onClose, onLocate }: ViewerProps) {
  const list = useMemo(
    () => (media.items && media.items.length > 0 ? media.items : [media]),
    [media]
  );
  const startIdx = Math.max(0, Math.min(list.length - 1, media.index ?? 0));

  const [prevMedia, setPrevMedia] = useState(media);
  const [idx, setIdx] = useState(startIdx);
  const [hasStepped, setHasStepped] = useState(false);

  // Sync displayed index when `media` updates asynchronously (e.g. Chat room gallery enrichment),
  // preserving the item the user stepped to if still present in the updated list.
  if (media !== prevMedia) {
    setPrevMedia(media);
    const prevList =
      prevMedia.items && prevMedia.items.length > 0 ? prevMedia.items : [prevMedia];
    const prevCur = prevList[Math.max(0, Math.min(prevList.length - 1, idx))] || prevMedia;

    const findInList = (target: LightboxMedia): number => {
      if (target.messageId != null) {
        const exact = list.findIndex(
          (it) =>
            it.sha256 === target.sha256 &&
            it.kind === target.kind &&
            it.messageId === target.messageId
        );
        if (exact >= 0) return exact;
      }
      return list.findIndex((it) => it.sha256 === target.sha256 && it.kind === target.kind);
    };

    let nextIdx = startIdx;
    if (hasStepped) {
      const matched = findInList(prevCur);
      if (matched >= 0) {
        nextIdx = matched;
      } else {
        setHasStepped(false);
      }
    } else if (media.index == null) {
      const matched = findInList(prevCur);
      if (matched >= 0) {
        nextIdx = matched;
      }
    }
    if (nextIdx !== idx) {
      setIdx(nextIdx);
    }
  }

  const safeIdx = Math.max(0, Math.min(list.length - 1, idx));
  const [zoomed, setZoomed] = useState(false);
  const [liveOn, setLiveOn] = useState(false);
  const [playing, setPlaying] = useState(false);
  const [curTime, setCurTime] = useState(0);
  const [duration, setDuration] = useState(0);
  const [mute, setMute] = useState(false);
  const [closing, setClosing] = useState(false);
  const [loadedFull, setLoadedFull] = useState<Record<string, string>>({});
  const [ratios, setRatios] = useState<Record<string, number>>({});

  const rootRef = useRef<HTMLDivElement>(null);
  const bgRef = useRef<HTMLDivElement>(null);
  const mediaRef = useRef<HTMLDivElement>(null);
  const videoRef = useRef<HTMLVideoElement>(null);
  const prevFocusRef = useRef<HTMLElement | null>(null);
  const didAnimateOpenRef = useRef(false);
  const originRectRef = useRef(media.originRect);
  const unmountedRef = useRef(false);
  const T = useRef({ z: 1, x: 0, y: 0, r: 0 });
  const dragRef = useRef<{
    x: number;
    y: number;
    ox: number;
    oy: number;
    mv: boolean;
    ax?: 'x' | 'y';
    dx: number;
    dy: number;
  } | null>(null);
  const heldAtRef = useRef(0);
  const closingRef = useRef(false);

  const cur = list[safeIdx] || media;
  const curItemKey = `${cur.kind}:${cur.messageId ?? ''}:${cur.sha256}`;
  const isVideo = cur.kind === 'video';
  const isCoverOnly = isVideo && Boolean(cur.coverOnly);
  const isPlayableVid = isVideo && !isCoverOnly;
  const hasLive = !isVideo && Boolean(cur.liveVideoSha256);

  const ratio =
    ratios[cur.sha256] ||
    (cur.width && cur.height && cur.width > 0 && cur.height > 0 ? cur.width / cur.height : 1.4);

  // Progressive image loading: show thumb=800 immediately, upgrade to original once decoded.
  const thumbSrc = useMemo(() => {
    if (isVideo) {
      const posterSha = cur.thumbSha256 || (isCoverOnly ? cur.sha256 : null);
      return posterSha ? blobUrl(posterSha, { thumb: 800 }) : '';
    }
    return blobUrl(cur.sha256, { thumb: 800 });
  }, [cur.sha256, cur.thumbSha256, isVideo, isCoverOnly]);

  const fullSrc = useMemo(() => (isVideo ? '' : blobUrl(cur.sha256)), [cur.sha256, isVideo]);
  const activeImgSrc = !isVideo && loadedFull[cur.sha256] ? loadedFull[cur.sha256] : thumbSrc;

  useEffect(() => {
    if (isVideo || !fullSrc || loadedFull[cur.sha256]) return;
    let alive = true;
    const img = new Image();
    img.onload = () => {
      if (!alive) return;
      if (img.naturalWidth > 0 && img.naturalHeight > 0) {
        setRatios((prev) =>
          prev[cur.sha256] ? prev : { ...prev, [cur.sha256]: img.naturalWidth / img.naturalHeight }
        );
      }
      setLoadedFull((prev) => ({ ...prev, [cur.sha256]: fullSrc }));
    };
    img.src = fullSrc;
    return () => {
      alive = false;
    };
  }, [cur.sha256, fullSrc, isVideo, loadedFull]);

  // Preload previous and next media thumbnails/originals.
  useEffect(() => {
    if (list.length < 2) return;
    const neighbors = [
      list[(safeIdx - 1 + list.length) % list.length],
      list[(safeIdx + 1) % list.length],
    ];
    for (const item of neighbors) {
      if (!item || item.kind === 'video') continue;
      const pre = new Image();
      pre.src = blobUrl(item.sha256, { thumb: 800 });
    }
  }, [safeIdx, list]);

  // Reset playback and live-photo state only when the displayed media item actually changes.
  // Keep `playing` false until real `<video>` events confirm playback has started.
  useEffect(() => {
    setCurTime(0);
    setDuration((cur.durationMs || 0) / 1000);
    setLiveOn(false);
    setPlaying(false);
  }, [curItemKey]);

  // Populate initial duration if async gallery enrichment supplies it for the current item.
  useEffect(() => {
    if (cur.durationMs && cur.durationMs > 0) {
      setDuration((prev) => (prev > 0 ? prev : cur.durationMs! / 1000));
    }
  }, [cur.durationMs]);

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
    };
  }, []);

  const fitScale = useCallback(() => {
    const m = mediaRef.current;
    const q = rootRef.current;
    if (!m || !q || Math.round(T.current.r / 90) % 2 === 0) return 1;
    return Math.min((q.offsetWidth - 40) / m.offsetHeight, (q.offsetHeight - 152) / m.offsetWidth, 1.6);
  }, []);

  const formatTransform = useCallback(() => {
    const t = T.current;
    if (t.z === 1 && !t.x && !t.y && !t.r) return 'none';
    return `translate(${t.x}px,${t.y}px) rotate(${t.r}deg) scale(${t.z * fitScale()})`;
  }, [fitScale]);

  const paint = useCallback(
    (ms: number) => {
      const m = mediaRef.current;
      if (!m) return;
      m.style.transition = ms && !prefersReducedMotion() ? `transform ${ms}ms ${EASE}` : 'none';
      m.style.transform = formatTransform();
    },
    [formatTransform]
  );

  const clampPan = useCallback(() => {
    const t = T.current;
    const m = mediaRef.current;
    const q = rootRef.current;
    if (!m || !q) return;
    const X = Math.max(0, (m.offsetWidth * t.z - q.offsetWidth) / 2 + 40);
    const Y = Math.max(0, (m.offsetHeight * t.z - q.offsetHeight) / 2 + 84);
    t.x = Math.max(-X, Math.min(X, t.x));
    t.y = Math.max(-Y, Math.min(Y, t.y));
  }, []);

  const rectToKeyframe = useCallback((r: AnchorRect) => {
    const m = mediaRef.current;
    const q = rootRef.current;
    if (!m || !q) return { transform: 'scale(.95)', clipPath: 'inset(0px round 10px)' };
    const w = m.offsetWidth || 1;
    const h = m.offsetHeight || 1;
    const R = q.getBoundingClientRect();
    const k = R.width / (q.offsetWidth || 1) || 1;
    const tw = r.width / k;
    const th = r.height / k;
    const s = Math.max(tw / w, th / h, 0.05);
    const cx = (r.left + r.width / 2 - R.left) / k - q.offsetWidth / 2;
    const cy = (r.top + r.height / 2 - R.top) / k - q.offsetHeight / 2;
    const a = Math.max(0, (h * s - th) / 2 / s);
    const b = Math.max(0, (w * s - tw) / 2 / s);
    return {
      transform: `translate(${cx}px,${cy}px) scale(${s})`,
      clipPath: `inset(${a}px ${b}px round ${8 / s}px)`,
    };
  }, []);

  // Entry animation & focus management (guarded for React 19 StrictMode and async media updates).
  useEffect(() => {
    const root = rootRef.current;
    const bg = bgRef.current;
    const m = mediaRef.current;
    if (!root || !bg || !m) return;

    const active = document.activeElement as HTMLElement | null;
    if (!prevFocusRef.current && active && !root.contains(active)) {
      prevFocusRef.current = active;
    }
    if (!root.contains(document.activeElement)) {
      root.focus({ preventScroll: true });
    }

    if (didAnimateOpenRef.current) return;
    didAnimateOpenRef.current = true;

    const calm = prefersReducedMotion();
    if (!calm) {
      bg.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 260, easing: 'ease-out' });
      root.querySelectorAll('.lb-ui').forEach((el) =>
        el.animate([{ opacity: 0 }, { opacity: 1 }], {
          duration: 220,
          delay: 120,
          fill: 'backwards',
          easing: 'ease-out',
        })
      );
      const fromRect = originRectRef.current;
      m.animate(
        fromRect
          ? [rectToKeyframe(fromRect), { transform: 'none', clipPath: 'inset(0px round 10px)' }]
          : [
              { transform: 'scale(.95)', opacity: 0 },
              { transform: 'none', opacity: 1 },
            ],
        { duration: 360, easing: EASE }
      );
      m.animate(
        [
          { boxShadow: '0 24px 70px -18px rgba(0,0,0,0)' },
          { boxShadow: '0 24px 70px -18px rgba(0,0,0,.34)' },
        ],
        { duration: 260, delay: 340, fill: 'backwards' }
      );
    }
  }, [rectToKeyframe]);

  const zoom = useCallback(
    (nextZ: number, clientPt: { clientX: number; clientY: number } | null, ms: number) => {
      const q = rootRef.current;
      if (!q) return;
      const t = T.current;
      const R = q.getBoundingClientRect();
      const k = R.width / (q.offsetWidth || 1) || 1;
      const px = clientPt ? (clientPt.clientX - R.left) / k - q.offsetWidth / 2 : 0;
      const py = clientPt ? (clientPt.clientY - R.top) / k - q.offsetHeight / 2 : 0;
      const z = Math.max(1, Math.min(4, nextZ));
      const f = z / t.z;
      t.x = px - (px - t.x) * f;
      t.y = py - (py - t.y) * f;
      t.z = z;
      if (z === 1) {
        t.x = 0;
        t.y = 0;
      } else {
        clampPan();
      }
      paint(ms);
      setZoomed(z > 1);
    },
    [clampPan, paint]
  );

  const close = useCallback(() => {
    if (closingRef.current) return;
    closingRef.current = true;
    setClosing(true);
    videoRef.current?.pause();

    const m = mediaRef.current;
    const bg = bgRef.current;
    const calm = prefersReducedMotion();
    const dur = calm ? 1 : 300;

    if (m && bg && !calm) {
      const nowTf = getComputedStyle(m).transform;
      m.style.transition = 'none';
      let targetRect: AnchorRect | null = media.getThumbRect ? media.getThumbRect(cur) : null;
      if (!targetRect && cur.sha256) {
        const el = document.querySelector<HTMLElement>(
          `[data-thumb-sha="${cur.sha256}"]`
        );
        if (el) {
          const r = el.getBoundingClientRect();
          if (r.width > 4 && r.bottom > 40 && r.top < window.innerHeight - 20) {
            targetRect = {
              top: r.top,
              left: r.left,
              right: r.right,
              bottom: r.bottom,
              width: r.width,
              height: r.height,
            };
          }
        }
      }
      m.animate(
        targetRect
          ? [{ transform: nowTf, clipPath: 'inset(0px round 10px)' }, rectToKeyframe(targetRect)]
          : [
              { transform: nowTf, opacity: 1 },
              { transform: `${nowTf === 'none' ? '' : nowTf} scale(.94)`, opacity: 0 },
            ],
        { duration: dur, easing: EASE, fill: 'forwards' }
      );
      bg.animate([{ opacity: getComputedStyle(bg).opacity }, { opacity: 0 }], {
        duration: dur,
        easing: 'ease-in',
        fill: 'forwards',
      });
    }

    const prevFocus = prevFocusRef.current;
    window.setTimeout(() => {
      if (unmountedRef.current) return;
      onClose();
      if (prevFocus && prevFocus.isConnected) {
        prevFocus.focus({ preventScroll: true });
      }
    }, dur);
  }, [cur, media, onClose, rectToKeyframe]);

  const step = useCallback(
    (delta: number) => {
      if (list.length < 2 || closingRef.current) return;
      videoRef.current?.pause();
      T.current = { z: 1, x: 0, y: 0, r: 0 };
      paint(0);
      if (bgRef.current) bgRef.current.style.opacity = '';
      setZoomed(false);
      setLiveOn(false);
      setPlaying(false);
      setHasStepped(true);
      setIdx((prev) => {
        const base = Math.max(0, Math.min(list.length - 1, prev));
        return (base + delta + list.length) % list.length;
      });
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
    [list.length, paint]
  );

  const toggleVideo = useCallback(() => {
    const v = videoRef.current;
    if (!v || !isPlayableVid) return;
    if (v.paused) {
      if (v.ended) v.currentTime = 0;
      const playPromise = v.play();
      if (playPromise && typeof playPromise.catch === 'function') {
        void playPromise.catch(() => {
          setPlaying(false);
        });
      }
    } else {
      v.pause();
    }
  }, [isPlayableVid]);

  const seekVideo = useCallback((val: number) => {
    const v = videoRef.current;
    setCurTime(val);
    if (v && Number.isFinite(val)) {
      v.currentTime = val;
    }
  }, []);

  const turn = useCallback(() => {
    T.current = { z: 1, x: 0, y: 0, r: T.current.r + 90 };
    setZoomed(false);
    paint(320);
  }, [paint]);

  const onPointerDown = (e: PointerEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    if (e.button !== 0 || target.closest('button,input,.lb-play,.lb-live')) return;
    dragRef.current = {
      x: e.clientX,
      y: e.clientY,
      ox: T.current.x,
      oy: T.current.y,
      mv: false,
      dx: 0,
      dy: 0,
    };
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // ignore synthetic events
    }
  };

  const onPointerMove = (e: PointerEvent<HTMLDivElement>) => {
    const g = dragRef.current;
    const q = rootRef.current;
    const m = mediaRef.current;
    if (!g || !q || !m) return;
    const k = q.getBoundingClientRect().width / (q.offsetWidth || 1) || 1;
    const dx = (e.clientX - g.x) / k;
    const dy = (e.clientY - g.y) / k;
    if (!g.mv && Math.hypot(dx, dy) < 6) return;
    g.mv = true;
    g.dx = dx;
    g.dy = dy;
    if (T.current.z > 1) {
      T.current.x = g.ox + dx;
      T.current.y = g.oy + dy;
      clampPan();
      paint(0);
      return;
    }
    if (!g.ax) g.ax = Math.abs(dx) > Math.abs(dy) ? 'x' : 'y';
    m.style.transition = 'none';
    if (g.ax === 'x') {
      m.style.transform = `translateX(${list.length > 1 ? dx : dx * 0.25}px)`;
    } else {
      const d = Math.max(0, dy);
      m.style.transform = `translate(${dx * 0.6}px,${dy < 0 ? dy * 0.25 : dy}px) scale(${1 - Math.min(0.3, d / 1400)})`;
      if (bgRef.current) bgRef.current.style.opacity = String(1 - Math.min(0.7, d / 500));
    }
  };

  const onPointerUp = (e: PointerEvent<HTMLDivElement>) => {
    const g = dragRef.current;
    dragRef.current = null;
    if (!g) return;
    heldAtRef.current = performance.now();
    if (!g.mv) {
      if (e.type === 'pointercancel') return;
      if (isVideo) {
        if (isPlayableVid) toggleVideo();
      } else {
        zoom(T.current.z > 1 ? 1 : 2.2, e, 320);
      }
      return;
    }
    if (T.current.z > 1) return;
    if (g.ax === 'x' && Math.abs(g.dx) > 70 && list.length > 1) {
      step(g.dx < 0 ? 1 : -1);
      return;
    }
    if (g.ax === 'y' && g.dy > 90) {
      close();
      return;
    }
    if (bgRef.current) bgRef.current.style.opacity = '';
    paint(280);
  };

  const onBgClick = (e: MouseEvent<HTMLDivElement>) => {
    const target = e.target as HTMLElement;
    if (target.closest('.lb-m,.lb-ui,button,input') || performance.now() - heldAtRef.current < 60) {
      return;
    }
    close();
  };

  const onWheel = (e: WheelEvent<HTMLDivElement>) => {
    if (isVideo || closingRef.current) return;
    zoom(T.current.z * Math.exp(-e.deltaY * 0.0022), e, 90);
  };

  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    const k = e.key;
    // Allow global Cmd/Ctrl+K shortcut to bubble to window.
    if ((e.metaKey || e.ctrlKey) && k.toLowerCase() === 'k') {
      return;
    }
    const target = e.target as HTMLElement;
    e.stopPropagation();
    if (k === 'Escape') {
      e.preventDefault();
      close();
      return;
    }
    if (k === 'Tab' && rootRef.current) {
      const focusables = Array.from(
        rootRef.current.querySelectorAll<HTMLElement>(
          'button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])'
        )
      ).filter(
        (el) =>
          el.offsetWidth > 0 &&
          el.tabIndex >= 0 &&
          !el.closest('[aria-hidden="true"], [inert]')
      );
      const a = focusables.indexOf(document.activeElement as HTMLElement);
      if (
        focusables.length > 0 &&
        ((e.shiftKey && a <= 0) || (!e.shiftKey && a === focusables.length - 1))
      ) {
        e.preventDefault();
        focusables[e.shiftKey ? focusables.length - 1 : 0].focus();
      }
      return;
    }
    if (target.tagName === 'INPUT') return;
    if (k === 'ArrowLeft') {
      step(-1);
    } else if (k === 'ArrowRight') {
      step(1);
    } else if (k === ' ' && target === rootRef.current) {
      e.preventDefault();
      if (isPlayableVid) toggleVideo();
      else close();
    } else if (!isVideo && (k === '+' || k === '=')) {
      zoom(T.current.z * 1.3, null, 200);
    } else if (!isVideo && k === '-') {
      zoom(T.current.z / 1.3, null, 200);
    } else if (!isVideo && k === '0') {
      zoom(1, null, 260);
    }
  };

  const tools: Tool[] = [];
  if (!isVideo) {
    tools.push({ icon: 'rotate', label: '旋转', onPress: turn });
  }
  if (cur.roomId && cur.messageId && onLocate) {
    tools.push({
      icon: 'locate',
      label: '在聊天中定位',
      onPress: () => onLocate(cur.roomId!, cur.messageId!),
    });
  }
  tools.push({
    icon: 'open',
    label: '打开原文件',
    onPress: () => {
      window.open(blobUrl(cur.sha256, { raw: true }), '_blank', 'noopener,noreferrer');
    },
  });

  const mediaClass = `lb-m${
    isVideo ? (isCoverOnly ? ' still' : ' vid') : zoomed ? ' zin' : ''
  }`;
  const mediaStyle = { '--q': ratio, aspectRatio: String(ratio) } as CSSProperties;
  const senderName = cur.senderName || '';
  const sentLabel = cur.sentTs ? fmtFullDateTime(cur.sentTs, { compactThisYear: true }) : '';

  return (
    <div
      ref={rootRef}
      className={`lbv${closing ? ' out' : ''}`}
      role="dialog"
      aria-modal="true"
      aria-label={isVideo ? '视频预览' : '图片预览'}
      tabIndex={-1}
      onClick={onBgClick}
      onKeyDown={onKeyDown}
      onWheel={onWheel}
    >
      <div ref={bgRef} className="lb-bg" />

      <div
        ref={mediaRef}
        className={mediaClass}
        style={mediaStyle}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
      >
        {isPlayableVid ? (
          <video
            key={curItemKey}
            ref={videoRef}
            src={blobUrl(cur.sha256)}
            poster={thumbSrc || undefined}
            autoPlay
            playsInline
            muted={mute}
            style={{
              width: '100%',
              height: '100%',
              objectFit: 'cover',
              display: 'block',
              pointerEvents: 'none',
            }}
            onPlay={() => setPlaying(true)}
            onPause={() => setPlaying(false)}
            onEnded={() => setPlaying(false)}
            onTimeUpdate={(e) => setCurTime(e.currentTarget.currentTime)}
            onLoadedMetadata={(e) => {
              const v = e.currentTarget;
              if (v.duration && Number.isFinite(v.duration)) setDuration(v.duration);
              if (v.videoWidth > 0 && v.videoHeight > 0) {
                setRatios((prev) => ({
                  ...prev,
                  [cur.sha256]: v.videoWidth / v.videoHeight,
                }));
              }
              setPlaying(!v.paused && !v.ended);
            }}
          />
        ) : (
          <img
            src={activeImgSrc}
            alt={cur.alt || `${senderName}发的${isVideo ? '视频' : '图片'}`}
            draggable={false}
            onLoad={(e) => {
              const im = e.currentTarget;
              if (im.naturalWidth > 0 && im.naturalHeight > 0 && !ratios[cur.sha256]) {
                setRatios((prev) => ({
                  ...prev,
                  [cur.sha256]: im.naturalWidth / im.naturalHeight,
                }));
              }
            }}
          />
        )}

        {hasLive && liveOn && cur.liveVideoSha256 && (
          <video
            src={blobUrl(cur.liveVideoSha256)}
            autoPlay
            playsInline
            onEnded={() => setLiveOn(false)}
            style={{
              position: 'absolute',
              inset: 0,
              width: '100%',
              height: '100%',
              objectFit: 'cover',
              pointerEvents: 'none',
            }}
          />
        )}

        {hasLive && (
          <div className="lb-live">
            <Button
              size="sm"
              text="实况"
              pressed={liveOn}
              onPress={() => setLiveOn((v) => !v)}
            />
          </div>
        )}

        {isCoverOnly && (
          <div className="lb-note">
            <Surface dark className="cnt">
              视频未保存，只有封面
            </Surface>
          </div>
        )}

        {isPlayableVid && (
          <>
            <div
              className={`lb-big${playing ? ' hide' : ''}`}
              aria-hidden="true"
              inert
              ref={(el) => {
                el?.querySelectorAll<HTMLElement>('button').forEach((b) => {
                  b.tabIndex = -1;
                });
              }}
            >
              <Button size="xl" icon="play" label="播放" />
            </div>
            <div className="lb-play">
              <Surface className="pbar">
                <button
                  type="button"
                  className="icon-btn"
                  aria-label={playing ? '暂停' : '播放'}
                  onClick={toggleVideo}
                >
                  <svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true">
                    <path
                      fill="currentColor"
                      d={
                        playing
                          ? 'M7 5h3.500v14H7zM13.500 5H17v14h-3.500z'
                          : 'M8 5.200v13.600a.8.8 0 0 0 1.200.7l11-6.800a.8.8 0 0 0 0-1.400l-11-6.800A.8.8 0 0 0 8 5.200Z'
                      }
                    />
                  </svg>
                </button>
                <span className="lb-t">{fmtSec(curTime)}</span>
                <div className="grow">
                  <Slider
                    value={curTime}
                    max={Math.max(0.1, duration || 1)}
                    onChange={seekVideo}
                    label="播放进度"
                  />
                </div>
                <span className="lb-t">{fmtSec(duration)}</span>
                <button
                  type="button"
                  className="icon-btn"
                  aria-label="静音"
                  aria-pressed={mute}
                  onClick={() => setMute((m) => !m)}
                >
                  <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                    <path d="M4.500 9.500h3L12 5.500v13l-4.500-4h-3Z" />
                    <path
                      d={
                        mute
                          ? 'm15.500 9.500 5 5M20.500 9.500l-5 5'
                          : 'M15.500 9a4.200 4.200 0 0 1 0 6M18 6.500a7.800 7.800 0 0 1 0 11'
                      }
                    />
                  </svg>
                </button>
              </Surface>
            </div>
          </>
        )}
      </div>

      {(senderName || sentLabel) && (
        <div className="lb-info lb-ui">
          <Surface className="who">
            <Avatar id={senderName} name={senderName} sha256={cur.senderAvatar} size={36} />
            <span style={{ minWidth: 0 }}>
              <b className="truncate">{senderName}</b>
              {sentLabel && <span className="truncate">{sentLabel}</span>}
            </span>
          </Surface>
        </div>
      )}

      <div className="lb-acts lb-ui">
        <Toolbar items={tools} label="操作" />
        <Button icon="close" label="关闭" onPress={close} />
      </div>

      {list.length > 1 && (
        <>
          <div className="lb-ar p lb-ui">
            <Button icon="back" label="上一个" onPress={() => step(-1)} />
          </div>
          <div className="lb-ar n lb-ui">
            <Button icon="next" label="下一个" onPress={() => step(1)} />
          </div>
          <div className="lb-cnt lb-ui">
            <Surface className="cnt">
              {safeIdx + 1} / {list.length}
            </Surface>
          </div>
        </>
      )}
    </div>
  );
}
