import type { ComponentChildren, JSX } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { Loader2, Inbox, type LucideIcon } from 'lucide-preact';
import { avatarTone, blobUrl, prefersReducedMotion, utf8SpansToCharSpans } from '../lib/api';

export type IconComponent = LucideIcon;

export interface SegmentedItem<T extends string = string> {
  value: T;
  label: string;
  count?: number | string | null;
  Icon?: IconComponent;
}

export interface SegmentedControlProps<T extends string = string> {
  items: SegmentedItem<T>[];
  value: T;
  onChange: (value: T) => void;
  vertical?: boolean;
  pill?: boolean;
  role?: 'tablist' | 'radiogroup';
  ariaLabel?: string;
  className?: string;
}

/**
 * 01 · Spring-Physics Segmented Capsule
 * - Underdamped spring gel physics (~620ms) + pointer press swell + live drag-to-scrub
 * - Hardware-accelerated CSS backdrop glass without WebGL2 / SVG displacement overhead
 */
export function SegmentedControl<T extends string = string>({
  items,
  value,
  onChange,
  vertical = false,
  pill = true,
  role = 'tablist',
  ariaLabel = '筛选',
  className = '',
}: SegmentedControlProps<T>) {
  const trackRef = useRef<HTMLDivElement>(null);
  const lensRef = useRef<HTMLSpanElement>(null);
  const btnRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const animRef = useRef<number | null>(null);
  const specRafRef = useRef<number | null>(null);
  const cachedTrackRectRef = useRef<DOMRect | null>(null);
  const pointerRef = useRef({ mx: 0, my: 0, clientX: 0, clientY: 0 });
  const dragRef = useRef<{
    active: boolean;
    pointerId: number | null;
    startX: number;
    startY: number;
    moved: boolean;
  }>({ active: false, pointerId: null, startX: 0, startY: 0, moved: false });
  const physRef = useRef({
    pos: 0,
    vel: 0,
    targetPos: 0,
    size: 0,
    targetSize: 0,
    crossStart: 4,
    crossSize: 34,
    swell: 1,
    targetSwell: 1,
    initialized: false,
  });

  const activeIdx = Math.max(
    0,
    items.findIndex((it) => it.value === value)
  );

  useEffect(() => {
    return () => {
      if (specRafRef.current) cancelAnimationFrame(specRafRef.current);
    };
  }, []);

  const startPhysics = () => {
    const lens = lensRef.current;
    if (!lens) return;
    if (animRef.current) return;

    const st = physRef.current;
    if (prefersReducedMotion()) {
      st.pos = st.targetPos;
      st.size = st.targetSize;
      st.swell = 1;
      st.vel = 0;
      if (vertical) {
        lens.style.height = `${st.size}px`;
        lens.style.transform = `translate3d(0, ${st.pos}px, 0)`;
      } else {
        lens.style.width = `${st.size}px`;
        lens.style.transform = `translate3d(${st.pos}px, 0, 0)`;
      }
      return;
    }

    const stiffness = 195;
    const damping = 15.2;
    let lastTime = performance.now();

    const step = (now: number) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - lastTime) / 1000));
      lastTime = now;

      const force = (st.targetPos - st.pos) * stiffness;
      const accel = force - st.vel * damping;
      st.vel += accel * dt;
      st.pos += st.vel * dt;
      st.size += (st.targetSize - st.size) * Math.min(1, dt * 16);
      st.swell += (st.targetSwell - st.swell) * Math.min(1, dt * 18);

      const speed = Math.min(1, Math.abs(st.vel) / 920);
      const stretch = (1 + speed * 0.19) * st.swell;
      const squash = (1 - speed * 0.12) * st.swell;

      if (vertical) {
        lens.style.height = `${st.size.toFixed(2)}px`;
        lens.style.transform = `translate3d(0, ${st.pos.toFixed(2)}px, 0) scale(${squash.toFixed(
          4
        )}, ${stretch.toFixed(4)})`;
      } else {
        lens.style.width = `${st.size.toFixed(2)}px`;
        lens.style.transform = `translate3d(${st.pos.toFixed(2)}px, 0, 0) scale(${stretch.toFixed(
          4
        )}, ${squash.toFixed(4)})`;
      }

      const settled =
        Math.abs(st.targetPos - st.pos) < 0.15 &&
        Math.abs(st.vel) < 1.2 &&
        Math.abs(st.targetSize - st.size) < 0.2 &&
        Math.abs(st.targetSwell - st.swell) < 0.003 &&
        !dragRef.current.active;

      if (settled) {
        st.pos = st.targetPos;
        st.size = st.targetSize;
        st.swell = st.targetSwell;
        st.vel = 0;
        if (vertical) {
          lens.style.height = `${st.size}px`;
          lens.style.transform = `translate3d(0, ${st.pos}px, 0)`;
        } else {
          lens.style.width = `${st.size}px`;
          lens.style.transform = `translate3d(${st.pos}px, 0, 0)`;
        }
        animRef.current = null;
        return;
      }
      animRef.current = requestAnimationFrame(step);
    };

    animRef.current = requestAnimationFrame(step);
  };

  const itemsSig = items.map((it) => `${it.value}:${it.label}:${it.count ?? ''}`).join('|');
  const prevActiveIdxRef = useRef(activeIdx);

  const syncLens = (animate: boolean) => {
    const track = trackRef.current;
    const lens = lensRef.current;
    const btn = btnRefs.current[activeIdx];
    if (!track || !lens || !btn) return;
    cachedTrackRectRef.current = null;

    const targetPos = vertical ? btn.offsetTop : btn.offsetLeft;
    const targetSize = vertical ? btn.offsetHeight : btn.offsetWidth;
    const crossStart = vertical ? btn.offsetLeft : btn.offsetTop;
    const crossSize = vertical ? btn.offsetWidth : btn.offsetHeight;

    const st = physRef.current;
    st.crossStart = crossStart;
    st.crossSize = crossSize;

    if (vertical) {
      lens.style.left = `${crossStart}px`;
      lens.style.width = `${crossSize}px`;
      lens.style.top = '0px';
    } else {
      lens.style.top = `${crossStart}px`;
      lens.style.height = `${crossSize}px`;
      lens.style.left = '0px';
    }

    st.targetPos = targetPos;
    st.targetSize = targetSize;

    if (!st.initialized || !animate || prefersReducedMotion()) {
      st.pos = targetPos;
      st.size = targetSize;
      st.vel = 0;
      st.initialized = true;
      if (animRef.current) {
        cancelAnimationFrame(animRef.current);
        animRef.current = null;
      }
      if (vertical) {
        lens.style.height = `${targetSize}px`;
        lens.style.transform = `translate3d(0, ${targetPos}px, 0)`;
      } else {
        lens.style.width = `${targetSize}px`;
        lens.style.transform = `translate3d(${targetPos}px, 0, 0)`;
      }
      return;
    }

    startPhysics();
  };

  const syncLensRef = useRef(syncLens);
  syncLensRef.current = syncLens;

  useLayoutEffect(() => {
    const activeChanged = prevActiveIdxRef.current !== activeIdx;
    prevActiveIdxRef.current = activeIdx;
    syncLens(activeChanged);
  }, [activeIdx, vertical, itemsSig]);

  useEffect(() => {
    const track = trackRef.current;
    if (!track || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (!dragRef.current.active) syncLensRef.current(false);
    });
    ro.observe(track);
    return () => ro.disconnect();
  }, []);

  useEffect(() => {
    return () => {
      if (animRef.current) cancelAnimationFrame(animRef.current);
    };
  }, []);

  const flushSpecular = () => {
    specRafRef.current = null;
    const lens = lensRef.current;
    const track = trackRef.current;
    if (!track || !lens) return;
    const tr = cachedTrackRectRef.current || track.getBoundingClientRect();
    cachedTrackRectRef.current = tr;
    const { clientX, clientY } = pointerRef.current;
    pointerRef.current.mx = clientX - tr.left;
    pointerRef.current.my = clientY - tr.top;

    const st = physRef.current;
    const lx = vertical ? st.crossStart : st.pos;
    const ly = vertical ? st.pos : st.crossStart;
    const lw = vertical ? st.crossSize : st.size;
    const lh = vertical ? st.size : st.crossSize;
    if (lw > 0 && lh > 0) {
      const px = ((pointerRef.current.mx - lx) / lw) * 100;
      const py = ((pointerRef.current.my - ly) / lh) * 100;
      lens.style.setProperty('--lens-px', `${Math.max(0, Math.min(100, px)).toFixed(1)}%`);
      lens.style.setProperty('--lens-py', `${Math.max(0, Math.min(100, py)).toFixed(1)}%`);
    }
  };

  const updateSpecular = (clientX: number, clientY: number) => {
    pointerRef.current.clientX = clientX;
    pointerRef.current.clientY = clientY;
    if (!specRafRef.current) {
      specRafRef.current = requestAnimationFrame(flushSpecular);
    }
  };

  const findNearestIndex = (clientX: number, clientY: number): number => {
    let bestIdx = activeIdx;
    let bestDist = Infinity;
    btnRefs.current.forEach((b, i) => {
      if (!b || i >= items.length) return;
      const r = b.getBoundingClientRect();
      const center = vertical ? r.top + r.height / 2 : r.left + r.width / 2;
      const coord = vertical ? clientY : clientX;
      const d = Math.abs(coord - center);
      if (d < bestDist) {
        bestDist = d;
        bestIdx = i;
      }
    });
    return bestIdx;
  };

  const handlePointerDown = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    dragRef.current = {
      active: true,
      pointerId: e.pointerId,
      startX: e.clientX,
      startY: e.clientY,
      moved: false,
    };
    physRef.current.targetSwell = 1.055;
    lensRef.current?.classList.add('is-active-drag');
    updateSpecular(e.clientX, e.clientY);
    startPhysics();
  };

  const handlePointerMove = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    updateSpecular(e.clientX, e.clientY);
    const dg = dragRef.current;
    if (!dg.active) return;

    const dist = Math.hypot(e.clientX - dg.startX, e.clientY - dg.startY);
    if (dist > 6) {
      dg.moved = true;
      const track = trackRef.current;
      const st = physRef.current;
      if (track) {
        const tr = track.getBoundingClientRect();
        const pad = 4;
        const maxPos = (vertical ? tr.height : tr.width) - st.size - pad;
        const raw = (vertical ? e.clientY - tr.top : e.clientX - tr.left) - st.size / 2;
        st.targetPos = Math.max(pad, Math.min(maxPos, raw));
        startPhysics();
      }
    }
  };

  const finishDrag = (e: JSX.TargetedPointerEvent<HTMLDivElement>) => {
    cachedTrackRectRef.current = null;
    const dg = dragRef.current;
    if (!dg.active) return;
    dg.active = false;
    physRef.current.targetSwell = 1;
    lensRef.current?.classList.remove('is-active-drag');

    if (dg.moved) {
      const idx = findNearestIndex(e.clientX, e.clientY);
      const targetItem = items[idx];
      if (targetItem && targetItem.value !== value) {
        onChange(targetItem.value);
      } else {
        const btn = btnRefs.current[activeIdx];
        if (btn) physRef.current.targetPos = vertical ? btn.offsetTop : btn.offsetLeft;
      }
    }
    startPhysics();
  };

  const itemRole = role === 'radiogroup' ? 'radio' : 'tab';
  const isCapsule = pill && !vertical;

  return (
    <div
      ref={trackRef}
      role={role}
      aria-label={ariaLabel}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerUp={finishDrag}
      onPointerCancel={finishDrag}
      onPointerLeave={finishDrag}
      class={`seg-track ${vertical ? 'vertical' : ''} ${isCapsule ? 'capsule' : ''} ${className}`}
    >
      <span ref={lensRef} class="lens" aria-hidden="true" />
      {items.map((it, i) => {
        const selected = it.value === value;
        const ItemIcon = it.Icon;
        const ariaProp =
          itemRole === 'radio'
            ? { 'aria-checked': selected }
            : { 'aria-selected': selected };
        return (
          <button
            key={it.value}
            ref={(el) => {
              btnRefs.current[i] = el;
            }}
            type="button"
            role={itemRole}
            {...ariaProp}
            class="seg-btn"
            onClick={() => {
              if (!dragRef.current.moved) onChange(it.value);
            }}
          >
            {ItemIcon && <ItemIcon size={14} strokeWidth={2} aria-hidden="true" />}
            <span>{it.label}</span>
            {it.count !== undefined && it.count !== null && (
              <span class="seg-count">
                {typeof it.count === 'number' ? it.count.toLocaleString('en-US') : it.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

export interface SheenCardProps {
  as?: 'button' | 'div' | 'a';
  className?: string;
  onClick?: (e: JSX.TargetedMouseEvent<HTMLElement>) => void;
  onMouseEnter?: (e: JSX.TargetedMouseEvent<HTMLElement>) => void;
  onMouseLeave?: (e: JSX.TargetedMouseEvent<HTMLElement>) => void;
  children?: ComponentChildren;
  style?: JSX.CSSProperties;
  title?: string;
  ariaLabel?: string;
  href?: string;
  target?: string;
  rel?: string;
}

/**
 * 03 · Optical Specular Light-Beam Sheen Card
 * Pointer-tracked prismatic surface reflection + dual-band optical sweep + subtle 3D specular tilt.
 */
export function SheenCard({
  as = 'button',
  className = '',
  onClick,
  onMouseEnter,
  onMouseLeave,
  children,
  style,
  title,
  ariaLabel,
  href,
  target,
  rel,
}: SheenCardProps) {
  const rectRef = useRef<DOMRect | null>(null);
  const rafRef = useRef<number | null>(null);
  const ptRef = useRef<{ el: HTMLElement | null; x: number; y: number }>({ el: null, x: 0, y: 0 });

  useEffect(() => {
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
    };
  }, []);

  const handleEnter = (e: JSX.TargetedPointerEvent<HTMLElement>) => {
    rectRef.current = e.currentTarget.getBoundingClientRect();
  };

  const handleMove = (e: JSX.TargetedPointerEvent<HTMLElement>) => {
    ptRef.current.el = e.currentTarget;
    ptRef.current.x = e.clientX;
    ptRef.current.y = e.clientY;
    if (rafRef.current) return;
    rafRef.current = requestAnimationFrame(() => {
      rafRef.current = null;
      const { el, x: cx, y: cy } = ptRef.current;
      if (!el) return;
      const rect = rectRef.current || el.getBoundingClientRect();
      rectRef.current = rect;
      const x = cx - rect.left;
      const y = cy - rect.top;
      el.style.setProperty('--sheen-x', `${x.toFixed(1)}px`);
      el.style.setProperty('--sheen-y', `${y.toFixed(1)}px`);
      if (!prefersReducedMotion() && rect.width > 0 && rect.height > 0) {
        const rx = ((0.5 - y / rect.height) * 3.8).toFixed(2);
        const ry = ((x / rect.width - 0.5) * 3.8).toFixed(2);
        el.style.transform = `perspective(700px) translateY(-2px) rotateX(${rx}deg) rotateY(${ry}deg)`;
      }
    });
  };

  const handleLeave = (e: JSX.TargetedPointerEvent<HTMLElement>) => {
    rectRef.current = null;
    if (rafRef.current) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = null;
    }
    e.currentTarget.style.transform = '';
  };

  const common = {
    class: `sheen ${className}`,
    style,
    title,
    'aria-label': ariaLabel,
    onPointerEnter: handleEnter,
    onPointerMove: handleMove,
    onPointerLeave: handleLeave,
    onMouseEnter,
    onMouseLeave,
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
 * 05 · Ink Highlight Text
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
    parts.push(
      <mark key={`${s}-${e}-${i}`} class="wx-mark" style={{ animationDelay: `${i * 55}ms` }}>
        {str.slice(s, e)}
      </mark>
    );
    cursor = e;
  });
  if (cursor < str.length) parts.push(str.slice(cursor));
  return <>{parts}</>;
}

/**
 * 06 · Masked Per-Digit Odometer Reel (high digit settles first, low digit last)
 */
export function Odometer({ value }: { value: number | null | undefined }) {
  const [armed, setArmed] = useState(prefersReducedMotion);
  const formatted = Number(value || 0).toLocaleString('en-US');

  useEffect(() => {
    if (prefersReducedMotion()) {
      setArmed(true);
      return;
    }
    const id = requestAnimationFrame(() => requestAnimationFrame(() => setArmed(true)));
    return () => cancelAnimationFrame(id);
  }, [value]);

  let digitIdx = 0;
  return (
    <span class="odo" aria-label={formatted}>
      {formatted.split('').map((ch, idx) => {
        if (ch >= '0' && ch <= '9') {
          const d = Number(ch);
          const delay = digitIdx++ * 65;
          return (
            <span key={idx} class="odo-digit" aria-hidden="true">
              <span
                class="odo-strip"
                style={{
                  transform: armed ? `translateY(${-d * 1.2}em)` : 'translateY(0)',
                  transitionDelay: `${delay}ms`,
                }}
              >
                {[0, 1, 2, 3, 4, 5, 6, 7, 8, 9].map((n) => (
                  <span key={n}>{n}</span>
                ))}
              </span>
            </span>
          );
        }
        return (
          <span key={idx} class="odo-sep" aria-hidden="true">
            {ch}
          </span>
        );
      })}
    </span>
  );
}

/**
 * Squircle Avatar (12px radius, /blob/{sha}?thumb=240 or 1-char initial with tone 0..4)
 */
export function Avatar({
  id,
  name,
  sha256,
  size = 40,
}: {
  id?: string | number | null;
  name?: string | null;
  sha256?: string | null;
  size?: number;
}) {
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    setFailed(false);
  }, [sha256]);
  const tone = avatarTone(id || name);
  const ch = (String(name || id || '?').trim()[0] || '?').toUpperCase();
  const radius = size <= 30 ? 9 : 12;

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
        fontSize: `${Math.max(12, Math.round(size * 0.4))}px`,
      }}
      aria-hidden="true"
    >
      {ch}
    </span>
  );
}

