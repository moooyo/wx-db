import { useEffect, useMemo, useState } from 'react';
import { fmtMonthLabel } from '../lib/api';
import { MonthBars, yearsGridCols, type MonthBarEntry } from './MonthBars';

const WEEKDAYS = ['一', '二', '三', '四', '五', '六', '日'] as const;
const two = (n: number) => String(n).padStart(2, '0');

function ymAdd(ym: string, delta: number): string {
  const y = Number(ym.slice(0, 4));
  const m = Number(ym.slice(5, 7));
  const total = y * 12 + (m - 1) + delta;
  const yy = Math.floor(total / 12);
  const mm = (((total % 12) + 12) % 12) + 1;
  return `${yy}-${two(mm)}`;
}

function fmtDayLabel(ym: string, d: number): string {
  const y = Number(ym.slice(0, 4));
  const m = Number(ym.slice(5, 7));
  return `${y}年${m}月${d}日`;
}

export interface CalendarProps {
  /** Available months with counts (`YYYY-MM`). Determines selectable years and month bar heights. */
  months: MonthBarEntry[];
  /** Currently focused month (`YYYY-MM`), used as initial month when internal state is unset. */
  month?: string | null;
  /** Returns `{ [dayOfMonth: number]: count }` for a given `YYYY-MM`, or `null` when day facets are unavailable. */
  daysOf?: (ym: string) => Record<number, number> | null;
  /** Single-day mode (Chat): currently selected day (`YYYY-MM-DD`). */
  day?: string | null;
  onDay?: (ym: string, day: number) => void;
  /** Date-range mode (Search): `from` and `to` (`YYYY-MM-DD`). */
  from?: string;
  to?: string;
  onRange?: (range: { from: string; to: string }) => void;
  /** Called whenever the displayed year changes (e.g. so Chat can load that year's day counts). */
  onYearChange?: (year: number) => void;
  /** Optional unit label for MonthBars readout (default `'条'`). */
  unit?: string;
}

/**
 * Shared year + MonthBars + 42-cell Monday-first calendar.
 * Supports single-day jump (Chat) and two-click date range selection (Search).
 * Mirrors `design/Calendar.dc.html` and `spec/00-shared.md`.
 */
