import type { JSX, RefObject } from 'preact';
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  Calendar,
  ChevronDown,
  Check,
  Search,
  Upload,
  CheckCircle2,
  AlertCircle,
  Sparkles,
  X,
  Tag,
  Plus,
  Download,
  ArrowUp,
  Clock,
  FileSpreadsheet,
  FileCode2,
} from 'lucide-preact';
import { apiJson, prefersReducedMotion } from '../lib/api';
import { queryClient, useQuery } from '../lib/query';
import type { TagCountRow, ToastItem } from '../lib/ui-types';
import type { IconComponent } from './Motion';

// ============================================================================
// 1. PillCombobox (clean-room, ref: motion-pill-combobox)
// ============================================================================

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

// ============================================================================
// 2. LiquidDropzone (clean-room, ref: motion-liquid-dropzone)
// ============================================================================

export interface LiquidDropzoneProps {
  accept?: string;
  label?: string;
  hint?: string;
  onFile: (file: File) => Promise<boolean | void> | boolean | void;
  inputRef?: RefObject<HTMLInputElement>;
}

export function LiquidDropzone({
  accept = '.mhtml,.mht',
  label = '导入 .mhtml',
  hint = '拖放文件到此，或点击选取',
  onFile,
  inputRef: externalRef,
}: LiquidDropzoneProps) {
  const internalRef = useRef<HTMLInputElement>(null);
  const fileRef = externalRef || internalRef;
  const [phase, setPhase] = useState<'idle' | 'over' | 'busy' | 'done'>('idle');
  const [fileName, setFileName] = useState('');
  const dragDepthRef = useRef(0);

  const handlePicked = async (file: File | undefined) => {
    if (!file || phase === 'busy') return;
    setFileName(file.name || '');
    setPhase('busy');
    try {
      const ok = await onFile(file);
      if (ok !== false) {
        setPhase('done');
        setTimeout(() => {
          setPhase('idle');
          setFileName('');
        }, 1600);
      } else {
        setPhase('idle');
      }
    } catch {
      setPhase('idle');
    }
  };

  return (
    <>
      <input
        ref={fileRef}
        type="file"
        accept={accept}
        hidden
        onChange={(e) => {
          const f = e.currentTarget.files?.[0];
          e.currentTarget.value = '';
          if (f) void handlePicked(f);
        }}
      />
      <div
        class={`ldz-zone phase-${phase}`}
        role="button"
        tabIndex={0}
        aria-label={label}
        onClick={() => phase !== 'busy' && fileRef.current?.click()}
        onKeyDown={(e) => {
          if ((e.key === 'Enter' || e.key === ' ') && phase !== 'busy') {
            e.preventDefault();
            fileRef.current?.click();
          }
        }}
        onDragEnter={(e) => {
          e.preventDefault();
          dragDepthRef.current += 1;
          if (phase !== 'busy') setPhase('over');
        }}
        onDragOver={(e) => {
          e.preventDefault();
          if (phase === 'idle') setPhase('over');
        }}
        onDragLeave={(e) => {
          e.preventDefault();
          dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
          if (dragDepthRef.current === 0 && phase === 'over') setPhase('idle');
        }}
        onDrop={(e) => {
          e.preventDefault();
          dragDepthRef.current = 0;
          const f = e.dataTransfer?.files?.[0];
          if (f) void handlePicked(f);
          else setPhase('idle');
        }}
      >
        <span class="ldz-ripple" aria-hidden="true" />
        <span class="ldz-sheen" aria-hidden="true" />
        <span class="ldz-ico">
          {phase === 'done' ? (
            <CheckCircle2 size={17} aria-hidden="true" />
          ) : (
            <Upload size={16} aria-hidden="true" />
          )}
        </span>
        <div class="ldz-copy">
          <div class="ldz-title truncate">
            {phase === 'over'
              ? '松开即导入 .mhtml'
              : phase === 'busy'
                ? `正在解析 ${fileName || '.mhtml'}…`
                : phase === 'done'
                  ? '导入完成'
                  : label}
          </div>
          <div class="ldz-hint truncate">
            {phase === 'over'
              ? '支持单个微信文章 .mhtml / .mht'
              : phase === 'busy'
                ? '提取正文与内嵌图片…'
                : phase === 'done'
                  ? fileName || '文章已离线入库'
                  : hint}
          </div>
        </div>
      </div>
    </>
  );
}

