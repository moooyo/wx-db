import { useEffect, useRef, useState } from 'preact/hooks';
import { Calendar, ChevronLeft, ChevronRight, X } from 'lucide-preact';

const WEEK_HEADERS = ['一', '二', '三', '四', '五', '六', '日'];

function toDayStart(d) {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate());
}

function fmtYmd(d) {
  if (!d) return '';
  return `${d.getFullYear()}.${String(d.getMonth() + 1).padStart(2, '0')}.${String(d.getDate()).padStart(2, '0')}`;
}

function fromUnixStart(ts) {
  if (!ts) return null;
  return toDayStart(new Date(ts * 1000));
}

function fromUnixEndExclusive(ts) {
  if (!ts) return null;
  return toDayStart(new Date((ts - 1) * 1000));
}

function sameDay(a, b) {
  return (
    a &&
    b &&
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate()
  );
}

/**
 * Clean-room Compact Date Range Pill Picker (ref: motion-date-pill-picker)
 * - Crisp white compact calendar card with continuous liquid range band stretching
 *   smoothly across rows between start and end dates, plus spring cell settle.
 */
export function DateRangePillPicker({ after, before, onChange, align = 'left' }) {
  const [open, setOpen] = useState(false);
  const startDate = fromUnixStart(after);
  const endDate = fromUnixEndExclusive(before);

  const [draftStart, setDraftStart] = useState(startDate);
  const [draftEnd, setDraftEnd] = useState(endDate);
  const [hoverDate, setHoverDate] = useState(null);
  const [viewMonth, setViewMonth] = useState(() => {
    const base = startDate || new Date();
    return new Date(base.getFullYear(), base.getMonth(), 1);
  });
  const wrapRef = useRef(null);

  useEffect(() => {
    setDraftStart(fromUnixStart(after));
    setDraftEnd(fromUnixEndExclusive(before));
  }, [after, before]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    const onKey = (e) => {
      if (e.key === 'Escape') setOpen(false);
    };
    window.addEventListener('pointerdown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open]);

  const commitRange = (s, e) => {
    if (!s) {
      onChange({ after: null, before: null });
      return;
    }
    const end = e || s;
    const lo = s <= end ? s : end;
    const hi = s <= end ? end : s;
    const afterSec = Math.floor(new Date(lo.getFullYear(), lo.getMonth(), lo.getDate(), 0, 0, 0).getTime() / 1000);
    const beforeSec = Math.floor(new Date(hi.getFullYear(), hi.getMonth(), hi.getDate() + 1, 0, 0, 0).getTime() / 1000);
    onChange({ after: afterSec, before: beforeSec });
  };

  const handleCellClick = (day) => {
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

  const applyPreset = (kind) => {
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

  // Build 6-week (or 5-week) Monday-first grid
  const y = viewMonth.getFullYear();
  const m = viewMonth.getMonth();
  const firstDow = (new Date(y, m, 1).getDay() + 6) % 7; // Mon=0..Sun=6
  const daysInMonth = new Date(y, m + 1, 0).getDate();
  const totalCells = Math.ceil((firstDow + daysInMonth) / 7) * 7;
  const weeks = [];
  for (let i = 0; i < totalCells; i += 7) {
    const row = [];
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
      <button
        type="button"
        class={`drp-trigger press ${hasRange ? 'active' : ''}`}
        aria-expanded={String(open)}
        onClick={() => setOpen((v) => !v)}
      >
        <Calendar size={14} aria-hidden="true" />
        <span class="mono">{label}</span>
        {hasRange && (
          <span
            role="button"
            tabIndex={0}
            aria-label="清除日期范围"
            class="drp-clear"
            onClick={(e) => {
              e.stopPropagation();
              applyPreset('clear');
            }}
          >
            <X size={12} aria-hidden="true" />
          </span>
        )}
      </button>

      {open && (
        <div
          class={`drp-card pop-in ${align === 'right' ? 'align-right' : ''}`}
          role="dialog"
          aria-label="选择日期范围"
        >
          <div class="drp-head">
            <button
              type="button"
              class="icon-btn"
              aria-label="上个月"
              onClick={() => setViewMonth(new Date(y, m - 1, 1))}
            >
              <ChevronLeft size={16} aria-hidden="true" />
            </button>
            <strong class="mono" style={{ fontSize: 'var(--fs-small)', color: 'var(--ink)' }}>
              {y} · {String(m + 1).padStart(2, '0')}
            </strong>
            <button
              type="button"
              class="icon-btn"
              aria-label="下个月"
              onClick={() => setViewMonth(new Date(y, m + 1, 1))}
            >
              <ChevronRight size={16} aria-hidden="true" />
            </button>
          </div>

          <div class="drp-weekdays">
            {WEEK_HEADERS.map((w) => (
              <span key={w}>{w}</span>
            ))}
          </div>

          <div class="drp-weeks" onPointerLeave={() => setHoverDate(null)}>
            {weeks.map((week, wi) => {
              // Compute continuous liquid range band span within this week row!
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
                    const isStart = rangeLo && sameDay(cell.date, rangeLo);
                    const isEnd = rangeHi && sameDay(cell.date, rangeHi);
                    const isIn = rangeLo && rangeHi && cell.date > rangeLo && cell.date < rangeHi;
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
