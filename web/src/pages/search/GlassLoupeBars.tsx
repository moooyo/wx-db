import { useEffect, useRef, useState } from 'preact/hooks';
import { prefersReducedMotion } from '../../lib/api';

export interface LoupeMonthDatum {
  ym: string;
  label: string;
  count: number;
}

export function GlassLoupeBars({
  months = [],
  activeMonth = '',
  onSelectMonth,
}: {
  months?: LoupeMonthDatum[];
  activeMonth?: string;
  onSelectMonth: (ym: string) => void;
}) {
  const stageRef = useRef<HTMLDivElement>(null);
  const loupeRef = useRef<HTMLDivElement>(null);
  const barRefs = useRef<Array<HTMLSpanElement | null>>([]);
  const rectRef = useRef<DOMRect | null>(null);
  const [loupeVisible, setLoupeVisible] = useState(false);
  const [hoverIdx, setHoverIdx] = useState(-1);
  const targetXRef = useRef(0.5);
  const curXRef = useRef(0.5);
  const velXRef = useRef(0);
  const activeRef = useRef(false);
  const dragRef = useRef({ down: false, startX: 0, moved: false });
  const rafRef = useRef<number | null>(null);

  const maxCount = Math.max(1, ...months.map((m) => m.count || 0));

  useEffect(() => {
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
    };
  }, []);

  const paintBars = (normOrNull: number | null) => {
    const n = months.length;
    for (let i = 0; i < n; i++) {
      const bar = barRefs.current[i];
      if (!bar) continue;
      const cnt = months[i]?.count || 0;
      if (normOrNull == null) {
        bar.style.transform = 'scale(1, 1)';
        bar.style.opacity = cnt === 0 ? '0.45' : '0.72';
      } else {
        const centerNorm = (i + 0.5) / n;
        const dist = Math.abs(centerNorm - normOrNull);
        const mag = Math.exp(-(dist * dist) / (2 * 0.085 * 0.085));
        const scaleY = 1 + mag * (cnt > 0 ? 0.34 : 0.15);
        const scaleX = 1 + mag * 0.16;
        bar.style.transform = `scale(${scaleX.toFixed(3)}, ${scaleY.toFixed(3)})`;
        bar.style.opacity = cnt === 0 ? '0.45' : (0.68 + mag * 0.32).toFixed(3);
      }
    }
  };

  const driveSpring = () => {
    if (rafRef.current) return;
    let last = performance.now();
    const k = 280;
    const c = 22;

    const tick = (now: number) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - last) / 1000));
      last = now;
      if (prefersReducedMotion()) {
        curXRef.current = targetXRef.current;
        velXRef.current = 0;
      } else {
        const dx = targetXRef.current - curXRef.current;
        velXRef.current += (dx * k - velXRef.current * c) * dt;
        curXRef.current += velXRef.current * dt;
      }

      const norm = Math.max(0, Math.min(1, curXRef.current));
      paintBars(activeRef.current ? norm : null);
      if (loupeRef.current && stageRef.current) {
        const w = rectRef.current?.width || stageRef.current.clientWidth;
        const px = norm * w;
        const stretch = 1 + Math.min(0.14, Math.abs(velXRef.current) * 0.045);
        loupeRef.current.style.transform = `translate3d(${px.toFixed(1)}px, 0, 0) translateX(-50%) scaleX(${stretch.toFixed(3)})`;
      }

      if (
        !activeRef.current ||
        (Math.abs(targetXRef.current - curXRef.current) < 0.0008 &&
          Math.abs(velXRef.current) < 0.01)
      ) {
        curXRef.current = targetXRef.current;
        velXRef.current = 0;
        rafRef.current = null;
        return;
      }
      rafRef.current = requestAnimationFrame(tick);
    };
    rafRef.current = requestAnimationFrame(tick);
  };

  const updatePointer = (clientX: number): number => {
    const el = stageRef.current;
    if (!el || months.length === 0) return -1;
    const rect = rectRef.current || el.getBoundingClientRect();
    rectRef.current = rect;
    const norm = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    const idx = Math.min(months.length - 1, Math.max(0, Math.floor(norm * months.length)));
    if (!activeRef.current) {
      curXRef.current = norm;
      velXRef.current = 0;
      setLoupeVisible(true);
    }
    activeRef.current = true;
    targetXRef.current = norm;
    setHoverIdx((prev) => (prev === idx ? prev : idx));
    driveSpring();
    return idx;
  };

  const resetLoupe = () => {
    activeRef.current = false;
    rectRef.current = null;
    setLoupeVisible(false);
    setHoverIdx(-1);
    paintBars(null);
  };

  const focusedItem = hoverIdx >= 0 ? months[hoverIdx] : null;

  return (
    <div
      ref={stageRef}
      class={`glb-stage ${loupeVisible ? 'loupe-on' : ''}`}
      onPointerEnter={(e) => {
        rectRef.current = e.currentTarget.getBoundingClientRect();
        updatePointer(e.clientX);
      }}
      onPointerMove={(e) => {
        if (dragRef.current.down && Math.abs(e.clientX - dragRef.current.startX) > 6) {
          dragRef.current.moved = true;
        }
        updatePointer(e.clientX);
      }}
      onPointerLeave={() => {
        if (dragRef.current.down) return;
        resetLoupe();
      }}
      onPointerDown={(e) => {
        if (e.button !== 0) return;
        e.currentTarget.setPointerCapture?.(e.pointerId);
        rectRef.current = e.currentTarget.getBoundingClientRect();
        dragRef.current = { down: true, startX: e.clientX, moved: false };
        updatePointer(e.clientX);
      }}
      onPointerUp={(e) => {
        const dg = dragRef.current;
        if (!dg.down) return;
        dg.down = false;
        e.currentTarget.releasePointerCapture?.(e.pointerId);
        const idx = updatePointer(e.clientX);
        const m = months[idx];
        if (!dg.moved && m && m.count > 0) {
          onSelectMonth(activeMonth === m.ym ? '' : m.ym);
        }
      }}
      onPointerCancel={() => {
        dragRef.current.down = false;
        resetLoupe();
      }}
    >
      <div
        ref={loupeRef}
        class={`glb-loupe ${loupeVisible ? 'visible' : ''}`}
        aria-hidden="true"
      >
        {focusedItem && (
          <div class="glb-readout mono">
            <span>{focusedItem.ym}</span>
            <span class="glb-readout-cnt">{focusedItem.count} 条</span>
          </div>
        )}
        <div class="glb-lens" />
      </div>

      <div class="glb-bars">
        {months.map((m, idx) => {
          const baseH = m.count > 0 ? Math.max(10, Math.round((m.count / maxCount) * 64)) : 3;
          const active = activeMonth === m.ym;
          const isHot = idx === hoverIdx;

          return (
            <button
              key={m.ym}
              type="button"
              class={`glb-col ${active ? 'active' : ''} ${isHot ? 'hot' : ''} ${m.count === 0 ? 'zero' : ''}`}
              disabled={m.count === 0}
              aria-label={`${m.ym}，${m.count} 条消息`}
              aria-pressed={active}
              onClick={(e) => {
                if (e.detail === 0 && m.count > 0) {
                  onSelectMonth(active ? '' : m.ym);
                }
              }}
            >
              <span
                ref={(el) => {
                  barRefs.current[idx] = el;
                }}
                class="glb-bar"
                style={{
                  height: `${baseH}px`,
                  opacity: m.count === 0 ? 0.45 : 0.72,
                }}
              />
              <span class="glb-label mono">{m.label}</span>
            </button>
          );
        })}
      </div>
    </div>
  );
}
