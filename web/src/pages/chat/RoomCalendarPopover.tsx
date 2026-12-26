import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { apiJson, fmtMonthLabel, getLocalTzOffsetMins, qs } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type { RoomCalendarResponse } from '../../lib/ui-types';
import { MonthBars, buildYearMonths, yearsGridCols } from '../../components/MonthBars';

interface ScopedCalendarResponse {
  year: number;
  data: RoomCalendarResponse;
}

export interface RoomCalendarPopoverProps {
  roomId: string;
  activeYm: string; // "YYYY-MM"
  activeDay: string | null; // "YYYY-MM-DD"
  onPickDay: (ymd: string) => void;
  onClose: () => void;
}

const WEEKDAY_HEADERS = ['一', '二', '三', '四', '五', '六', '日'];

/**
 * Floating Calendar Popover directly under `.tbar` (284px wide, fixed 6-row day grid).
 * Uses `GET /api/rooms/{room_id}/calendar?year=&tz=` grouped in local timezone.
 */
export function RoomCalendarPopover({
  roomId,
  activeYm,
  activeDay,
  onPickDay,
  onClose,
}: RoomCalendarPopoverProps) {
  const tz = useMemo(() => getLocalTzOffsetMins(), []);
  const initYear = Number(activeYm.slice(0, 4)) || new Date().getFullYear();
  const [selectedYear, setSelectedYear] = useState(initYear);
  const [selectedYm, setSelectedYm] = useState(activeYm);
  const desiredMonthRef = useRef<string>(activeYm.slice(5, 7) || '01');
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  // Save & restore trigger focus on mount/unmount and dismiss on Escape
  useEffect(() => {
    const prevFocus = document.activeElement as HTMLElement | null;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        onCloseRef.current();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && prevFocus.isConnected && typeof prevFocus.focus === 'function') {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, []);

  const calUrl = `/api/rooms/${encodeURIComponent(roomId)}/calendar${qs({
    year: selectedYear,
    tz,
  })}`;

  const { data: scoped } = useQuery<ScopedCalendarResponse>(
    calUrl,
    async (signal) => ({
      year: selectedYear,
      data: await apiJson<RoomCalendarResponse>(calUrl, { signal }),
    }),
    { staleTimeMs: 60_000, keepPreviousData: true }
  );

  const data = scoped?.data;
  const isCurrentYearData = scoped?.year === selectedYear;

  const years = useMemo(() => {
    const ys = data?.years?.length ? data.years : [selectedYear];
    return ys;
  }, [data?.years, selectedYear]);

  // If the initially opened year has no messages, snap to latest available year once loaded
  useEffect(() => {
    if (!data?.years?.length) return;
    if (!data.years.includes(selectedYear)) {
      const latestY = data.years[data.years.length - 1];
      setSelectedYear(latestY);
    }
  }, [data?.years, selectedYear]);

  // Reconcile selectedYm once the selected year's own month counts arrive
  useEffect(() => {
    if (!isCurrentYearData || !data) return;
    const monthsMap = data.months || {};
    const prefix = `${selectedYear}-`;
    if (selectedYm.startsWith(prefix) && (monthsMap[selectedYm] || 0) > 0) {
      return;
    }
    const targetMonth = desiredMonthRef.current || selectedYm.slice(5, 7) || '01';
    const sameMonthKey = `${selectedYear}-${targetMonth}`;
    if ((monthsMap[sameMonthKey] || 0) > 0) {
      setSelectedYm(sameMonthKey);
      return;
    }
    const avail = Object.keys(monthsMap)
      .filter((k) => k.startsWith(prefix) && (monthsMap[k] || 0) > 0)
      .sort();
    setSelectedYm(avail[avail.length - 1] || `${selectedYear}-01`);
  }, [isCurrentYearData, data, selectedYear, selectedYm]);

  const yearMonths = useMemo(
    () => buildYearMonths(selectedYear, isCurrentYearData ? data?.months || {} : {}),
    [selectedYear, isCurrentYearData, data?.months]
  );

  const handlePickYear = (y: number) => {
    desiredMonthRef.current = selectedYm.slice(5, 7) || '01';
    setSelectedYear(y);
  };

  // Build fixed 42-cell (6-row) calendar grid starting Monday
  const cells = useMemo(() => {
    const y = Number(selectedYm.slice(0, 4)) || selectedYear;
    const m = Number(selectedYm.slice(5, 7)) || 1;
    const firstWeekday = (new Date(y, m - 1, 1).getDay() + 6) % 7; // Mon=0..Sun=6
    const daysInMonth = new Date(y, m, 0).getDate();
    const prevDays = new Date(y, m - 1, 0).getDate();
    const dayCounts = data?.days || {};
    const out: Array<{
      key: string;
      day: number;
      adj: boolean;
      count: number;
      isActive: boolean;
      label: string;
    }> = [];

    for (let i = firstWeekday - 1; i >= 0; i--) {
      const d = prevDays - i;
      out.push({
        key: `prev-${d}`,
        day: d,
        adj: true,
        count: 0,
        isActive: false,
        label: '',
      });
    }
    for (let d = 1; d <= daysInMonth; d++) {
      const ymd = `${y}-${String(m).padStart(2, '0')}-${String(d).padStart(2, '0')}`;
      const cnt = dayCounts[ymd] || 0;
      out.push({
        key: ymd,
        day: d,
        adj: false,
        count: cnt,
        isActive: activeDay === ymd,
        label: `${y}年${m}月${d}日${cnt > 0 ? `，${cnt} 条消息` : '，没有消息'}`,
      });
    }
    let nextD = 1;
    while (out.length < 42) {
      out.push({
        key: `next-${nextD}`,
        day: nextD,
        adj: true,
        count: 0,
        isActive: false,
        label: '',
      });
      nextD++;
    }
    return out;
  }, [selectedYm, selectedYear, data?.days, activeDay]);

  return (
    <>
      <div class="veil" style={{ zIndex: 40 }} onClick={onClose} />
      <div class="popover pop-in calp" role="dialog" aria-label="跳转到日期">
        <div
          class="yrs"
          style={{ gridTemplateColumns: `repeat(${yearsGridCols(years.length)}, 1fr)` }}
        >
          {years.map((y) => (
            <button
              key={y}
              type="button"
              class={`chip yr1 ${y === selectedYear ? 'active' : ''}`}
              onClick={() => handlePickYear(y)}
            >
              {y}
            </button>
          ))}
        </div>

        <MonthBars
          months={yearMonths}
          active={selectedYm}
          onPick={(ym) => {
            desiredMonthRef.current = ym.slice(5, 7) || '01';
            setSelectedYm(ym);
          }}
          unit="条"
        />

        <div class="cald" role="group" aria-label={fmtMonthLabel(selectedYm)}>
          {WEEKDAY_HEADERS.map((w) => (
            <span key={w}>{w}</span>
          ))}
          {cells.map((c) => (
            <button
              key={c.key}
              type="button"
              class={`cd ${c.adj ? 'adj' : ''} ${c.isActive ? 'on' : ''}`}
              disabled={c.adj || c.count <= 0}
              aria-label={c.label || undefined}
              onClick={() => {
                if (!c.adj && c.count > 0) {
                  onPickDay(c.key);
                  onClose();
                }
              }}
            >
              {c.day}
            </button>
          ))}
        </div>
      </div>
    </>
  );
}
