import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { ChevronDown, ChevronUp } from 'lucide-preact';
import { blobUrl, fmtDuration, fmtOffset, parseJsonSafe } from '../../lib/api';
import type { AttachmentRow, VoiceTranscriptSegment } from '../../lib/ui-types';

const WAVE_42 = [
  24, 38, 52, 40, 74, 62, 88, 56, 36, 68, 92, 76, 48, 34, 64, 96, 80, 58, 42, 72, 86,
  60, 44, 78, 90, 66, 38, 54, 84, 70, 46, 62, 88, 74, 52, 36, 66, 58, 42, 48, 34, 26,
] as const;

export function VoicePlayer({ attachment }: { attachment: AttachmentRow }) {
  const audioRef = useRef<HTMLAudioElement>(null);
  const trackRef = useRef<HTMLDivElement>(null);
  const windowRef = useRef<HTMLDivElement>(null);
  const playedBarsRef = useRef<HTMLDivElement>(null);
  const handleRef = useRef<HTMLDivElement>(null);
  const timeTextRef = useRef<HTMLSpanElement>(null);
  const rafRef = useRef<number | null>(null);
  const progressRef = useRef(0);
  const lastSecRef = useRef(0);
  const pendingSeekSecRef = useRef<number | null>(null);
  const dragRef = useRef({ active: false, startX: 0, moved: false });
  const [srcArmed, setSrcArmed] = useState(false);
  const [playing, setPlaying] = useState(false);
  const [scrubbing, setScrubbing] = useState(false);
  const [durMs, setDurMs] = useState(attachment.duration_ms || 0);
  const [activeSegIdx, setActiveSegIdx] = useState(-1);
  const [expanded, setExpanded] = useState(false);

  const segments = useMemo(
    () => parseJsonSafe<VoiceTranscriptSegment[]>(attachment.transcript_segments_json, []),
    [attachment.transcript_segments_json]
  );
  const hasTranscript = Boolean(attachment.transcript_text || segments.length > 0);

  useEffect(() => {
    setSrcArmed(false);
    setPlaying(false);
    setDurMs(attachment.duration_ms || 0);
    setActiveSegIdx(-1);
    pendingSeekSecRef.current = null;
    progressRef.current = 0;
    lastSecRef.current = -1;
  }, [attachment.blob_sha256, attachment.duration_ms]);

  const paintProgress = (ratio: number, ms: number) => {
    const p = Math.max(0, Math.min(1, ratio));
    progressRef.current = p;
    if (windowRef.current) {
      windowRef.current.style.transform = `scaleX(${p.toFixed(5)})`;
    }
    if (playedBarsRef.current) {
      playedBarsRef.current.style.clipPath = `inset(0 ${((1 - p) * 100).toFixed(3)}% 0 0)`;
    }
    if (handleRef.current && trackRef.current) {
      const w = trackRef.current.clientWidth;
      handleRef.current.style.transform = `translate3d(${(p * w).toFixed(2)}px, 0, 0) translateX(-50%)`;
    }
    const sec = Math.floor(ms / 1000);
    if (timeTextRef.current && sec !== lastSecRef.current) {
      lastSecRef.current = sec;
      timeTextRef.current.textContent = fmtDuration(ms);
    }
    if (expanded && segments.length > 0) {
      const idx = segments.findIndex((seg) => {
        const s = seg.start_ms ?? 0;
        const e = seg.end_ms ?? s + 4000;
        return ms >= s && ms <= e;
      });
      setActiveSegIdx((prev) => (prev === idx ? prev : idx));
    }
  };

  useLayoutEffect(() => {
    paintProgress(progressRef.current, progressRef.current * durMs);
  }, [durMs]);

  useEffect(() => {
    if (!playing) {
      if (rafRef.current) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      return;
    }

    let lastAudioT = audioRef.current?.currentTime ?? 0;
    let lastPerf = performance.now();

    const tick = (now: number) => {
      const a = audioRef.current;
      if (!a || a.paused || a.ended) {
        rafRef.current = null;
        return;
      }
      if (!dragRef.current.active) {
        const rawT = a.currentTime;
        const dur = isFinite(a.duration) && a.duration > 0 ? a.duration : durMs / 1000;
        if (Math.abs(rawT - lastAudioT) > 0.0005) {
          lastAudioT = rawT;
          lastPerf = now;
        }
        const elapsed = Math.min(0.08, Math.max(0, (now - lastPerf) / 1000));
        const smoothT = Math.min(dur || rawT, lastAudioT + elapsed);
        const ms = Math.round(smoothT * 1000);
        const ratio = dur > 0 ? smoothT / dur : 0;
        paintProgress(ratio, ms);
      }
      rafRef.current = requestAnimationFrame(tick);
    };

    rafRef.current = requestAnimationFrame(tick);
    return () => {
      if (rafRef.current) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
    };
  }, [playing, durMs, expanded]);

  // Attach `/blob/{sha}` lazily on play/seek so scrolling chat never triggers SILK transcoding.
  const ensureAudioSrc = (a: HTMLAudioElement): boolean => {
    if (!attachment.blob_sha256) return false;
    if (!a.getAttribute('src')) {
      a.src = blobUrl(attachment.blob_sha256);
      setSrcArmed(true);
    }
    return true;
  };

  const togglePlay = () => {
    const a = audioRef.current;
    if (!a || !ensureAudioSrc(a)) return;
    if (playing) a.pause();
    else a.play().catch(() => {});
  };

  const seekToMs = (ms: number, autoPlay = false) => {
    const a = audioRef.current;
    const total =
      (a && isFinite(a.duration) && a.duration > 0 ? Math.round(a.duration * 1000) : durMs) || 0;
    const clamped = Math.max(0, total ? Math.min(total, ms) : ms);
    const ratio = total > 0 ? clamped / total : 0;
    lastSecRef.current = -1;
    paintProgress(ratio, clamped);
    if (a && ensureAudioSrc(a)) {
      const targetSec = clamped / 1000;
      if (a.readyState >= 1) {
        pendingSeekSecRef.current = null;
        a.currentTime = targetSec;
      } else {
        pendingSeekSecRef.current = targetSec;
        if (!autoPlay) a.load();
      }
      if (autoPlay && !playing) a.play().catch(() => {});
    }
  };

  const seekFromClientX = (clientX: number) => {
    const tr = trackRef.current;
    const a = audioRef.current;
    const total =
      (a && isFinite(a.duration) && a.duration > 0 ? Math.round(a.duration * 1000) : durMs) || 0;
    if (!tr || !total) return;
    const rect = tr.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    seekToMs(Math.round(ratio * total), false);
  };

  return (
    <div class={`vg-card ${playing ? 'playing' : ''}`}>
      {attachment.blob_sha256 && (
        <audio
          ref={audioRef}
          src={srcArmed ? blobUrl(attachment.blob_sha256) : undefined}
          preload="none"
          onPlay={() => setPlaying(true)}
          onPause={() => setPlaying(false)}
          onEnded={() => {
            setPlaying(false);
            setActiveSegIdx(-1);
            lastSecRef.current = -1;
            paintProgress(0, 0);
          }}
          onLoadedMetadata={(e) => {
            const a = e.currentTarget;
            if (isFinite(a.duration)) {
              setDurMs(Math.round(a.duration * 1000));
            }
            if (pendingSeekSecRef.current != null) {
              a.currentTime = pendingSeekSecRef.current;
              pendingSeekSecRef.current = null;
            }
          }}
        />
      )}

      <div class="vg-top-row">
        <span class="vg-spacer" aria-hidden="true" />
        <div class="vg-range-pill mono">
          {playing && <span class="vg-live-dot" aria-hidden="true" />}
          <span ref={timeTextRef} class="vg-time-cur">
            0:00
          </span>
          <span class="subtle">/</span>
          <span class="subtle">{fmtDuration(durMs)}</span>
        </div>
        {hasTranscript ? (
          <button
            type="button"
            class="vg-tr-btn press"
            aria-label={expanded ? '收起转写' : '展开转写'}
            onClick={() => setExpanded((v) => !v)}
          >
            <span>转写</span>
            {expanded ? (
              <ChevronUp size={13} aria-hidden="true" />
            ) : (
              <ChevronDown size={13} aria-hidden="true" />
            )}
          </button>
        ) : (
          <span class="vg-spacer" aria-hidden="true" />
        )}
      </div>

      <div
        ref={trackRef}
        class="vg-stage"
        role="button"
        tabIndex={0}
        aria-label={playing ? '点击暂停语音，拖动调整进度' : '点击播放语音，拖动调整进度'}
        title="点击播放 / 暂停，拖动滑块调整进度"
        onKeyDown={(e) => {
          if (e.key === ' ' || e.key === 'Enter') {
            e.preventDefault();
            togglePlay();
          }
        }}
        onPointerDown={(e) => {
          if (e.button !== 0 || !attachment.blob_sha256) return;
          e.currentTarget.setPointerCapture(e.pointerId);
          dragRef.current = { active: true, startX: e.clientX, moved: false };
          setScrubbing(true);
        }}
        onPointerMove={(e) => {
          const dg = dragRef.current;
          if (!dg.active) return;
          if (!dg.moved && Math.abs(e.clientX - dg.startX) > 5) {
            dg.moved = true;
          }
          if (dg.moved) seekFromClientX(e.clientX);
        }}
        onPointerUp={(e) => {
          const dg = dragRef.current;
          if (!dg.active) return;
          dg.active = false;
          setScrubbing(false);
          e.currentTarget.releasePointerCapture?.(e.pointerId);
          if (!dg.moved) {
            togglePlay();
          }
        }}
        onPointerCancel={() => {
          dragRef.current.active = false;
          setScrubbing(false);
        }}
      >
        <div ref={windowRef} class="vg-window" aria-hidden="true" />
        <div class="vg-bars vg-bars-base" aria-hidden="true">
          {WAVE_42.map((h, idx) => (
            <span key={idx} class="vg-bar" style={{ height: `${h}%` }} />
          ))}
        </div>
        <div ref={playedBarsRef} class="vg-bars vg-bars-played" aria-hidden="true">
          {WAVE_42.map((h, idx) => (
            <span key={idx} class="vg-bar played" style={{ height: `${h}%` }} />
          ))}
        </div>
        <div ref={handleRef} class={`vg-handle ${scrubbing ? 'dragging' : ''}`} aria-hidden="true">
          <span class="vg-needle" />
          <span class="vg-crystal" />
        </div>
      </div>

      {expanded && hasTranscript && (
        <div class="voice-segs">
          {segments.length > 0 ? (
            segments.map((seg, idx) => {
              const start = seg.start_ms ?? 0;
              const active = playing && activeSegIdx === idx;
              return (
                <button
                  key={idx}
                  type="button"
                  class={`voice-seg ${active ? 'active' : ''}`}
                  onClick={() => seekToMs(start, true)}
                >
                  <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                    {fmtOffset(start)}
                  </span>
                  <span>{seg.text}</span>
                </button>
              );
            })
          ) : (
            <div style={{ fontSize: 'var(--fs-meta)', color: 'var(--muted)' }}>
              {attachment.transcript_text}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
