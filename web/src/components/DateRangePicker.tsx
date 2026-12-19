import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { Calendar, ChevronDown, ChevronLeft, ChevronRight, X } from 'lucide-preact';
import type { DateRangeValue } from '../lib/ui-types';

const WEEK_HEADERS = ['一', '二', '三', '四', '五', '六', '日'] as const;
const MONTH_LABELS = ['1月', '2月', '3月', '4月', '5月', '6月', '7月', '8月', '9月', '10月', '11月', '12月'] as const;

function toDayStart(d: Date): Date {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate());
}

function fmtYmd(d: Date | null): string {
  if (!d) return '';
  return `${d.getFullYear()}.${String(d.getMonth() + 1).padStart(2, '0')}.${String(d.getDate()).padStart(2, '0')}`;
}

function fromUnixStart(ts: number | null | undefined): Date | null {
  if (!ts) return null;
  return toDayStart(new Date(ts * 1000));
}

function fromUnixEndExclusive(ts: number | null | undefined): Date | null {
  if (!ts) return null;
  return toDayStart(new Date((ts - 1) * 1000));
}

function sameDay(a: Date | null, b: Date | null): boolean {
  return Boolean(
    a &&
      b &&
      a.getFullYear() === b.getFullYear() &&
      a.getMonth() === b.getMonth() &&
      a.getDate() === b.getDate()
  );
}

export interface DateRangePillPickerProps {
  after: number | null;
  before: number | null;
  onChange: (range: DateRangeValue) => void;
  align?: 'left' | 'right';
}

type PresetKind = 'clear' | '7d' | '30d' | 'month' | 'year';

interface CalendarCell {
  date: Date;
  inMonth: boolean;
}

/**
 * Clean-room Compact Date Range Pill Picker (ref: motion-date-pill-picker)
 */
