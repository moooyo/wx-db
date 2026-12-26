import type { JSX } from 'preact';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Pause, Play } from 'lucide-preact';
import { blobUrl, fmtDuration, parseJsonSafe } from '../../lib/api';
import type { VoiceTranscriptSegment } from '../../lib/ui-types';

export interface VoicePlayerProps {
  sha256: string | null | undefined;
  durationMs: number | null | undefined;
  transcriptText?: string | null;
  segmentsJson?: string | null;
  autoPlayFromMs?: number | null;
}

const BAR_COUNT = 34;

// Ensure only one VoicePlayer plays audio at a time across the app
let activeAudio: HTMLAudioElement | null = null;

function claimPlayback(el: HTMLAudioElement) {
  if (activeAudio && activeAudio !== el) {
    activeAudio.pause();
  }
  activeAudio = el;
}

function releasePlayback(el: HTMLAudioElement | null) {
  if (el && activeAudio === el) {
    activeAudio = null;
  }
}

function buildBars(seed: string): number[] {
  let h = 2166136261;
  for (let i = 0; i < seed.length; i++) {
    h ^= seed.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const bars: number[] = [];
  for (let i = 0; i < BAR_COUNT; i++) {
    h ^= h << 13;
    h ^= h >>> 17;
    h ^= h << 5;
    const norm = ((h >>> 0) % 1000) / 1000;
    const env = Math.sin(((i + 0.5) / BAR_COUNT) * Math.PI);
    bars.push(Math.round(24 + (0.28 + 0.72 * env) * norm * 72));
  }
  return bars;
}

/**
 * Compact Voice Player (.vo) with waveform scrubbing and inline clickable transcript sentences.
 */
export function VoicePlayer({
  sha256,
  durationMs,
  transcriptText,
  segmentsJson,
  autoPlayFromMs = null,
}: VoicePlayerProps) {
  const audioRef = useRef<HTMLAudioElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const playedMaskRef = useRef<HTMLDivElement>(null);
  const handleRef = useRef<HTMLDivElement>(null);
  const [playing, setPlaying] = useState(false);
  const [curSec, setCurSec] = useState(0);
  const [durSec, setDurSec] = useState((durationMs || 0) / 1000);
  const [dragging, setDragging] = useState(false);

  const segments = useMemo(
    () => parseJsonSafe<VoiceTranscriptSegment[]>(segmentsJson, []),
    [segmentsJson]
  );
  const bars = useMemo(() => buildBars(sha256 || 'voice'), [sha256]);
  const src = sha256 ? blobUrl(sha256) : '';

  const paintRatio = (r: number) => {
    const clamped = Math.max(0, Math.min(1, r));
    if (playedMaskRef.current) {
      playedMaskRef.current.style.clipPath = `inset(0 ${((1 - clamped) * 100).toFixed(2)}% 0 0)`;
    }
    if (handleRef.current && stageRef.current) {
      const px = clamped * stageRef.current.clientWidth;
      handleRef.current.style.transform = `translate3d(${px.toFixed(1)}px,0,0) translateX(-50%)`;
    }
  };

  useEffect(() => {
    if (!playing) {
      paintRatio(durSec > 0 ? curSec / durSec : 0);
      return;
    }
    let raf = 0;
    const tick = () => {
      const a = audioRef.current;
      if (a) {
        const d = a.duration && isFinite(a.duration) ? a.duration : durSec;
        if (d > 0) paintRatio(a.currentTime / d);
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [playing, curSec, durSec]);

  useEffect(() => {
    return () => {
      const a = audioRef.current;
      if (a) {
        a.pause();
        releasePlayback(a);
      }
    };
  }, []);

  useEffect(() => {
    if (autoPlayFromMs != null && audioRef.current && src) {
      claimPlayback(audioRef.current);
      audioRef.current.currentTime = autoPlayFromMs / 1000;
      void audioRef.current.play().catch(() => {});
    }
  }, [autoPlayFromMs, src]);

  const togglePlay = () => {
    const a = audioRef.current;
    if (!a || !src) return;
    if (a.paused) {
      claimPlayback(a);
      void a.play().catch(() => {});
    } else {
      a.pause();
    }
  };

  const seekClientX = (clientX: number) => {
    const stage = stageRef.current;
    const a = audioRef.current;
    if (!stage) return;
    const r = stage.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - r.left) / Math.max(1, r.width)));
    const d = a && a.duration && isFinite(a.duration) ? a.duration : durSec;
    paintRatio(ratio);
    if (d > 0) {
      const sec = ratio * d;
      setCurSec(sec);
      if (a) a.currentTime = sec;
    }
  };

  const playFromMs = (ms: number) => {
    const a = audioRef.current;
    if (!a || !src) return;
    claimPlayback(a);
    a.currentTime = Math.max(0, ms / 1000);
    setCurSec(a.currentTime);
    void a.play().catch(() => {});
  };

  const handleStageDown = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    setDragging(true);
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // ignore
    }
    seekClientX(e.clientX);
  };

  const handleStageMove = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (dragging) seekClientX(e.clientX);
  };

  const handleStageUp = () => {
    setDragging(false);
  };

  const curMs = curSec * 1000;

  return (
    <div class="vo">
      {src && (
        <audio
          ref={audioRef}
          src={src}
          preload="metadata"
          onPlay={(e) => {
            claimPlayback(e.currentTarget);
            setPlaying(true);
          }}
          onPause={(e) => {
            releasePlayback(e.currentTarget);
            setPlaying(false);
          }}
          onEnded={(e) => {
            releasePlayback(e.currentTarget);
            setPlaying(false);
            setCurSec(0);
            paintRatio(0);
          }}
          onTimeUpdate={(e) => {
            if (!dragging) setCurSec(e.currentTarget.currentTime);
          }}
          onLoadedMetadata={(e) => {
            const d = e.currentTarget.duration;
            if (d && isFinite(d)) setDurSec(d);
          }}
        />
      )}

      <div class="row" style={{ gap: '10px' }}>
        <button
          type="button"
          class="vo-b"
          aria-label={playing ? '暂停语音' : '播放语音'}
          disabled={!src}
          onClick={togglePlay}
        >
          {playing ? (
            <Pause size={14} fill="currentColor" strokeWidth={1.5} />
          ) : (
            <Play size={14} fill="currentColor" strokeWidth={1.5} style={{ marginLeft: '1px' }} />
          )}
        </button>

        <div
          ref={stageRef}
          class="vg-stage"
          role="slider"
          aria-label="语音进度"
          aria-valuemin={0}
          aria-valuemax={Math.round(durSec)}
          aria-valuenow={Math.round(curSec)}
          onPointerDown={handleStageDown}
          onPointerMove={handleStageMove}
          onPointerUp={handleStageUp}
          onPointerCancel={handleStageUp}
        >
          <div class="vg-bars vg-bars-base">
            {bars.map((h, i) => (
              <span key={i} class="vg-bar" style={{ height: `${h}%` }} />
            ))}
          </div>
          <div ref={playedMaskRef} class="vg-bars vg-bars-played">
            {bars.map((h, i) => (
              <span key={i} class="vg-bar played" style={{ height: `${h}%` }} />
            ))}
          </div>
          <div
            ref={handleRef}
            class="vg-handle"
            style={{ opacity: playing || curSec > 0 || dragging ? 1 : 0 }}
          >
            <span class="vg-needle" />
          </div>
        </div>

        <span class="micro mono" style={{ flexShrink: 0 }}>
          {fmtDuration(playing || curSec > 0 ? curSec * 1000 : (durationMs ?? durSec * 1000))}
        </span>
      </div>

      {segments.length > 0 ? (
        <p class="vo-tr">
          {segments.map((seg, i) => {
            const start = seg.start_ms ?? 0;
            const end = seg.end_ms ?? (segments[i + 1]?.start_ms ?? (durSec * 1000 || Infinity));
            const isActive = (playing || curSec > 0) && curMs >= start && curMs < end;
            return (
              <button
                key={i}
                type="button"
                class={`vo-seg${isActive ? ' p' : ''}`}
                onClick={() => playFromMs(start)}
              >
                {seg.text}
                {i < segments.length - 1 ? ' ' : ''}
              </button>
            );
          })}
        </p>
      ) : transcriptText ? (
        <p class="vo-tr">{transcriptText}</p>
      ) : null}
    </div>
  );
}
