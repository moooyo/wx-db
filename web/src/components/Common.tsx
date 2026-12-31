import { useEffect, useRef, useState, type ReactNode } from 'react';
import { blobUrl, utf8SpansToCharSpans } from '../lib/api';
import { Skeleton } from './Skeleton';

export type AvatarSize = 28 | 36 | 44 | 60;

const SIZE_CLASS: Record<AvatarSize, string> = {
  28: 's28',
  36: 's36',
  44: 's44',
  60: 's60',
};

/**
 * Contact/room avatar using `.avatar .s28/.s36/.s44/.s60` classes from `styles/app.css`.
 */
export function Avatar({
  id,
  name,
  sha256,
  size = 44,
  className = '',
}: {
  id?: string | number | null;
  name?: string | null;
  sha256?: string | null;
  size?: AvatarSize;
  className?: string;
}) {
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    setFailed(false);
  }, [sha256]);
  const ch = (String(name || id || '?').trim()[0] || '?').toUpperCase();
  const cls = `avatar ${SIZE_CLASS[size]}${className ? ` ${className}` : ''}`;

  if (sha256 && !failed) {
    return (
      <span className={cls}>
        <img
          src={blobUrl(sha256, { thumb: 240 })}
          alt=""
          loading="lazy"
          onError={() => setFailed(true)}
        />
      </span>
    );
  }
  return (
    <span className={cls} aria-hidden="true">
      {ch}
    </span>
  );
}

/**
 * Renders UTF-8 byte-offset spans (from Tantivy) or literal substring query highlights with `<mark>`.
 * When `windowLateHit` is enabled and the first match sits far into the text, trims the start with `…`.
 */
export function HighlightText({
  text,
  byteSpans = null,
  query = '',
  windowLateHit = false,
}: {
  text: string | null | undefined;
  byteSpans?: Array<[number, number]> | null;
  query?: string;
  windowLateHit?: boolean;
}) {
  const raw = String(text || '');
  if (!raw) return null;

  let spans: Array<[number, number]> = [];
  if (Array.isArray(byteSpans) && byteSpans.length > 0) {
    spans = utf8SpansToCharSpans(raw, byteSpans);
  } else if (query && query.trim()) {
    const terms = query
      .trim()
      .split(/\s+/)
      .map((t) => t.replace(/^"|"$/g, '').toLowerCase())
      .filter(Boolean);
    const low = raw.toLowerCase();
    for (const q of terms) {
      let idx = 0;
      while ((idx = low.indexOf(q, idx)) !== -1) {
        spans.push([idx, idx + q.length]);
        idx += q.length;
      }
    }
    spans.sort((a, b) => a[0] - b[0]);
    const merged: Array<[number, number]> = [];
    for (const sp of spans) {
      const prev = merged[merged.length - 1];
      if (prev && sp[0] <= prev[1]) {
        prev[1] = Math.max(prev[1], sp[1]);
      } else {
        merged.push([sp[0], sp[1]]);
      }
    }
    spans = merged;
  }

  if (!spans.length) return <>{raw}</>;

  let offset = 0;
  let prefix = '';
  if (windowLateHit && spans[0][0] > 28) {
    offset = Math.max(0, spans[0][0] - 14);
    prefix = '…';
  }
  const str = offset > 0 ? raw.slice(offset) : raw;

  const parts: ReactNode[] = [];
  if (prefix) parts.push(prefix);
  let cursor = 0;
  spans.forEach(([s0, e0], i) => {
    const s = Math.max(0, s0 - offset);
    const e = Math.max(0, e0 - offset);
    if (e <= cursor || s >= str.length) return;
    if (s > cursor) parts.push(str.slice(cursor, s));
    parts.push(<mark key={`${s}-${e}-${i}`}>{str.slice(s, e)}</mark>);
    cursor = e;
  });
  if (cursor < str.length) parts.push(str.slice(cursor));
  return <>{parts}</>;
}

export const ARTICLE_STATE_CHIP: Record<string, { label: string; cls: string }> = {
  pending: { label: '待抓取', cls: 'chip' },
  partial: { label: '缺图', cls: 'chip warn' },
  blocked: { label: '被拦截', cls: 'chip warn' },
  failed: { label: '抓取失败', cls: 'chip danger' },
  deleted: { label: '已删除', cls: 'chip' },
};

export const KIND_LABELS: Record<string, string> = {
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
  return <span className="chip">{KIND_LABELS[kind] || kind}</span>;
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

/**
 * Infinite scroll sentinel + `<Skeleton kind="more">` footer.
 * Never auto-retries when `error` or `offline` is true; user clicks "重试" instead.
 */
export function InfiniteSentinel({
  hasMore = false,
  loading = false,
  error = false,
  offline = false,
  cursor = null,
  onLoadMore,
  endText = '',
  margin = 320,
}: {
  hasMore?: boolean;
  loading?: boolean;
  error?: boolean;
  offline?: boolean;
  cursor?: string | number | null;
  onLoadMore: () => void;
  endText?: string;
  margin?: number;
}) {
  const sentinelRef = useRef<HTMLDivElement>(null);
  const cbRef = useRef(onLoadMore);
  cbRef.current = onLoadMore;
  const showFail = Boolean(hasMore && (error || offline) && !loading);
  const active = Boolean(hasMore) && !loading && !error && !offline;

  useEffect(() => {
    const el = sentinelRef.current;
    if (!active || !el) return;
    const root = findScrollParent(el);

    const checkNearBottom = () => {
      if (!el.isConnected) return;
      if (root) {
        if (root.scrollHeight - root.scrollTop - root.clientHeight < margin) {
          cbRef.current();
        }
      } else {
        const rect = el.getBoundingClientRect();
        if (rect.top <= window.innerHeight + margin) {
          cbRef.current();
        }
      }
    };

    let io: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== 'undefined') {
      io = new IntersectionObserver(
        (entries) => {
          if (entries.some((e) => e.isIntersecting)) cbRef.current();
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
      <div ref={sentinelRef} aria-hidden="true" style={{ height: 1 }} />
      {loading && <Skeleton kind="more" />}
      {showFail && <Skeleton kind="more" fail={() => cbRef.current()} />}
      {!hasMore && !loading && endText && <p className="sys">{endText}</p>}
    </>
  );
}
