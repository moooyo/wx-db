import type { ComponentChildren, JSX } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { Loader2, Inbox, type LucideIcon } from 'lucide-preact';
import { avatarTone, blobUrl, prefersReducedMotion, utf8SpansToCharSpans } from '../lib/api';

export type IconComponent = LucideIcon;

export interface SegmentedItem<T extends string = string> {
  value: T;
  label: string;
  count?: number | string | null;
  dim?: boolean;
  disabled?: boolean;
  Icon?: IconComponent;
}

export interface SegmentedControlProps<T extends string = string> {
  items: SegmentedItem<T>[];
  value: T;
  onChange: (value: T) => void;
  pill?: boolean;
  role?: 'tablist' | 'radiogroup';
  ariaLabel?: string;
  className?: string;
}

/**
 * Spring-physics Segmented Control (k=195, c=15.2) with pointer drag-to-scrub.
 * Inside `.gl` / `.dock`, the active lens uses `--g-lens` and turns into a
 * translucent glass droplet (`data-drag="1"`) while dragging.
 */
export function SegmentedControl<T extends string = string>({
  items,
  value,
  onChange,
  pill = true,
  role = 'tablist',
  ariaLabel = '筛选',
  className = '',
}: SegmentedControlProps<T>) {
  const trackRef = useRef<HTMLDivElement>(null);
  const lensRef = useRef<HTMLSpanElement>(null);
  const btnRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const animRef = useRef<number | null>(null);
  const runningRef = useRef(false);
  const dragRef = useRef({ active: false, startX: 0, moved: false });
  const physRef = useRef({
    pos: 0,
    vel: 0,
    size: 0,
    tp: 0,
    ts: 0,
    sw: 1,
    tsw: 1,
    init: false,
  });

  const activeIdx = items.findIndex((it) => it.value === value);
  const prevValRef = useRef(value);

  const paint = (sx: number, sy: number) => {
    const lens = lensRef.current;
    if (!lens) return;
    const s = physRef.current;
    lens.style.width = `${s.size.toFixed(1)}px`;
    lens.style.transform = `translate3d(${s.pos.toFixed(2)}px,0,0) scale(${sx.toFixed(3)},${sy.toFixed(3)})`;
  };

  const startPhysics = () => {
    if (runningRef.current) return;
    const lens = lensRef.current;
    if (!lens) return;
    const s = physRef.current;
    if (prefersReducedMotion()) {
      s.pos = s.tp;
      s.size = s.ts;
      s.vel = 0;
      s.sw = 1;
      paint(1, 1);
      return;
    }
    runningRef.current = true;
    let last = performance.now();
    const step = (now: number) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - last) / 1000));
      last = now;
      s.vel += ((s.tp - s.pos) * 195 - s.vel * 15.2) * dt;
      s.pos += s.vel * dt;
      s.size += (s.ts - s.size) * Math.min(1, dt * 16);
      s.sw += (s.tsw - s.sw) * Math.min(1, dt * 18);
      const sp = Math.min(1, Math.abs(s.vel) / 920);
      if (!lensRef.current) {
        runningRef.current = false;
        return;
      }
      paint((1 + sp * 0.19) * s.sw, (1 - sp * 0.12) * s.sw);
      if (
        Math.abs(s.tp - s.pos) < 0.15 &&
        Math.abs(s.vel) < 1.2 &&
        Math.abs(s.ts - s.size) < 0.25 &&
        Math.abs(s.tsw - s.sw) < 0.003 &&
        !dragRef.current.active
      ) {
        s.pos = s.tp;
        s.size = s.ts;
        s.vel = 0;
        s.sw = s.tsw;
        paint(1, 1);
        runningRef.current = false;
        animRef.current = null;
        return;
      }
      animRef.current = requestAnimationFrame(step);
    };
    animRef.current = requestAnimationFrame(step);
  };

  const syncLens = (animate: boolean) => {
    const lens = lensRef.current;
    const btn = activeIdx >= 0 ? btnRefs.current[activeIdx] : null;
    if (!lens || !btn || !btn.offsetWidth) {
      if (lens && activeIdx < 0) lens.style.opacity = '0';
      return;
    }
    lens.style.opacity = '';
    lens.style.top = `${btn.offsetTop}px`;
    lens.style.height = `${btn.offsetHeight}px`;
    lens.style.left = '0';
    const s = physRef.current;
    s.tp = btn.offsetLeft;
    s.ts = btn.offsetWidth;
    if (!s.init || !animate || prefersReducedMotion()) {
      if (animRef.current && !animate && s.init && runningRef.current) return;
      s.pos = s.tp;
      s.size = s.ts;
      s.vel = 0;
      s.init = true;
      paint(1, 1);
      return;
    }
    startPhysics();
  };

  const syncRef = useRef(syncLens);
  syncRef.current = syncLens;

  const itemsSig = items.map((it) => `${it.value}:${it.label}:${it.count ?? ''}`).join('|');

  useLayoutEffect(() => {
    const changed = prevValRef.current !== value;
    prevValRef.current = value;
    syncLens(changed);
  }, [value, itemsSig]);

  useEffect(() => {
    const track = trackRef.current;
    if (!track || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (!dragRef.current.active) syncRef.current(false);
    });
    ro.observe(track);
    return () => {
      ro.disconnect();
      if (animRef.current) cancelAnimationFrame(animRef.current);
      runningRef.current = false;
    };
  }, []);

  const handleDown = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 || !lensRef.current) return;
    dragRef.current = { active: true, startX: e.clientX, moved: false };
    lensRef.current.dataset.drag = '1';
    physRef.current.tsw = 1.07;
    if (!prefersReducedMotion()) startPhysics();
  };

  const handleMove = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    const track = trackRef.current;
    const lens = lensRef.current;
    const d = dragRef.current;
    if (!track || !lens || !d.active) return;
    const r = track.getBoundingClientRect();
    const s = physRef.current;
    if (Math.abs(e.clientX - d.startX) > 6) {
      d.moved = true;
      s.tp = Math.max(4, Math.min(r.width - s.size - 4, e.clientX - r.left - s.size / 2));
      if (!prefersReducedMotion()) startPhysics();
    }
  };

  const handleUp = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    const d = dragRef.current;
    if (!d.active) return;
    d.active = false;
    if (lensRef.current) delete lensRef.current.dataset.drag;
    physRef.current.tsw = 1;
    if (d.moved) {
      let bestIdx = activeIdx;
      let bestDist = Infinity;
      btnRefs.current.forEach((b, i) => {
        if (!b || b.disabled || i >= items.length) return;
        const r = b.getBoundingClientRect();
        const dist = Math.abs(e.clientX - (r.left + r.width / 2));
        if (dist < bestDist) {
          bestDist = dist;
          bestIdx = i;
        }
      });
      const target = bestIdx >= 0 ? items[bestIdx] : null;
      if (target && !target.disabled && target.value !== value) {
        onChange(target.value);
      } else {
        syncLens(true);
      }
      setTimeout(() => {
        d.moved = false;
      }, 0);
    }
    if (!prefersReducedMotion()) startPhysics();
  };

  const itemRole = role === 'radiogroup' ? 'radio' : 'tab';

  return (
    <div
      ref={trackRef}
      role={role}
      aria-label={ariaLabel}
      onPointerDown={handleDown}
      onPointerMove={handleMove}
      onPointerUp={handleUp}
      onPointerCancel={handleUp}
      onPointerLeave={handleUp}
      class={`seg-track ${pill ? 'capsule' : ''} ${className}`}
    >
      <span ref={lensRef} class="lens" aria-hidden="true" />
      {items.map((it, i) => {
        const selected = it.value === value;
        const ItemIcon = it.Icon;
        const ariaProp =
          itemRole === 'radio' ? { 'aria-checked': selected } : { 'aria-selected': selected };
        const isDim = Boolean(it.dim || it.disabled);
        return (
          <button
            key={it.value}
            ref={(el) => {
              btnRefs.current[i] = el;
            }}
            type="button"
            role={itemRole}
            disabled={it.disabled}
            {...ariaProp}
            class={`seg-btn ${isDim ? 'dim' : ''}`}
            onClick={() => {
              if (!dragRef.current.moved && !it.disabled && it.value !== value) {
                onChange(it.value);
              }
            }}
          >
            {ItemIcon && <ItemIcon size={14} strokeWidth={1.8} aria-hidden="true" />}
            <span>{it.label}</span>
            {it.count !== undefined && it.count !== null && (
              <span class="seg-count">
                {typeof it.count === 'number'
                  ? it.count > 9999
                    ? '9999+'
                    : it.count.toLocaleString('en-US')
                  : it.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

/**
 * Flat interactive card wrapper (retained for rich message cards without heavy sheen/tilt).
 */
export function SheenCard({
  as = 'button',
  className = '',
  onClick,
  children,
  style,
  title,
  ariaLabel,
  href,
  target,
  rel,
}: {
  as?: 'button' | 'div' | 'a';
  className?: string;
  onClick?: (e: JSX.TargetedMouseEvent<HTMLElement>) => void;
  children?: ComponentChildren;
  style?: JSX.CSSProperties;
  title?: string;
  ariaLabel?: string;
  href?: string;
  target?: string;
  rel?: string;
}) {
  const common = {
    class: className,
    style,
    title,
    'aria-label': ariaLabel,
    onClick,
  };
  if (as === 'a') {
    return (
      <a href={href} target={target} rel={rel} {...common}>
        {children}
      </a>
    );
  }
  if (as === 'div') {
    return <div {...common}>{children}</div>;
  }
  return (
    <button type="button" {...common}>
      {children}
    </button>
  );
}

/**
 * Renders UTF-8 byte-offset spans (from Tantivy) or literal substring query highlights.
 */
export function HighlightText({
  text,
  byteSpans = null,
  query = '',
}: {
  text: string | null | undefined;
  byteSpans?: Array<[number, number]> | null;
  query?: string;
}) {
  const str = String(text || '');
  if (!str) return null;

  let spans: Array<[number, number]> = [];
  if (Array.isArray(byteSpans) && byteSpans.length > 0) {
    spans = utf8SpansToCharSpans(str, byteSpans);
  } else if (query && query.trim()) {
    const q = query.trim().toLowerCase();
    const low = str.toLowerCase();
    let idx = 0;
    while ((idx = low.indexOf(q, idx)) !== -1) {
      spans.push([idx, idx + q.length]);
      idx += q.length;
    }
  }
  if (!spans.length) return <>{str}</>;

  const parts: ComponentChildren[] = [];
  let cursor = 0;
  spans.forEach(([s, e], i) => {
    if (s > cursor) parts.push(str.slice(cursor, s));
    parts.push(<mark key={`${s}-${e}-${i}`}>{str.slice(s, e)}</mark>);
    cursor = e;
  });
  if (cursor < str.length) parts.push(str.slice(cursor));
  return <>{parts}</>;
}

/**
 * Rounded Avatar (~22% corner radius, or circular when `round` is set).
 */
export function Avatar({
  id,
  name,
  sha256,
  size = 44,
  round = false,
}: {
  id?: string | number | null;
  name?: string | null;
  sha256?: string | null;
  size?: number;
  round?: boolean;
}) {
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    setFailed(false);
  }, [sha256]);
  const tone = avatarTone(id || name);
  const ch = (String(name || id || '?').trim()[0] || '?').toUpperCase();
  const radius = round ? Math.ceil(size / 2) : size <= 28 ? 7 : Math.max(6, Math.round(size * 0.22));

  if (sha256 && !failed) {
    return (
      <span
        class={`avatar avatar-tone-${tone}`}
        style={{ width: `${size}px`, height: `${size}px`, borderRadius: `${radius}px` }}
      >
        <img
          src={blobUrl(sha256, { thumb: 240 })}
          alt={name || ''}
          loading="lazy"
          onError={() => setFailed(true)}
        />
      </span>
    );
  }
  return (
    <span
      class={`avatar avatar-tone-${tone}`}
      style={{
        width: `${size}px`,
        height: `${size}px`,
        borderRadius: `${radius}px`,
        fontSize: `${Math.max(11, Math.round(size * 0.38))}px`,
      }}
      aria-hidden="true"
    >
      {ch}
    </span>
  );
}

export const ARTICLE_STATE_CHIP: Record<string, { label: string; cls: string }> = {
  pending: { label: '待抓取', cls: 'chip' },
  partial: { label: '缺图', cls: 'chip warn' },
  blocked: { label: '被拦截', cls: 'chip warn' },
  failed: { label: '失败', cls: 'chip danger' },
  deleted: { label: '已删除', cls: 'chip' },
};

const KIND_LABELS: Record<string, string> = {
  body: '正文',
  ocr: '图片文字',
  voice: '语音',
  forward: '合并转发',
  file: '文件',
  recalled: '已撤回',
  note: '备注',
};

export function KindChip({ kind }: { kind: string | null | undefined }) {
  if (!kind || kind === 'body') return null;
  const label = KIND_LABELS[kind] || kind;
  return <span class={`chip kind-${kind}`}>{label}</span>;
}

export function EmptyState({
  icon: Icon = Inbox,
  text = '暂无',
  action = null,
}: {
  icon?: IconComponent;
  text?: string;
  action?: ComponentChildren;
}) {
  return (
    <div class="empty">
      <Icon size={24} strokeWidth={1.6} aria-hidden="true" />
      <div>{text}</div>
      {action}
    </div>
  );
}

export function LoadingState({ text = '正在载入' }: { text?: string }) {
  return (
    <div class="state-box">
      <Loader2 size={20} class="spin" aria-hidden="true" />
      <div class="meta">{text}</div>
    </div>
  );
}

function findScrollParent(el: HTMLElement | null): HTMLElement | null {
  let p = el?.parentElement ?? null;
  while (p && p !== document.body && p !== document.documentElement) {
    const oy = window.getComputedStyle(p).overflowY;
    if (oy === 'auto' || oy === 'scroll' || oy === 'overlay') return p;
    p = p.parentElement;
  }
  return null;
}

export interface InfiniteScrollFooterProps {
  hasMore?: boolean;
  loading?: boolean;
  error?: boolean;
  cursor?: string | number | null;
  onLoadMore: () => void;
  loadingText?: string;
  endText?: string;
  margin?: number;
  compact?: boolean;
}

export function InfiniteScrollFooter({
  hasMore = false,
  loading = false,
  error = false,
  cursor = null,
  onLoadMore,
  loadingText = '正在载入更多…',
  endText = '',
  margin = 320,
  compact = false,
}: InfiniteScrollFooterProps) {
  const sentinelRef = useRef<HTMLDivElement>(null);
  const cbRef = useRef(onLoadMore);
  cbRef.current = onLoadMore;
  const active = Boolean(hasMore) && !loading && !error;

  useEffect(() => {
    const el = sentinelRef.current;
    if (!active || !el) return;
    const root = findScrollParent(el);

    const checkNearBottom = () => {
      if (!el.isConnected) return;
      if (root) {
        if (root.scrollHeight - root.scrollTop - root.clientHeight < margin) {
          cbRef.current?.();
        }
      } else {
        const rect = el.getBoundingClientRect();
        if (rect.top <= window.innerHeight + margin) {
          cbRef.current?.();
        }
      }
    };

    let io: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== 'undefined') {
      io = new IntersectionObserver(
        (entries) => {
          if (entries.some((e) => e.isIntersecting)) cbRef.current?.();
        },
        { root, rootMargin: `0px 0px ${margin}px 0px`, threshold: 0 }
      );
      io.observe(el);
    }

    const scrollTarget: HTMLElement | Window = root || window;
    scrollTarget.addEventListener('scroll', checkNearBottom, { passive: true });
    const raf = requestAnimationFrame(checkNearBottom);

    return () => {
      cancelAnimationFrame(raf);
      scrollTarget.removeEventListener('scroll', checkNearBottom);
      io?.disconnect();
    };
  }, [active, cursor, margin]);

  return (
    <>
      <div ref={sentinelRef} class="infinite-scroll-sentinel" aria-hidden="true" />
      {loading && (
        <div class={`infinite-scroll-status ${compact ? 'is-compact' : ''}`}>
          <Loader2 size={14} class="spin" aria-hidden="true" />
          <span>{loadingText}</span>
        </div>
      )}
      {error && hasMore && !loading && (
        <div class={`infinite-scroll-status ${compact ? 'is-compact' : ''}`}>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            onClick={() => cbRef.current?.()}
          >
            加载失败，点击重试
          </button>
        </div>
      )}
      {!hasMore && !loading && endText && (
        <div class={`infinite-scroll-status is-end mono ${compact ? 'is-compact' : ''}`}>
          {endText}
        </div>
      )}
    </>
  );
}