// ============================================================================
// 3. ToastDeck (clean-room, ref: motion-toast-deck)
// ============================================================================

export function ToastDeck({
  toasts = [],
  onDismiss,
  onHoverChange,
}: {
  toasts?: ToastItem[];
  onDismiss: (id: number) => void;
  onHoverChange?: (paused: boolean) => void;
}) {
  const [expanded, setExpanded] = useState(false);

  if (!toasts.length) return null;

  const ordered = [...toasts].reverse().slice(0, 4);

  return (
    <div
      class={`tdeck ${expanded ? 'expanded' : ''}`}
      role="region"
      aria-label="通知"
      aria-live="polite"
      onMouseEnter={() => {
        setExpanded(true);
        onHoverChange?.(true);
      }}
      onMouseLeave={() => {
        setExpanded(false);
        onHoverChange?.(false);
      }}
    >
      {ordered.map((t, idx) => {
        const tone = t.tone || 'default';
        const offsetY = expanded ? -(idx * 54) : -(idx * 10);
        const scale = expanded ? 1 : Math.max(0.86, 1 - idx * 0.055);
        const opacity = expanded ? 1 : Math.max(0.45, 1 - idx * 0.18);
        return (
          <div
            key={t.id}
            role="status"
            class={`tdeck-item tone-${tone}`}
            style={{
              zIndex: 20 - idx,
              opacity,
              transform: `translate3d(0, ${offsetY}px, 0) scale(${scale})`,
            }}
          >
            <span class="tdeck-ico" aria-hidden="true">
              {tone === 'error' ? (
                <AlertCircle size={15} />
              ) : tone === 'success' ? (
                <CheckCircle2 size={15} />
              ) : (
                <Sparkles size={14} />
              )}
            </span>
            <span class="tdeck-msg">{t.message}</span>
            {ordered.length > 1 && idx === 0 && !expanded && (
              <span class="tdeck-badge mono">{ordered.length}</span>
            )}
            <button
              type="button"
              class="tdeck-close"
              aria-label="关闭通知"
              onClick={() => onDismiss(t.id)}
            >
              <X size={13} aria-hidden="true" />
            </button>
          </div>
        );
      })}
    </div>
  );
}

// ============================================================================
// 4. GlassLoupeBars (clean-room, ref: motion-glass-loupe-bars)
// ============================================================================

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

// ============================================================================
// 6. TagAutocomplete (clean-room, ref: motion-tag-autocomplete)
// ============================================================================

