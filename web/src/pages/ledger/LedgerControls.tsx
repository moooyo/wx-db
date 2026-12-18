import type { JSX } from 'preact';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  Calendar,
  Check,
  ChevronDown,
  Download,
  FileCode2,
  FileSpreadsheet,
  Search,
  X,
} from 'lucide-preact';
import type { IconComponent } from '../../components/Motion';

export interface ComboboxOption {
  value: string;
  label: string;
  meta?: string;
}

export interface PillComboboxProps {
  value: string;
  onChange: (value: string) => void;
  options?: ComboboxOption[];
  ariaLabel?: string;
  placeholder?: string;
  icon?: IconComponent;
  searchable?: boolean;
}

export function PillCombobox({
  value,
  onChange,
  options = [],
  ariaLabel = '选择选项',
  placeholder = '搜索…',
  icon: Icon = Calendar,
  searchable = true,
}: PillComboboxProps) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [hiIdx, setHiIdx] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const hiBarRef = useRef<HTMLSpanElement>(null);
  const rowRefs = useRef<Array<HTMLButtonElement | null>>([]);

  const selected = options.find((o) => o.value === value) || options[0];

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return options;
    return options.filter(
      (o) =>
        String(o.label).toLowerCase().includes(q) || String(o.value).toLowerCase().includes(q)
    );
  }, [options, query]);

  useEffect(() => {
    if (!open) return;
    const selIdx = filtered.findIndex((o) => o.value === value);
    setHiIdx(selIdx >= 0 ? selIdx : 0);
  }, [open, filtered.length, value]);

  useEffect(() => {
    if (!open) {
      setQuery('');
      return;
    }
    if (searchable) {
      requestAnimationFrame(() => inputRef.current?.focus());
    }
    const onDown = (e: PointerEvent) => {
      if (rootRef.current && e.target instanceof Node && !rootRef.current.contains(e.target)) {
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
  }, [open, searchable]);

  useLayoutEffect(() => {
    if (!open) return;
    const bar = hiBarRef.current;
    const row = rowRefs.current[hiIdx];
    if (!bar) return;
    if (!row) {
      bar.style.opacity = '0';
      return;
    }
    bar.style.opacity = '1';
    bar.style.transform = `translate3d(0, ${row.offsetTop}px, 0)`;
    bar.style.height = `${row.offsetHeight}px`;
  }, [open, hiIdx, filtered]);

  const pick = (opt: ComboboxOption | undefined) => {
    if (!opt) return;
    onChange(opt.value);
    setOpen(false);
  };

  const handleKeyDown = (e: JSX.TargetedKeyboardEvent<HTMLElement>) => {
    if (!open) {
      if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        setOpen(true);
      }
      return;
    }
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      setHiIdx((i) => Math.min(filtered.length - 1, i + 1));
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      setHiIdx((i) => Math.max(0, i - 1));
    } else if (e.key === 'Enter') {
      e.preventDefault();
      pick(filtered[hiIdx]);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      setOpen(false);
    }
  };

  return (
    <div ref={rootRef} class={`pc-root ${open ? 'open' : ''}`}>
      <button
        type="button"
        class="pc-trigger press"
        role="combobox"
        aria-label={ariaLabel}
        aria-expanded={open}
        aria-haspopup="listbox"
        onClick={() => setOpen((v) => !v)}
        onKeyDown={handleKeyDown}
      >
        <Icon size={14} class="pc-lead-ico" aria-hidden="true" />
        <span class="pc-val mono">{selected?.label || '—'}</span>
        <ChevronDown size={14} class="pc-chev" aria-hidden="true" />
      </button>

      {open && (
        <div class="pc-sheet pop-in" role="listbox" aria-label={ariaLabel}>
          {searchable && options.length > 5 && (
            <div class="pc-search">
              <Search size={13} class="subtle" aria-hidden="true" />
              <input
                ref={inputRef}
                type="text"
                value={query}
                placeholder={placeholder}
                aria-label={placeholder}
                onInput={(e) => {
                  setQuery(e.currentTarget.value);
                  setHiIdx(0);
                }}
                onKeyDown={handleKeyDown}
              />
              {query && (
                <button
                  type="button"
                  class="pc-clear"
                  aria-label="清空筛选"
                  onClick={() => setQuery('')}
                >
                  <X size={12} aria-hidden="true" />
                </button>
              )}
            </div>
          )}
          <div ref={listRef} class="pc-list">
            <span ref={hiBarRef} class="pc-hi-bar" aria-hidden="true" />
            {filtered.length === 0 ? (
              <div class="pc-empty">无匹配项</div>
            ) : (
              filtered.map((opt, idx) => {
                const isSel = opt.value === value;
                return (
                  <button
                    key={opt.value}
                    ref={(el) => {
                      rowRefs.current[idx] = el;
                    }}
                    type="button"
                    role="option"
                    aria-selected={isSel}
                    class={`pc-opt ${isSel ? 'selected' : ''}`}
                    onMouseEnter={() => setHiIdx(idx)}
                    onClick={() => pick(opt)}
                  >
                    <span class="pc-opt-label mono">{opt.label}</span>
                    {opt.meta && <span class="pc-opt-meta mono">{opt.meta}</span>}
                    {isSel && <Check size={14} class="pc-check" aria-hidden="true" />}
                  </button>
                );
              })
            )}
          </div>
        </div>
      )}
    </div>
  );
}

