import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { Loader2, Inbox } from 'lucide-preact';
import { avatarTone, blobUrl, utf8SpansToCharSpans } from '../lib/api';

function prefersReducedMotion() {
  return (
    typeof window !== 'undefined' &&
    window.matchMedia &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches
  );
}

/**
 * 01 · Liquid Glass Lens SegmentedControl
 * Clean-room damped-spring physics for velocity-coupled squash & stretch
 * plus pointer-reactive frosted glass specular rim highlight.
 */
export function SegmentedControl({
  items,
  value,
  onChange,
  vertical = false,
  role = 'tablist',
  ariaLabel = '筛选',
  className = '',
}) {
  const trackRef = useRef(null);
  const lensRef = useRef(null);
  const btnRefs = useRef([]);
  const animRef = useRef(null);
  const physRef = useRef({ pos: 0, vel: 0, size: 0, initialized: false });

  const activeIdx = Math.max(
    0,
    items.findIndex((it) => it.value === value)
  );

  useLayoutEffect(() => {
    const track = trackRef.current;
    const lens = lensRef.current;
    const btn = btnRefs.current[activeIdx];
    if (!track || !lens || !btn) return;

    const targetPos = vertical ? btn.offsetTop : btn.offsetLeft;
    const targetSize = vertical ? btn.offsetHeight : btn.offsetWidth;
    const crossStart = vertical ? btn.offsetLeft : btn.offsetTop;
    const crossSize = vertical ? btn.offsetWidth : btn.offsetHeight;

    if (vertical) {
      lens.style.left = `${crossStart}px`;
      lens.style.width = `${crossSize}px`;
      lens.style.top = '0px';
      lens.style.height = `${targetSize}px`;
    } else {
      lens.style.top = `${crossStart}px`;
      lens.style.height = `${crossSize}px`;
      lens.style.left = '0px';
      lens.style.width = `${targetSize}px`;
    }

    const st = physRef.current;
    if (!st.initialized || prefersReducedMotion()) {
      st.pos = targetPos;
      st.vel = 0;
      st.size = targetSize;
      st.initialized = true;
      lens.style.transform = vertical
        ? `translate3d(0, ${targetPos}px, 0)`
        : `translate3d(${targetPos}px, 0, 0)`;
      return;
    }

    if (animRef.current) cancelAnimationFrame(animRef.current);

    // Snappy underdamped spring (~320ms settle) with velocity-coupled liquid squash/stretch.
    const stiffness = 340;
    const damping = 24;
    let lastTime = performance.now();

    const step = (now) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - lastTime) / 1000));
      lastTime = now;

      const force = (targetPos - st.pos) * stiffness;
      const accel = force - st.vel * damping;
      st.vel += accel * dt;
      st.pos += st.vel * dt;

      const speed = Math.min(1, Math.abs(st.vel) / 1400);
      const stretch = 1 + speed * 0.14;
      const squash = 1 - speed * 0.1;

      if (vertical) {
        lens.style.transform = `translate3d(0, ${st.pos.toFixed(2)}px, 0) scale(${squash.toFixed(
          3
        )}, ${stretch.toFixed(3)})`;
      } else {
        lens.style.transform = `translate3d(${st.pos.toFixed(2)}px, 0, 0) scale(${stretch.toFixed(
          3
        )}, ${squash.toFixed(3)})`;
      }

      if (Math.abs(targetPos - st.pos) < 0.25 && Math.abs(st.vel) < 2) {
        st.pos = targetPos;
        st.vel = 0;
        lens.style.transform = vertical
          ? `translate3d(0, ${targetPos}px, 0)`
          : `translate3d(${targetPos}px, 0, 0)`;
        animRef.current = null;
        return;
      }
      animRef.current = requestAnimationFrame(step);
    };

    animRef.current = requestAnimationFrame(step);
    return () => {
      if (animRef.current) cancelAnimationFrame(animRef.current);
    };
  }, [activeIdx, vertical, items.length]);

  const handlePointerMove = (e) => {
    const lens = lensRef.current;
    if (!lens) return;
    const rect = lens.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    const px = ((e.clientX - rect.left) / rect.width) * 100;
    const py = ((e.clientY - rect.top) / rect.height) * 100;
    lens.style.setProperty('--lens-px', `${Math.max(0, Math.min(100, px)).toFixed(1)}%`);
    lens.style.setProperty('--lens-py', `${Math.max(0, Math.min(100, py)).toFixed(1)}%`);
  };

  const itemRole = role === 'radiogroup' ? 'radio' : 'tab';

  return (
    <div
      ref={trackRef}
      role={role}
      aria-label={ariaLabel}
      onPointerMove={handlePointerMove}
      class={`seg-track ${vertical ? 'vertical' : ''} ${className}`}
    >
      <span ref={lensRef} class="lens" aria-hidden="true" />
      {items.map((it, i) => {
        const selected = it.value === value;
        const ariaProp =
          itemRole === 'radio'
            ? { 'aria-checked': String(selected) }
            : { 'aria-selected': String(selected) };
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
            onClick={() => onChange(it.value)}
          >
            <span>{it.label}</span>
            {it.count !== undefined && it.count !== null && (
              <span class="seg-count">{it.count}</span>
            )}
          </button>
        );
      })}
    </div>
  );
}

