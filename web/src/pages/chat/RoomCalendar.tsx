import { useCallback, useEffect, useMemo, useState } from 'react';
import { apiJson, getLocalTzOffsetMins, qs } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type { RoomCalendarResponse } from '../../lib/ui-types';
import { Calendar } from '../../components/Calendar';
import type { MonthBarEntry } from '../../components/MonthBars';

export interface RoomCalendarProps {
  roomId: string;
  activeYm: string;
  activeDay: string | null;
  onPickDay: (ym: string, day: number) => void;
}

const two = (n: number) => String(n).padStart(2, '0');

/**
 * Room calendar wrapper inside the Chat Toolbar glass popover.
 * Fetches `/api/rooms/{id}/calendar?tz=&year=` as the user switches years.
 */
export function RoomCalendar({ roomId, activeYm, activeDay, onPickDay }: RoomCalendarProps) {
  const tz = useMemo(() => getLocalTzOffsetMins(), []);
  const initYear = Number(activeYm.slice(0, 4)) || new Date().getFullYear();
  const [year, setYear] = useState(initYear);
  const [monthsMap, setMonthsMap] = useState<Record<string, number>>({});
  const [daysMap, setDaysMap] = useState<Record<string, number>>({});
  const [yearsList, setYearsList] = useState<number[]>([initYear]);

  // Reset cached maps when switching rooms
  useEffect(() => {
    setMonthsMap({});
    setDaysMap({});
    setYear(Number(activeYm.slice(0, 4)) || new Date().getFullYear());
  }, [roomId]);

  const url = `/api/rooms/${encodeURIComponent(roomId)}/calendar${qs({ year, tz })}`;
  const { data } = useQuery<RoomCalendarResponse>(
    url,
    (signal) => apiJson<RoomCalendarResponse>(url, { signal }),
    { staleTimeMs: 60_000, keepPreviousData: true }
  );

  useEffect(() => {
    if (!data) return;
    if (data.years?.length) setYearsList(data.years);
    if (data.months) {
      setMonthsMap((prev) => ({ ...prev, ...data.months }));
    }
    if (data.days) {
      setDaysMap((prev) => ({ ...prev, ...data.days }));
    }
  }, [data]);

  const months: MonthBarEntry[] = useMemo(() => {
    const out: MonthBarEntry[] = [];
    const seen = new Set<string>();
    for (const y of yearsList) {
      for (let m = 1; m <= 12; m++) {
        const key = `${y}-${two(m)}`;
        seen.add(key);
        out.push({ key, value: monthsMap[key] ?? 0 });
      }
    }
    for (const [key, val] of Object.entries(monthsMap)) {
      if (!seen.has(key) && /^\d{4}-\d{2}$/.test(key)) {
        out.push({ key, value: val });
      }
    }
    out.sort((a, b) => a.key.localeCompare(b.key));
    return out;
  }, [yearsList, monthsMap]);

  const daysOf = useCallback(
    (ym: string): Record<number, number> => {
      const out: Record<number, number> = {};
      const prefix = `${ym}-`;
      for (const [k, cnt] of Object.entries(daysMap)) {
        if (k.startsWith(prefix)) {
          const d = Number(k.slice(8, 10));
          if (d >= 1 && d <= 31) out[d] = cnt;
        }
      }
      return out;
    },
    [daysMap]
  );

  return (
    <Calendar
      months={months}
      month={activeYm}
      day={activeDay}
      daysOf={daysOf}
      onDay={onPickDay}
      onYearChange={setYear}
    />
  );
}
