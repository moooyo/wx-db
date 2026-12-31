import { useEffect, useLayoutEffect, useRef, useState, type PointerEvent } from 'react';
import { fmtMonthLabel, prefersReducedMotion } from '../lib/api';

export interface MonthBarEntry {
  key: string; // "YYYY-MM"
  value: number;
  off?: boolean;
}

export interface MonthBarsProps {
  months: MonthBarEntry[];
  active: string | null;
  onPick: (ym: string) => void;
  unit?: string;
  formatValue?: (val: number) => string;
  /** When true, zero-count months remain clickable unless `m.off` is explicitly set. */
  any?: boolean;
}

/** Build 12 months (`01`..`12`) for a specific year from a `YYYY-MM -> number` map. */
export function buildYearMonths(year: number, counts: Record<string, number> = {}): MonthBarEntry[] {
  const out: MonthBarEntry[] = [];
  for (let m = 1; m <= 12; m++) {
    const key = `${year}-${String(m).padStart(2, '0')}`;
    out.push({ key, value: counts[key] ?? 0 });
  }
  return out;
}

/** Build a trailing 12-month window ending at `endYm` (or latest key in `counts`, or current month). */
export function buildRecent12Months(
  counts: Record<string, number> = {},
  endYm?: string | null
): MonthBarEntry[] {
  let y: number;
  let m: number;
  const anchor =
    endYm ||
    Object.keys(counts)
      .filter((k) => /^\d{4}-\d{2}$/.test(k))
      .sort()
      .pop();
  if (anchor && /^(\d{4})-(\d{2})$/.test(anchor)) {
    y = Number(anchor.slice(0, 4));
    m = Number(anchor.slice(5, 7));
  } else {
    const now = new Date();
    y = now.getFullYear();
    m = now.getMonth() + 1;
  }
  const out: MonthBarEntry[] = [];
  for (let i = 11; i >= 0; i--) {
    const total = y * 12 + (m - 1) - i;
    const yy = Math.floor(total / 12);
    const mm = (((total % 12) + 12) % 12) + 1;
    const key = `${yy}-${String(mm).padStart(2, '0')}`;
    out.push({ key, value: counts[key] ?? 0 });
  }
  return out;
}

/** Build a dynamic 12..maxMonths month window ending at `endYm` covering `earliestYm` (for Search). */
export function buildMonthRange(
  counts: Record<string, number> = {},
  earliestYm?: string | null,
  endYm?: string | null,
  maxMonths = 24
): MonthBarEntry[] {
  const parseYm = (s: string | null | undefined): number | null => {
    const m = /^(\d{4})-(\d{2})$/.exec(s || '');
    return m ? Number(m[1]) * 12 + (Number(m[2]) - 1) : null;
  };
  const now = new Date();
  const nowTotal = now.getFullYear() * 12 + now.getMonth();
  const endTotal = parseYm(endYm) ?? nowTotal;
  const startCand = parseYm(earliestYm);
  const cap = Math.max(12, maxMonths);
  const span =
    startCand != null && startCand <= endTotal
      ? Math.max(12, Math.min(cap, endTotal - startCand + 1))
      : 12;
  const out: MonthBarEntry[] = [];
  for (let i = span - 1; i >= 0; i--) {
    const total = endTotal - i;
    const yy = Math.floor(total / 12);
    const mm = (((total % 12) + 12) % 12) + 1;
    const key = `${yy}-${String(mm).padStart(2, '0')}`;
    out.push({ key, value: counts[key] ?? 0 });
  }
  return out;
}

/** Column count for year grids: <=6 or >12 -> 6 columns, 7..12 -> ceil(n/2) per row. */
export function yearsGridCols(count: number): number {
  if (count <= 6 || count > 12) return 6;
  return Math.ceil(count / 2);
}

/**
 * Shared MonthBars histogram (Chat calendar, Search, Moments, Ledger).
 * Mirrors `design/MonthBars.dc.html` and `spec/00-shared.md`.
 */