/**
 * 03 · Optical Specular Light-Beam Sheen Card
 * Pointer-tracked specular glow + single-pass beam sweep on hover.
 */
export function SheenCard({ as = 'button', className = '', onClick, children, ...rest }) {
  const Tag = as;
  const handleMove = (e) => {
    const rect = e.currentTarget.getBoundingClientRect();
    e.currentTarget.style.setProperty('--sheen-x', `${e.clientX - rect.left}px`);
    e.currentTarget.style.setProperty('--sheen-y', `${e.clientY - rect.top}px`);
  };
  return (
    <Tag
      type={as === 'button' ? 'button' : undefined}
      class={`sheen ${className}`}
      onPointerMove={handleMove}
      onClick={onClick}
      {...rest}
    >
      {children}
    </Tag>
  );
}

/**
 * 05 · Ink Highlight Text
 * Renders UTF-8 byte-offset spans (from Tantivy) or literal substring query highlights.
 */
export function HighlightText({ text, byteSpans = null, query = '' }) {
  const str = String(text || '');
  if (!str) return null;

  let spans = [];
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
  if (!spans.length) return str;

  const parts = [];
  let cursor = 0;
  spans.forEach(([s, e], i) => {
    if (s > cursor) parts.push(str.slice(cursor, s));
    parts.push(
      <mark key={`${s}-${e}-${i}`} class="wx-mark" style={{ animationDelay: `${i * 35}ms` }}>
        {str.slice(s, e)}
      </mark>
    );
    cursor = e;
  });
  if (cursor < str.length) parts.push(str.slice(cursor));
  return parts;
}

/**
 * 06 · Per-Digit Odometer Reel (rolls once on first mount)
 */
export function Odometer({ value }) {
  const [armed, setArmed] = useState(prefersReducedMotion);
  const formatted = Number(value || 0).toLocaleString('en-US');

  useEffect(() => {
    if (prefersReducedMotion()) {
      setArmed(true);
      return;
    }
    const id = requestAnimationFrame(() => setArmed(true));
    return () => cancelAnimationFrame(id);
  }, [value]);

  let digitIdx = 0;
  return (
    <span class="odo" aria-label={formatted}>
      {formatted.split('').map((ch, idx) => {
        if (ch >= '0' && ch <= '9') {
          const d = Number(ch);
          const delay = digitIdx++ * 28;
          return (
            <span key={idx} class="odo-digit" aria-hidden="true">
              <span
                class="odo-strip"
                style={{
                  transform: armed ? `translateY(${-d * 1.15}em)` : 'translateY(0)',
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
export function Avatar({ id, name, sha256, size = 40 }) {
  const [failed, setFailed] = useState(false);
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

const KIND_LABELS = {
  body: '正文',
  ocr: '图片文字',
  voice: '语音转写',
  forward: '合并转发',
  file: '文件名',
  recalled: '已撤回',
  note: '备注',
};

export function KindChip({ kind }) {
  if (!kind || kind === 'body') return null;
  const label = KIND_LABELS[kind] || kind;
  return <span class={`chip kind-${kind}`}>{label}</span>;
}

export function EmptyState({ icon: Icon = Inbox, text = '暂无', action = null }) {
  return (
    <div class="state-box">
      <Icon size={26} strokeWidth={1.6} aria-hidden="true" />
      <div style={{ fontSize: 'var(--fs-ui)', color: 'var(--muted)' }}>{text}</div>
      {action}
    </div>
  );
}

export function LoadingState({ text = '正在载入' }) {
  return (
    <div class="state-box">
      <Loader2 size={22} class="spin" aria-hidden="true" />
      <div style={{ fontSize: 'var(--fs-meta)' }}>{text}</div>
    </div>
  );
}
