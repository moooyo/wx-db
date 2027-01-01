import { useEffect, useMemo, useRef, useState, type KeyboardEvent, type PointerEvent } from 'react';
import { Button } from '../glass/ui';
import { blobUrl, fmtDuration, parseJsonSafe } from '../lib/api';
import type { VoiceTranscriptSegment } from '../lib/ui-types';

export interface VoicePlayerProps {
  sha256: string | null | undefined;
  durationMs: number | null | undefined;
  transcriptText?: string | null;
  segmentsJson?: string | null;
}

const BAR_COUNT = 34;

let activeAudio: HTMLAudioElement | null = null;

function claimPlayback(el: HTMLAudioElement) {
  if (activeAudio && activeAudio !== el) activeAudio.pause();
  activeAudio = el;
}

function releasePlayback(el: HTMLAudioElement | null) {
  if (el && activeAudio === el) activeAudio = null;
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
 * Voice message card (`.rm.vo`) with real HTMLAudioElement playback, waveform scrubbing,
 * and synced clickable transcript sentences matching `design/Main.dc.html`.
 */
export function VoicePlayer({
  sha256,
  durationMs,
  transcriptText,
  segmentsJson,
}: VoicePlayerProps) {
  const audioRef = useRef<HTMLAudioElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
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

  useEffect(() => {
    if (!playing) return;
    let raf = 0;
    const tick = () => {
      const a = audioRef.current;
      if (a && !dragging) setCurSec(a.currentTime);
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [playing, dragging]);

  useEffect(() => {
    return () => {
      const a = audioRef.current;
      if (a) {
        a.pause();
        releasePlayback(a);
      }
    };
  }, []);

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

  const getEffectiveDuration = () => {
    const a = audioRef.current;
    return a && a.duration && Number.isFinite(a.duration) ? a.duration : durSec;
  };

  const seekToSec = (nextSec: number) => {
    const a = audioRef.current;
    const d = getEffectiveDuration();
    if (d <= 0) return;
    const clamped = Math.max(0, Math.min(d, nextSec));
    setCurSec(clamped);
    if (a) a.currentTime = clamped;
  };

  const seekClientX = (clientX: number) => {
    const stage = stageRef.current;
    if (!stage) return;
    const r = stage.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - r.left) / Math.max(1, r.width)));
    const d = getEffectiveDuration();
    if (d > 0) {
      seekToSec(ratio * d);
    }
  };

  const onStageKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (!src) return;
    if (e.key === 'ArrowLeft') {
      e.preventDefault();
      seekToSec(curSec - 5);
    } else if (e.key === 'ArrowRight') {
      e.preventDefault();
      seekToSec(curSec + 5);
    } else if (e.key === 'Home') {
      e.preventDefault();
      seekToSec(0);
    } else if (e.key === 'End') {
      e.preventDefault();
      seekToSec(getEffectiveDuration());
    } else if (e.key === ' ' || e.key === 'Enter') {
      e.preventDefault();
      togglePlay();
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

  const onDown = (e: PointerEvent<HTMLDivElement>) => {
    if (!src) return;
    setDragging(true);
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // ignore
    }
    seekClientX(e.clientX);
  };

  const onMove = (e: PointerEvent<HTMLDivElement>) => {
    if (dragging) seekClientX(e.clientX);
  };

  const onUp = () => setDragging(false);

  const ratio = durSec > 0 ? Math.max(0, Math.min(1, curSec / durSec)) : 0;
  const isActive = playing || curSec > 0 || dragging;
  const curMs = curSec * 1000;

  return (
    <div className="rm vo">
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
          }}
          onTimeUpdate={(e) => {
            if (!dragging) setCurSec(e.currentTarget.currentTime);
          }}
          onLoadedMetadata={(e) => {
            const d = e.currentTarget.duration;
            if (d && Number.isFinite(d)) setDurSec(d);
          }}
        />
      )}

      <div className="row">
        <Button
          size="sm"
          icon={playing ? 'pause' : 'play'}
          label={playing ? '暂停' : '播放'}
          onPress={togglePlay}
        />
        <div
          ref={stageRef}
          className="vg-stage"
          role="slider"
          aria-label="语音进度"
          aria-valuemin={0}
          aria-valuemax={Math.round(durSec)}
          aria-valuenow={Math.round(curSec)}
          tabIndex={src ? 0 : undefined}
          onKeyDown={onStageKeyDown}
          onPointerDown={onDown}
          onPointerMove={onMove}
          onPointerUp={onUp}
          onPointerCancel={onUp}
        >
          <div className="vg-bars">
            {bars.map((h, i) => (
              <span
                key={i}
                className={`vg-bar${isActive && (i + 0.5) / BAR_COUNT < ratio ? ' played' : ''}`}
                style={{ height: `${h}%` }}
              />
            ))}
          </div>
          {isActive && (
            <span className="vg-needle" style={{ left: `${(ratio * 100).toFixed(2)}%` }} />
          )}
        </div>
        <span className="mono micro">
          {fmtDuration(isActive ? curSec * 1000 : (durationMs ?? durSec * 1000))}
        </span>
      </div>

      {segments.length > 0 ? (
        <p className="vo-tr">
          {segments.map((seg, i) => {
            const start = seg.start_ms ?? 0;
            const end = seg.end_ms ?? (segments[i + 1]?.start_ms ?? (durSec * 1000 || Infinity));
            const activeSeg = isActive && curMs >= start && curMs < end;
            return (
              <button
                key={i}
                type="button"
                className={activeSeg ? 'p' : undefined}
                onClick={() => playFromMs(start)}
              >
                {seg.text}
                {i < segments.length - 1 ? ' ' : ''}
              </button>
            );
          })}
        </p>
      ) : transcriptText ? (
        <p className="vo-tr">{transcriptText}</p>
      ) : null}
    </div>
  );
}