export function Calendar({
  months,
  month,
  daysOf,
  day,
  onDay,
  from = '',
  to = '',
  onRange,
  onYearChange,
  unit = '条',
}: CalendarProps) {
  const isRange = Boolean(onRange);

  const byMonth = useMemo(() => {
    const map: Record<string, number> = {};
    for (const m of months) map[m.key] = m.value;
    return map;
  }, [months]);

  const years = useMemo(() => {
    const set = new Set<string>();
    for (const m of months) {
      if (/^\d{4}-\d{2}$/.test(m.key)) set.add(m.key.slice(0, 4));
    }
    const list = Array.from(set).sort();
    if (list.length === 0) {
      list.push(String(new Date().getFullYear()));
    }
    return list;
  }, [months]);

  const nowYm = useMemo(() => {
    const d = new Date();
    return `${d.getFullYear()}-${two(d.getMonth() + 1)}`;
  }, []);

  const canPickMonth = (ym: string) => (isRange ? ym in byMonth : Boolean(byMonth[ym]));

  const hasRange = Boolean(from || to);

  const defaultYm = useMemo(() => {
    if (isRange && (to || from)) return (to || from).slice(0, 7);
    if (month && /^\d{4}-\d{2}$/.test(month)) return month;
    if (isRange) {
      if (nowYm in byMonth) return nowYm;
      const pastOrNow = months
        .map((m) => m.key)
        .filter((k) => /^\d{4}-\d{2}$/.test(k) && k <= nowYm)
        .sort();
      return pastOrNow[pastOrNow.length - 1] || nowYm;
    }
    const activeMonths = months
      .filter((m) => m.value > 0)
      .map((m) => m.key)
      .sort();
    return activeMonths[activeMonths.length - 1] || nowYm;
  }, [isRange, from, to, month, months, byMonth, nowYm]);

  const [cm, setCm] = useState<string>(defaultYm);

  // Sync displayed month when caller changes target month (e.g. room switched) or clears range.
  useEffect(() => {
    setCm(defaultYm);
  }, [defaultYm, hasRange]);

  const cy = cm.slice(0, 4);
  const cyNum = Number(cy);

  useEffect(() => {
    if (onYearChange && Number.isFinite(cyNum)) {
      onYearChange(cyNum);
    }
  }, [cyNum, onYearChange]);

  const toYear = (y: string) => {
    const same = `${y}${cm.slice(4)}`;
    const candidates = months
      .map((m) => m.key)
      .filter((k) => k.slice(0, 4) === y && canPickMonth(k))
      .sort();
    const nonFuture = isRange ? candidates.filter((k) => k <= nowYm) : candidates;
    const preferred = nonFuture.length > 0 ? nonFuture : candidates;
    if (canPickMonth(same) && (!isRange || same <= nowYm || nonFuture.length === 0)) {
      setCm(same);
    } else if (preferred.length > 0) {
      setCm(preferred[preferred.length - 1]);
    } else {
      setCm(isRange && y === nowYm.slice(0, 4) ? nowYm : `${y}-12`);
    }
  };

  const handlePickDay = (ymd: string) => {
    if (!isRange) {
      onDay?.(ymd.slice(0, 7), Number(ymd.slice(8, 10)));
      return;
    }
    const next =
      !from || to
        ? { from: ymd, to: '' }
        : ymd < from
          ? { from: ymd, to: from }
          : { from, to: ymd };
    onRange?.(next);
    setCm(ymd.slice(0, 7));
  };

  const y = Number(cy);
  const mo = Number(cm.slice(5, 7));
  const dayCounts = daysOf ? daysOf(cm) : null;
  const hasDayFacets = dayCounts !== null;
  const lastDate = new Date(y, mo, 0).getDate();
  const lead = (new Date(y, mo - 1, 1).getDay() + 6) % 7;
  const prevLast = new Date(y, mo - 1, 0).getDate();

  interface DayCell {
    key: string;
    n: number;
    on: boolean;
    off: boolean;
    label: string;
    bandCls: string;
    btnCls: string;
  }

  const cells: DayCell[] = [];
  const pushCell = (ym: string, d: number, adj: boolean) => {
    const k = `${ym}-${two(d)}`;
    const isEnd = isRange ? k === from || k === to : k === day;
    const hasSpan = Boolean(isRange && from && to && from !== to);
    const count = hasDayFacets ? (dayCounts[d] ?? 0) : 0;
    const bandCls = !hasSpan
      ? 'dy'
      : k > from && k < to
        ? 'dy mid'
        : k === from
          ? 'dy head'
          : k === to
            ? 'dy tail'
            : 'dy';
    // Per HANDOFF Section 9 #3: when day facets are unavailable in Search, do not dim days with `.nil`.
    const btnCls = adj
      ? 'cd adj'
      : isEnd
        ? 'cd on'
        : isRange && hasDayFacets && !count
          ? 'cd nil'
          : 'cd';
    const countLabel = adj
      ? ''
      : hasDayFacets
        ? count
          ? `，${count} 条`
          : '，没有消息'
        : '';
    const endLabel =
      isRange && k === from ? '，开始' : isRange && k === to ? '，结束' : '';
    cells.push({
      key: `${adj ? 'adj-' : ''}${k}`,
      n: d,
      on: !adj && isEnd,
      off: adj || (!isRange && hasDayFacets && !count),
      label: `${fmtDayLabel(ym, d)}${countLabel}${endLabel}`,
      bandCls,
      btnCls,
    });
  };

  const prevYm = ymAdd(cm, -1);
  const nextYm = ymAdd(cm, 1);
  for (let d = prevLast - lead + 1; d <= prevLast; d++) pushCell(prevYm, d, true);
  for (let d = 1; d <= lastDate; d++) pushCell(cm, d, false);
  for (let d = 1; cells.length < 42; d++) pushCell(nextYm, d, true);

  const yearMonths: MonthBarEntry[] = useMemo(
    () =>
      Array.from({ length: 12 }, (_, i) => {
        const k = `${cy}-${two(i + 1)}`;
        return {
          key: k,
          value: byMonth[k] ?? 0,
          off: !canPickMonth(k),
        };
      }),
    [cy, byMonth, isRange]
  );

  return (
    <div>
      <div
        className="yrs"
        style={{ gridTemplateColumns: `repeat(${yearsGridCols(years.length)}, 1fr)` }}
      >
        {years.map((yv) => (
          <button
            key={yv}
            type="button"
            className={yv === cy ? 'on' : undefined}
            aria-pressed={yv === cy}
            onClick={() => toYear(yv)}
          >
            {yv}
          </button>
        ))}
      </div>
      <MonthBars
        months={yearMonths}
        active={cm}
        any={isRange}
        onPick={setCm}
        unit={unit}
      />
      <div className="cald" role="group" aria-label={fmtMonthLabel(cm)}>
        {WEEKDAYS.map((w) => (
          <span key={w}>{w}</span>
        ))}
        {cells.map((c) => (
          <span key={c.key} className={c.bandCls}>
            <button
              type="button"
              className={c.btnCls}
              disabled={c.off}
              aria-pressed={c.on}
              aria-label={c.label}
              onClick={() => handlePickDay(c.key.replace(/^adj-/, ''))}
            >
              {c.n}
            </button>
          </span>
        ))}
      </div>
    </div>
  );
}