export function DateRangePillPicker({
  after,
  before,
  onChange,
  align = 'left',
}: DateRangePillPickerProps) {
  const [open, setOpen] = useState(false);
  const [ymOpen, setYmOpen] = useState(false);
  const [cardPos, setCardPos] = useState<{ top: number; left: number } | null>(null);
  const startDate = fromUnixStart(after);
  const endDate = fromUnixEndExclusive(before);

  const [draftStart, setDraftStart] = useState<Date | null>(startDate);
  const [draftEnd, setDraftEnd] = useState<Date | null>(endDate);
  const [hoverDate, setHoverDate] = useState<Date | null>(null);
  const [viewMonth, setViewMonth] = useState<Date>(() => {
    const base = startDate || new Date();
    return new Date(base.getFullYear(), base.getMonth(), 1);
  });
  const wrapRef = useRef<HTMLDivElement>(null);
  const cardRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    setDraftStart(fromUnixStart(after));
    setDraftEnd(fromUnixEndExclusive(before));
  }, [after, before]);

  useEffect(() => {
    if (!open) setYmOpen(false);
  }, [open]);

  // Keep calendar popover clamped inside the viewport on narrow/mobile screens.
  useLayoutEffect(() => {
    if (!open) {
      setCardPos(null);
      return;
    }
    const updatePos = () => {
      const wrap = wrapRef.current;
      if (!wrap) return;
      const rect = wrap.getBoundingClientRect();
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const margin = 12;
      const cardW = Math.min(304, vw - margin * 2);
      const cardH = cardRef.current?.offsetHeight || 348;
      let left = align === 'right' ? rect.right - cardW : rect.left;
      if (vw <= 640) {
        left = (vw - cardW) / 2;
      } else {
        left = Math.max(margin, Math.min(left, vw - cardW - margin));
      }
      let top = rect.bottom + 8;
      if (top + cardH > vh - margin && rect.top - cardH - 8 >= margin) {
        top = rect.top - cardH - 8;
      } else {
        top = Math.max(margin, Math.min(top, vh - cardH - margin));
      }
      setCardPos({ top: Math.round(top), left: Math.round(left) });
    };
    updatePos();
    window.addEventListener('resize', updatePos);
    window.addEventListener('scroll', updatePos, true);
    return () => {
      window.removeEventListener('resize', updatePos);
      window.removeEventListener('scroll', updatePos, true);
    };
  }, [open, align, ymOpen]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      if (wrapRef.current && e.target instanceof Node && !wrapRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    window.addEventListener('pointerdown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open]);

  const commitRange = (s: Date | null, e: Date | null) => {
    if (!s) {
      onChange({ after: null, before: null });
      return;
    }
    const end = e || s;
    const lo = s <= end ? s : end;
    const hi = s <= end ? end : s;
    const afterSec = Math.floor(
      new Date(lo.getFullYear(), lo.getMonth(), lo.getDate(), 0, 0, 0).getTime() / 1000
    );
    const beforeSec = Math.floor(
      new Date(hi.getFullYear(), hi.getMonth(), hi.getDate() + 1, 0, 0, 0).getTime() / 1000
    );
    onChange({ after: afterSec, before: beforeSec });
  };

  const handleCellClick = (day: Date) => {
    if (!draftStart || (draftStart && draftEnd)) {
      setDraftStart(day);
      setDraftEnd(null);
    } else {
      const lo = draftStart <= day ? draftStart : day;
      const hi = draftStart <= day ? day : draftStart;
      setDraftStart(lo);
      setDraftEnd(hi);
      commitRange(lo, hi);
      setTimeout(() => setOpen(false), 180);
    }
  };

  const applyPreset = (kind: PresetKind) => {
    const today = toDayStart(new Date());
    if (kind === 'clear') {
      setDraftStart(null);
      setDraftEnd(null);
      onChange({ after: null, before: null });
      setOpen(false);
      return;
    }
    let s = today;
    let e = today;
    if (kind === '7d') {
      s = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 6);
    } else if (kind === '30d') {
      s = new Date(today.getFullYear(), today.getMonth(), today.getDate() - 29);
    } else if (kind === 'month') {
      s = new Date(today.getFullYear(), today.getMonth(), 1);
      e = new Date(today.getFullYear(), today.getMonth() + 1, 0);
    } else if (kind === 'year') {
      s = new Date(today.getFullYear(), 0, 1);
      e = new Date(today.getFullYear(), 11, 31);
    }
    setDraftStart(s);
    setDraftEnd(e);
    setViewMonth(new Date(s.getFullYear(), s.getMonth(), 1));
    commitRange(s, e);
    setOpen(false);
  };

  const y = viewMonth.getFullYear();
  const m = viewMonth.getMonth();
  const firstDow = (new Date(y, m, 1).getDay() + 6) % 7;
  const daysInMonth = new Date(y, m + 1, 0).getDate();
  const totalCells = Math.ceil((firstDow + daysInMonth) / 7) * 7;
  const weeks: CalendarCell[][] = [];
  for (let i = 0; i < totalCells; i += 7) {
    const row: CalendarCell[] = [];
    for (let j = 0; j < 7; j++) {
      const dayNum = i + j - firstDow + 1;
      const d = new Date(y, m, dayNum);
      row.push({ date: d, inMonth: d.getMonth() === m });
    }
    weeks.push(row);
  }

  const effStart = draftStart;
  const effEnd = draftEnd || (draftStart && hoverDate ? hoverDate : null);
  const rangeLo = effStart && effEnd ? (effStart <= effEnd ? effStart : effEnd) : effStart;
  const rangeHi = effStart && effEnd ? (effStart <= effEnd ? effEnd : effStart) : effStart;

  const hasRange = Boolean(startDate);
  const label = hasRange
    ? endDate && !sameDay(startDate, endDate)
      ? `${fmtYmd(startDate)} — ${fmtYmd(endDate)}`
      : fmtYmd(startDate)
    : '日期范围';

  return (
    <div ref={wrapRef} class="drp-wrap">
      <div class={`drp-pill ${hasRange ? 'active' : ''}`}>
        <button
          type="button"
          class={`drp-trigger press ${hasRange ? 'active' : ''}`}
          aria-expanded={open}
          onClick={() => setOpen((v) => !v)}
        >
          <Calendar size={14} aria-hidden="true" />
          <span class="mono">{label}</span>
        </button>
        {hasRange && (
          <button
            type="button"
            aria-label="清除日期范围"
            class="drp-clear"
            onClick={() => applyPreset('clear')}
          >
            <X size={12} aria-hidden="true" />
          </button>
        )}
      </div>

      {open && (
        <div
          ref={cardRef}
          class="drp-card pop-in"
          role="dialog"
          aria-label="选择日期范围"
          style={
            cardPos
              ? {
                  position: 'fixed',
                  top: `${cardPos.top}px`,
                  left: `${cardPos.left}px`,
                  right: 'auto',
                  width: 'min(304px, calc(100vw - 24px))',
                }
              : undefined
          }
        >
          <div class="drp-head">
            <button
              type="button"
              class="icon-btn"
              aria-label={ymOpen ? '上一年' : '上个月'}
              onClick={() =>
                setViewMonth(ymOpen ? new Date(y - 1, m, 1) : new Date(y, m - 1, 1))
              }
            >
              <ChevronLeft size={16} aria-hidden="true" />
            </button>
            <button
              type="button"
              class="drp-ym-toggle press"
              aria-expanded={ymOpen}
              title={ymOpen ? '返回日历' : '快速切换年份和月份'}
              onClick={() => setYmOpen((v) => !v)}
            >
              <strong class="mono" style={{ fontSize: 'var(--fs-small)', color: 'var(--ink)' }}>
                {ymOpen ? `${y} 年` : `${y} · ${String(m + 1).padStart(2, '0')}`}
              </strong>
              <ChevronDown
                size={13}
                aria-hidden="true"
                style={{
                  transform: ymOpen ? 'rotate(180deg)' : 'none',
                  transition: 'transform 160ms ease',
                }}
              />
            </button>
            <button
              type="button"
              class="icon-btn"
              aria-label={ymOpen ? '下一年' : '下个月'}
              onClick={() =>
                setViewMonth(ymOpen ? new Date(y + 1, m, 1) : new Date(y, m + 1, 1))
              }
            >
              <ChevronRight size={16} aria-hidden="true" />
            </button>
          </div>

          {ymOpen ? (
            <div class="drp-ym-panel">
              <div class="drp-year-strip">
                {Array.from({ length: 7 }, (_, i) => new Date().getFullYear() - 5 + i).map((yr) => (
                  <button
                    key={yr}
                    type="button"
                    class={`chip mono press ${yr === y ? 'active' : ''}`}
                    onClick={() => setViewMonth(new Date(yr, m, 1))}
                  >
                    {yr}
                  </button>
                ))}
              </div>
              <div class="drp-month-grid">
                {MONTH_LABELS.map((ml, mi) => (
                  <button
                    key={ml}
                    type="button"
                    class={`drp-month-btn press ${mi === m ? 'active' : ''}`}
                    onClick={() => {
                      setViewMonth(new Date(y, mi, 1));
                      setYmOpen(false);
                    }}
                  >
                    {ml}
                  </button>
                ))}
              </div>
            </div>
          ) : (
            <>
              <div class="drp-weekdays">
                {WEEK_HEADERS.map((w) => (
                  <span key={w}>{w}</span>
                ))}
              </div>

              <div class="drp-weeks" onPointerLeave={() => setHoverDate(null)}>
                {weeks.map((week, wi) => {
                  let bandStart = -1;
                  let bandEnd = -1;
                  if (rangeLo && rangeHi) {
                    week.forEach((cell, ci) => {
                      if (cell.date >= rangeLo && cell.date <= rangeHi) {
                        if (bandStart === -1) bandStart = ci;
                        bandEnd = ci;
                      }
                    });
                  }
                  return (
                    <div key={wi} class="drp-week">
                      {bandStart !== -1 && (
                        <span
                          class="drp-band"
                          aria-hidden="true"
                          style={{
                            left: `calc(${(bandStart / 7) * 100}% + 2px)`,
                            width: `calc(${((bandEnd - bandStart + 1) / 7) * 100}% - 4px)`,
                          }}
                        />
                      )}
                      {week.map((cell, ci) => {
                        const isStart = Boolean(rangeLo && sameDay(cell.date, rangeLo));
                        const isEnd = Boolean(rangeHi && sameDay(cell.date, rangeHi));
                        const isIn = Boolean(
                          rangeLo && rangeHi && cell.date > rangeLo && cell.date < rangeHi
                        );
                        const isToday = sameDay(cell.date, toDayStart(new Date()));
                        return (
                          <button
                            key={ci}
                            type="button"
                            class={`drp-cell ${!cell.inMonth ? 'out' : ''} ${
                              isStart || isEnd ? 'endpoint' : ''
                            } ${isIn ? 'in-range' : ''} ${isToday ? 'today' : ''}`}
                            onPointerEnter={() => setHoverDate(cell.date)}
                            onClick={() => handleCellClick(cell.date)}
                          >
                            <span class="mono">{cell.date.getDate()}</span>
                          </button>
                        );
                      })}
                    </div>
                  );
                })}
              </div>
            </>
          )}

          <div class="drp-presets">
            <button type="button" class="chip press" onClick={() => applyPreset('7d')}>
              近 7 天
            </button>
            <button type="button" class="chip press" onClick={() => applyPreset('30d')}>
              近 30 天
            </button>
            <button type="button" class="chip press" onClick={() => applyPreset('month')}>
              本月
            </button>
            <button type="button" class="chip press" onClick={() => applyPreset('year')}>
              今年
            </button>
            {hasRange && (
              <button
                type="button"
                class="chip press"
                style={{ marginLeft: 'auto' }}
                onClick={() => applyPreset('clear')}
              >
                清除
              </button>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