export const ARTICLE_STATE_CHIP: Record<string, { label: string; cls: string }> = {
  complete: { label: '已离线', cls: 'jade' },
  pending: { label: '待抓取', cls: 'warn' },
  partial: { label: '部分保存', cls: 'warn' },
  blocked: { label: '被拦截', cls: 'danger' },
  failed: { label: '抓取失败', cls: 'danger' },
  deleted: { label: '已删除', cls: 'kind-recalled' },
};

const KIND_LABELS: Record<string, string> = {
  body: '正文',
  ocr: '图片文字',
  voice: '语音转写',
  forward: '合并转发',
  file: '文件名',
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
    <div class="state-box">
      <Icon size={26} strokeWidth={1.6} aria-hidden="true" />
      <div style={{ fontSize: 'var(--fs-ui)', color: 'var(--muted)' }}>{text}</div>
      {action}
    </div>
  );
}

export function LoadingState({ text = '正在载入' }: { text?: string }) {
  return (
    <div class="state-box">
      <Loader2 size={22} class="spin" aria-hidden="true" />
      <div style={{ fontSize: 'var(--fs-meta)' }}>{text}</div>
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

/**
 * Reusable infinite-scroll sentinel + status footer.
 * Automatically binds to the nearest scrollable ancestor and auto-chains pages if needed.
 */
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
          if (entries.some((e) => e.isIntersecting)) {
            cbRef.current?.();
          }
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
      if (io) io.disconnect();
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
            class="btn btn-secondary btn-sm press"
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
