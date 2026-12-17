import { useEffect, useRef, useState } from 'preact/hooks';
import { X, MapPin, ZoomIn, ZoomOut, CircleDot, ExternalLink } from 'lucide-preact';
import { blobUrl } from '../../lib/api';
import type { LightboxMedia } from '../../lib/ui-types';

export function Lightbox({
  media,
  onClose,
  onLocate,
}: {
  media: LightboxMedia | null;
  onClose: () => void;
  onLocate?: (roomId: string, messageId: number) => void;
}) {
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const [liveMode, setLiveMode] = useState(false);
  const imgRef = useRef<HTMLImageElement>(null);
  const panRef = useRef({ x: 0, y: 0 });
  const dragRef = useRef({
    active: false,
    startX: 0,
    startY: 0,
    baseX: 0,
    baseY: 0,
    moved: false,
  });

  useEffect(() => {
    setZoom(1);
    panRef.current = { x: 0, y: 0 };
    setPan({ x: 0, y: 0 });
    setLiveMode(false);
  }, [media?.sha256, media?.liveVideoSha256]);

  const applyZoom = (next: number) => {
    const clamped = Math.max(1, Math.min(4, Number(next.toFixed(2))));
    setZoom(clamped);
    if (clamped <= 1.01) {
      panRef.current = { x: 0, y: 0 };
      setPan({ x: 0, y: 0 });
    }
  };

  useEffect(() => {
    if (!media) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
      else if (media.kind !== 'video' && (e.key === '+' || e.key === '=')) {
        e.preventDefault();
        setZoom((z) => Math.min(4, Number((z + 0.5).toFixed(2))));
      } else if (media.kind !== 'video' && e.key === '-') {
        e.preventDefault();
        setZoom((z) => {
          const nz = Math.max(1, Number((z - 0.5).toFixed(2)));
          if (nz <= 1.01) setPan({ x: 0, y: 0 });
          return nz;
        });
      } else if (media.kind !== 'video' && (e.key === '0' || e.key.toLowerCase() === 'r')) {
        e.preventDefault();
        setZoom(1);
        setPan({ x: 0, y: 0 });
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [media, onClose]);

  if (!media) return null;
  const src = blobUrl(media.sha256);
  const hasLive = Boolean(media.liveVideoSha256);
  const isVideo = media.kind === 'video' || (hasLive && liveMode);
  const videoSrc = media.kind === 'video' ? src : blobUrl(media.liveVideoSha256);

  return (
    <div
      class="lightbox scrim-in"
      role="dialog"
      aria-modal="true"
      aria-label="媒体预览"
      onClick={(e) => {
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

      <div
        class="lb-stage"
        onClick={(e) => {
          if (e.target === e.currentTarget) onClose();
        }}
        onWheel={(e) => {
          if (isVideo) return;
          e.preventDefault();
          const step = e.deltaY < 0 ? 0.25 : -0.25;
          applyZoom(zoom + step);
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
            alt={media.alt || '原图预览'}
            draggable={false}
            class={`lb-img ${zoom > 1 ? 'zoomed' : ''} ${dragging ? 'dragging' : ''}`}
            style={{
              transform: `translate3d(${pan.x}px, ${pan.y}px, 0) scale(${zoom})`,
            }}
            onDblClick={(e) => {
              e.stopPropagation();
              if (zoom > 1.05) applyZoom(1);
              else applyZoom(2.2);
            }}
            onPointerDown={(e) => {
              if (e.button !== 0 || zoom <= 1) return;
              e.stopPropagation();
              e.currentTarget.setPointerCapture?.(e.pointerId);
              dragRef.current = {
                active: true,
                startX: e.clientX,
                startY: e.clientY,
                baseX: panRef.current.x,
                baseY: panRef.current.y,
                moved: false,
              };
              setDragging(true);
            }}
            onPointerMove={(e) => {
              const dg = dragRef.current;
              if (!dg.active) return;
              const dx = e.clientX - dg.startX;
              const dy = e.clientY - dg.startY;
              if (Math.abs(dx) > 3 || Math.abs(dy) > 3) dg.moved = true;
              const maxPan = (zoom - 1) * 460;
              const nx = Math.max(-maxPan, Math.min(maxPan, dg.baseX + dx));
              const ny = Math.max(-maxPan, Math.min(maxPan, dg.baseY + dy));
              panRef.current = { x: nx, y: ny };
              if (imgRef.current) {
                imgRef.current.style.transform = `translate3d(${nx.toFixed(1)}px, ${ny.toFixed(1)}px, 0) scale(${zoom})`;
              }
            }}
            onPointerUp={(e) => {
              if (!dragRef.current.active) return;
              dragRef.current.active = false;
              setDragging(false);
              setPan({ ...panRef.current });
              e.currentTarget.releasePointerCapture?.(e.pointerId);
            }}
            onPointerCancel={() => {
              dragRef.current.active = false;
              setDragging(false);
              setPan({ ...panRef.current });
            }}
          />
        )}
      </div>

      <div class="lb-pill pop-in" role="toolbar" aria-label="媒体工具条">
        {media.notice && (
          <>
            <span class="lb-notice">{media.notice}</span>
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
                setZoom(1);
                setPan({ x: 0, y: 0 });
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
              disabled={zoom <= 1}
              onClick={() => applyZoom(zoom - 0.5)}
            >
              <ZoomOut size={15} aria-hidden="true" />
            </button>
            <button
              type="button"
              class={`lb-btn lb-pct mono press ${zoom > 1.01 ? 'zoomed' : ''}`}
              aria-label="重置缩放"
              title="点击恢复 100% (0)"
              onClick={() => applyZoom(1)}
            >
              {Math.round(zoom * 100)}%
            </button>
            <button
              type="button"
              class="lb-btn icon-only press"
              aria-label="放大"
              disabled={zoom >= 4}
              onClick={() => applyZoom(zoom + 0.5)}
            >
              <ZoomIn size={15} aria-hidden="true" />
            </button>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {media.roomId && media.messageId != null && onLocate && (
          <button
            type="button"
            class="lb-btn press"
            onClick={() => {
              if (media.roomId && media.messageId != null) {
                onLocate(media.roomId, media.messageId);
              }
              onClose();
            }}
          >
            <MapPin size={14} aria-hidden="true" />
            定位消息
          </button>
        )}
        <a
          href={blobUrl(media.sha256, { raw: true })}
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
