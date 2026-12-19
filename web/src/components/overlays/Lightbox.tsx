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
    setActiveIdx(initialIndex);
  }, [media, initialIndex]);

  const currentMedia = gallery ? gallery[activeIdx] || media : media;

  const resetPan = () => {
    panRef.current = { x: 0, y: 0 };
    setPan({ x: 0, y: 0 });
  };

  useEffect(() => {
    setZoom(1);
    resetPan();
    setLiveMode(false);
  }, [currentMedia?.sha256, currentMedia?.liveVideoSha256]);

  const stepGallery = useCallback(
    (delta: number) => {
      if (!gallery) return;
      setActiveIdx((i) => (i + delta + gallery.length) % gallery.length);
    },
    [gallery]
  );

  const applyZoom = (next: number) => {
    const clamped = Math.max(1, Math.min(4, Number(next.toFixed(2))));
    setZoom(clamped);
    if (clamped <= 1.01) {
      resetPan();
    }
  };

  useEffect(() => {
    if (!currentMedia) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
      else if (gallery && e.key === 'ArrowLeft') {
        e.preventDefault();
        stepGallery(-1);
      } else if (gallery && e.key === 'ArrowRight') {
        e.preventDefault();
        stepGallery(1);
      } else if (currentMedia.kind !== 'video' && (e.key === '+' || e.key === '=')) {
        e.preventDefault();
        setZoom((z) => Math.min(4, Number((z + 0.5).toFixed(2))));
      } else if (currentMedia.kind !== 'video' && e.key === '-') {
        e.preventDefault();
        setZoom((z) => {
          const nz = Math.max(1, Number((z - 0.5).toFixed(2)));
          if (nz <= 1.01) resetPan();
          return nz;
        });
      } else if (currentMedia.kind !== 'video' && (e.key === '0' || e.key.toLowerCase() === 'r')) {
        e.preventDefault();
        setZoom(1);
        resetPan();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [currentMedia, gallery, stepGallery, onClose]);

  if (!currentMedia) return null;
  const src = blobUrl(currentMedia.sha256);
  const hasLive = Boolean(currentMedia.liveVideoSha256);
  const isVideo = currentMedia.kind === 'video' || (hasLive && liveMode);
  const videoSrc = currentMedia.kind === 'video' ? src : blobUrl(currentMedia.liveVideoSha256);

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
            alt={currentMedia.alt || '原图预览'}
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
                setZoom(1);
                resetPan();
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