export function MonthBars({
  months,
  active,
  onPick,
  unit = '条',
  formatValue,
  any = false,
}: MonthBarsProps) {
  const stageRef = useRef<HTMLDivElement>(null);
  const barsRef = useRef<HTMLDivElement>(null);
  const pillRef = useRef<HTMLSpanElement>(null);
  const tipRef = useRef<HTMLDivElement>(null);
  const [hoverIdx, setHoverIdx] = useState(-1);
  const lastReadoutRef = useRef<{ m: string; n: string }>({ m: '', n: '' });

  const physRef = useRef({ x: 0, v: 0, t: 0, w: 0, tw: 0, sw: 0 });
  const seenRef = useRef(false);
  const runRef = useRef(false);
  const rafRef = useRef<number | null>(null);

  const fmt = formatValue || ((n: number) => `${n.toLocaleString('en-US')} ${unit}`);
  const hovered =
    hoverIdx >= 0 && months[hoverIdx] && months[hoverIdx].value > 0 ? months[hoverIdx] : null;
  if (hovered) {
    lastReadoutRef.current = { m: fmtMonthLabel(hovered.key), n: fmt(hovered.value) };
  }

  const paint = () => {
    const pill = pillRef.current;
    const tip = tipRef.current;
    if (!pill || !tip) return;
    const p = physRef.current;
    const clampedX = Math.max(0, Math.min(p.sw - p.tw, p.x - p.tw / 2));
    pill.style.transform = `translate3d(${(p.x - p.w / 2).toFixed(2)}px,0,0)`;
    tip.style.transform = `translate3d(${clampedX.toFixed(2)}px,0,0)`;
  };

  const drive = () => {
    if (runRef.current) return;
    runRef.current = true;
    let last = performance.now();
    const p = physRef.current;
    const step = (now: number) => {
      const dt = Math.min(0.024, Math.max(0.001, (now - last) / 1000));
      last = now;
      if (!pillRef.current || !tipRef.current) {
        runRef.current = false;
        return;
      }
      p.v += ((p.t - p.x) * 620 - p.v * 46) * dt;
      p.x += p.v * dt;
      if (Math.abs(p.t - p.x) < 0.2 && Math.abs(p.v) < 3) {
        p.x = p.t;
        p.v = 0;
        paint();
        runRef.current = false;
        rafRef.current = null;
        return;
      }
      paint();
      rafRef.current = requestAnimationFrame(step);
    };
    rafRef.current = requestAnimationFrame(step);
  };

  useLayoutEffect(() => {
    if (hoverIdx < 0 || !hovered) {
      seenRef.current = false;
      return;
    }
    const stage = stageRef.current;
    const bars = barsRef.current;
    const pill = pillRef.current;
    const tip = tipRef.current;
    if (!stage || !bars || !pill || !tip) return;
    const cols = bars.querySelectorAll<HTMLButtonElement>('.glb-col');
    const col = cols[hoverIdx];
    if (!col) return;

    const r = stage.getBoundingClientRect();
    const b = col.getBoundingClientRect();
    const scale = stage.offsetWidth / (r.width || 1);
    const p = physRef.current;
    p.t = (b.left + b.width / 2 - r.left) * scale;
    p.w = Math.min(40, b.width * scale + 5);
    p.tw = tip.offsetWidth;
    p.sw = stage.offsetWidth;
    pill.style.width = `${p.w}px`;

    if (!seenRef.current || prefersReducedMotion()) {
      seenRef.current = true;
      p.x = p.t;
      p.v = 0;
      paint();
      return;
    }
    drive();
  }, [hoverIdx, hovered?.key, hovered?.value, months.length]);

  useEffect(() => {
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
      runRef.current = false;
    };
  }, []);

  const maxVal = Math.max(1, ...months.map((m) => m.value));
  const n = months.length;

  const handleMove = (e: PointerEvent<HTMLDivElement>) => {
    const bars = barsRef.current;
    if (!bars || n === 0) return;
    const cols = bars.querySelectorAll<HTMLButtonElement>('.glb-col');
    if (cols.length < 2) {
      setHoverIdx(months[0]?.value ? 0 : -1);
      return;
    }
    const first = cols[0].getBoundingClientRect();
    const last = cols[cols.length - 1].getBoundingClientRect();
    const stride = (last.left - first.left) / (cols.length - 1);
    if (stride <= 0) return;
    const idx = Math.max(
      0,
      Math.min(
        cols.length - 1,
        Math.floor((e.clientX - first.left + (stride - first.width) / 2) / stride)
      )
    );
    const next = months[idx]?.value > 0 ? idx : -1;
    setHoverIdx((prev) => (prev === next ? prev : next));
  };

  const handleLeave = () => {
    setHoverIdx(-1);
  };

  return (
    <div ref={stageRef} className="glb-stage">
      <span ref={pillRef} className={`glb-pill${hovered ? ' show' : ''}`} aria-hidden="true" />
      <div
        ref={barsRef}
        className="glb-bars"
        style={{ gridTemplateColumns: `repeat(${Math.max(1, n)}, minmax(0, 1fr))` }}
        onPointerMove={handleMove}
        onPointerLeave={handleLeave}
      >
        {months.map((m, i) => {
          const isZero = m.value <= 0;
          const isDisabled = any ? Boolean(m.off) : isZero;
          const isActive = active === m.key;
          const isHot = Boolean(hovered) && hoverIdx === i;
          const barH = isZero ? 3 : Math.max(8, Math.round((m.value / maxVal) * 42));
          const monthNum = String(Number(m.key.slice(5)));
          return (
            <button
              key={m.key}
              type="button"
              className={`glb-col${isActive ? ' active' : ''}${isHot ? ' hot' : ''}`}
              disabled={isDisabled}
              aria-label={`${fmtMonthLabel(m.key)}，${fmt(m.value)}`}
              aria-pressed={isActive}
              onClick={() => onPick(m.key)}
              onFocus={(e) => {
                if (e.currentTarget.matches(':focus-visible') && !isZero) setHoverIdx(i);
              }}
              onBlur={handleLeave}
            >
              <span className="glb-bar" style={{ height: `${barH}px` }} />
              <span className="glb-label">{monthNum}</span>
            </button>
          );
        })}
      </div>
      <div ref={tipRef} className={`glb-readout${hovered ? ' show' : ''}`} aria-hidden="true">
        <span>{lastReadoutRef.current.m}</span>
        <b>{lastReadoutRef.current.n}</b>
      </div>
    </div>
  );
}