export function TagAutocomplete({
  tags = [],
  onChange,
  placeholder = '添加标签，回车确认…',
  availableTags,
}: {
  tags?: string[];
  onChange: (next: string[]) => void;
  placeholder?: string;
  availableTags?: TagCountRow[];
}) {
  const [input, setInput] = useState('');
  const [open, setOpen] = useState(false);
  const [hiIdx, setHiIdx] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  const tagsQuery = useQuery<TagCountRow[]>(
    availableTags ? null : '/api/tags',
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: !availableTags }
  );

  const pool = availableTags ?? tagsQuery.data ?? [];

  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      if (rootRef.current && e.target instanceof Node && !rootRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    window.addEventListener('pointerdown', onDown);
    return () => window.removeEventListener('pointerdown', onDown);
  }, [open]);

  const cleanInput = input.trim();
  const suggestions = useMemo(() => {
    const q = cleanInput.toLowerCase();
    const list: Array<{ tag: string; count: number | null; isCreate: boolean }> = pool
      .filter((t) => !tags.includes(t.tag) && (!q || t.tag.toLowerCase().includes(q)))
      .slice(0, 6)
      .map((t) => ({ tag: t.tag, count: t.count, isCreate: false }));

    if (cleanInput && !tags.includes(cleanInput) && !list.some((x) => x.tag === cleanInput)) {
      list.unshift({ tag: cleanInput, count: null, isCreate: true });
    }
    return list;
  }, [pool, tags, cleanInput]);

  useEffect(() => {
    setHiIdx(0);
  }, [cleanInput, tags.length]);

  const addTag = (raw: string) => {
    const val = raw.trim();
    if (!val) return;
    if (!tags.includes(val)) {
      onChange([...tags, val]);
      queryClient.invalidate('/api/tags');
    }
    setInput('');
    inputRef.current?.focus();
  };

  const removeTag = (t: string) => {
    onChange(tags.filter((x) => x !== t));
    inputRef.current?.focus();
  };

  return (
    <div ref={rootRef} class={`ta-root ${open ? 'focused' : ''}`}>
      <div class="ta-shell" onClick={() => inputRef.current?.focus()}>
        {tags.map((t) => (
          <span key={t} class="ta-chip tok-in">
            <Tag size={11} aria-hidden="true" />
            <span>{t}</span>
            <button
              type="button"
              class="ta-chip-x"
              aria-label={`移除标签 ${t}`}
              onClick={(e) => {
                e.stopPropagation();
                removeTag(t);
              }}
            >
              <X size={11} aria-hidden="true" />
            </button>
          </span>
        ))}
        <input
          ref={inputRef}
          type="text"
          class="ta-input"
          value={input}
          placeholder={tags.length ? '继续添加…' : placeholder}
          aria-label="标签输入"
          onFocus={() => setOpen(true)}
          onInput={(e) => {
            const v = e.currentTarget.value;
            if (v.endsWith(',') || v.endsWith('，')) {
              addTag(v.slice(0, -1));
            } else {
              setInput(v);
              setOpen(true);
            }
          }}
          onKeyDown={(e) => {
            if (e.key === 'Backspace' && !input && tags.length > 0) {
              removeTag(tags[tags.length - 1]);
            } else if (e.key === 'ArrowDown' && suggestions.length > 0) {
              e.preventDefault();
              setOpen(true);
              setHiIdx((i) => Math.min(suggestions.length - 1, i + 1));
            } else if (e.key === 'ArrowUp' && suggestions.length > 0) {
              e.preventDefault();
              setHiIdx((i) => Math.max(0, i - 1));
            } else if (e.key === 'Enter') {
              e.preventDefault();
              if (open && suggestions[hiIdx]) {
                addTag(suggestions[hiIdx].tag);
              } else if (cleanInput) {
                addTag(cleanInput);
              }
            } else if (e.key === 'Escape') {
              setOpen(false);
            }
          }}
        />
      </div>

      {open && suggestions.length > 0 && (
        <div class="ta-menu pop-in" role="listbox" aria-label="标签建议">
          {suggestions.map((s, idx) => (
            <button
              key={s.tag}
              type="button"
              role="option"
              aria-selected={idx === hiIdx}
              class={`ta-opt ${idx === hiIdx ? 'hi' : ''}`}
              onMouseEnter={() => setHiIdx(idx)}
              onMouseDown={(e) => {
                e.preventDefault();
                addTag(s.tag);
              }}
            >
              <span class="ta-opt-left">
                {s.isCreate ? (
                  <Plus size={13} class="ta-create-ico" aria-hidden="true" />
                ) : (
                  <Tag size={12} class="subtle" aria-hidden="true" />
                )}
                <span>{s.isCreate ? `创建标签「${s.tag}」` : s.tag}</span>
              </span>
              {s.count != null && (
                <span class="mono subtle" style={{ fontSize: '11px' }}>
                  {s.count}
                </span>
              )}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

// ============================================================================
// 7. ReadingTimeBar (clean-room, ref: motion-reading-time-bar)
// ============================================================================

function estimateReadingMinutes(html: string): number {
  if (!html) return 1;
  const text = html.replace(/<[^>]+>/g, ' ').replace(/\s+/g, ' ').trim();
  if (!text) return 1;
  const cjk = (text.match(/[一-鿿぀-ヿ]/g) || []).length;
  const latinWords = text
    .replace(/[一-鿿぀-ヿ]/g, ' ')
    .split(/\s+/)
    .filter(Boolean).length;
  const mins = cjk / 320 + latinWords / 220;
  return Math.max(1, Math.round(mins));
}

export function ReadingTimeBar({
  scrollRef,
  title,
  publisher,
  html,
}: {
  scrollRef: RefObject<HTMLElement>;
  title?: string | null;
  publisher?: string | null;
  html: string;
}) {
  const [visible, setVisible] = useState(false);
  const ringRef = useRef<SVGCircleElement>(null);
  const timeRef = useRef<HTMLSpanElement>(null);
  const pctRef = useRef<HTMLSpanElement>(null);

  const totalMins = useMemo(() => estimateReadingMinutes(html), [html]);
  const r = 9;
  const circ = 2 * Math.PI * r;

  useEffect(() => {
    const el = scrollRef?.current;
    if (!el) return;
    let rafId: number | null = null;

    const update = () => {
      rafId = null;
      const top = el.scrollTop;
      const max = Math.max(1, el.scrollHeight - el.clientHeight);
      const pct = Math.max(0, Math.min(1, top / max));
      const pctInt = Math.round(pct * 100);
      const remainMins = Math.max(0, Math.ceil(totalMins * (1 - pct)));
      const show = top > 96 && el.scrollHeight > el.clientHeight + 120;

      if (ringRef.current) {
        ringRef.current.style.strokeDashoffset = (circ * (1 - pct)).toFixed(2);
      }
      if (timeRef.current) {
        timeRef.current.textContent =
          pctInt >= 98 ? '已读完' : `余 ${Math.max(1, remainMins)} 分钟`;
      }
      if (pctRef.current) {
        pctRef.current.textContent = `${pctInt}%`;
      }
      setVisible((prev) => (prev === show ? prev : show));
    };

    const onScroll = () => {
      if (!rafId) rafId = requestAnimationFrame(update);
    };

    update();
    el.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      el.removeEventListener('scroll', onScroll);
      if (rafId) cancelAnimationFrame(rafId);
    };
  }, [scrollRef, html, title, totalMins, circ]);

  return (
    <div class={`rtb-wrap ${visible ? 'visible' : ''}`} aria-hidden={!visible}>
      <div class="rtb-pill">
        <svg class="rtb-ring" width="24" height="24" viewBox="0 0 24 24" aria-hidden="true">
          <circle class="rtb-ring-bg" cx="12" cy="12" r={r} />
          <circle
            ref={ringRef}
            class="rtb-ring-fg"
            cx="12"
            cy="12"
            r={r}
            stroke-dasharray={circ.toFixed(2)}
            stroke-dashoffset={circ.toFixed(2)}
          />
        </svg>

        <div class="rtb-meta">
          <span class="rtb-title truncate">{title || '阅读中'}</span>
          {publisher && <span class="rtb-pub truncate">{publisher}</span>}
        </div>

        <span class="rtb-sep" aria-hidden="true" />

        <span class="rtb-time mono">
          <Clock size={12} aria-hidden="true" />
          <span ref={timeRef}>{`余 ${totalMins} 分钟`}</span>
        </span>

        <span ref={pctRef} class="rtb-pct mono">
          0%
        </span>

        <button
          type="button"
          class="rtb-top press"
          aria-label="回到文章顶部"
          title="回到顶部"
          onClick={() => scrollRef?.current?.scrollTo({ top: 0, behavior: 'smooth' })}
        >
          <ArrowUp size={13} aria-hidden="true" />
        </button>
      </div>
    </div>
  );
}

// ============================================================================
// 8. ExportFormatPill (clean-room, ref: motion-export-format-pill)
// ============================================================================

type ExportFormat = 'beancount' | 'csv';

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