export type ExportFormat = 'beancount' | 'csv';

const EXPORT_FORMATS: Array<{
  value: ExportFormat;
  label: string;
  ext: string;
  Icon: IconComponent;
}> = [
  { value: 'beancount', label: 'Beancount', ext: '.beancount', Icon: FileCode2 },
  { value: 'csv', label: 'CSV', ext: '.csv', Icon: FileSpreadsheet },
];

export function ExportFormatPill({
  from,
  to,
  onExported,
}: {
  from: number | null;
  to: number | null;
  onExported?: (format: ExportFormat) => void;
}) {
  const [format, setFormat] = useState<ExportFormat>('beancount');
  const [done, setDone] = useState(false);
  const trackRef = useRef<HTMLDivElement>(null);
  const thumbRef = useRef<HTMLSpanElement>(null);
  const btnRefs = useRef<Array<HTMLButtonElement | null>>([]);

  const activeIdx = EXPORT_FORMATS.findIndex((f) => f.value === format);

  useLayoutEffect(() => {
    const thumb = thumbRef.current;
    const btn = btnRefs.current[activeIdx];
    if (!thumb || !btn) return;
    thumb.style.width = `${btn.offsetWidth}px`;
    thumb.style.transform = `translate3d(${btn.offsetLeft - 3}px, 0, 0)`;
  }, [activeIdx]);

  const buildUrl = () => {
    const params = [`format=${encodeURIComponent(format)}`];
    if (from) params.push(`from=${from}`);
    if (to) params.push(`to=${to}`);
    return `/api/ledger/export?${params.join('&')}`;
  };

  const triggerExport = () => {
    const url = buildUrl();
    const a = document.createElement('a');
    a.href = url;
    a.download = `wx-db-ledger.${format === 'beancount' ? 'beancount' : 'csv'}`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setDone(true);
    onExported?.(format);
    setTimeout(() => setDone(false), 1600);
  };

  return (
    <div class="efp-wrap" role="group" aria-label="账单导出">
      <div ref={trackRef} class="efp-seg" role="radiogroup" aria-label="选择导出格式">
        <span ref={thumbRef} class="efp-thumb" aria-hidden="true" />
        {EXPORT_FORMATS.map((f, idx) => {
          const Icon = f.Icon;
          const active = f.value === format;
          return (
            <button
              key={f.value}
              ref={(el) => {
                btnRefs.current[idx] = el;
              }}
              type="button"
              role="radio"
              aria-checked={active}
              class={`efp-opt ${active ? 'active' : ''}`}
              onClick={() => setFormat(f.value)}
            >
              <Icon size={13} aria-hidden="true" />
              <span>{f.label}</span>
            </button>
          );
        })}
      </div>

      <button
        type="button"
        class={`efp-go press ${done ? 'done' : ''}`}
        onClick={triggerExport}
      >
        {done ? (
          <>
            <Check size={14} aria-hidden="true" />
            <span>已开始</span>
          </>
        ) : (
          <>
            <Download size={14} aria-hidden="true" />
            <span>导出</span>
          </>
        )}
      </button>
    </div>
  );
}
