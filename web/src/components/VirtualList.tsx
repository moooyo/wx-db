import type { ComponentChildren, RefObject } from 'preact';
import { useEffect, useState } from 'preact/hooks';

export interface VirtualSliceProps<T> {
  items: T[];
  scrollRef: RefObject<HTMLElement>;
  rowHeight?: number;
  overscan?: number;
  threshold?: number;
  renderItem: (item: T, index: number) => ComponentChildren;
}

/**
 * Lightweight fixed-row virtualizer attached to an existing scroll container ref.
 * Activates automatically once `items.length > threshold` so small lists incur zero spacer overhead
 * while 1,000+ room sidebars keep DOM node count constant (~25 visible rows).
 */
export function VirtualSlice<T>({
  items,
  scrollRef,
  rowHeight = 62,
  overscan = 8,
  threshold = 80,
  renderItem,
}: VirtualSliceProps<T>) {
  const active = items.length > threshold;
  const [range, setRange] = useState({ start: 0, end: Math.min(items.length, 40) });

  useEffect(() => {
    if (!active) return;
    const el = scrollRef?.current;
    if (!el) return;

    let rafId: number | null = null;
    const measure = () => {
      rafId = null;
      const scrollTop = el.scrollTop || 0;
      const viewH = el.clientHeight || 640;
      const start = Math.max(0, Math.floor(scrollTop / rowHeight) - overscan);
      const visibleCount = Math.ceil(viewH / rowHeight) + overscan * 2;
      const end = Math.min(items.length, start + visibleCount);
      setRange((prev) => (prev.start === start && prev.end === end ? prev : { start, end }));
    };

    const schedule = () => {
      if (rafId == null) rafId = requestAnimationFrame(measure);
    };

    measure();
    el.addEventListener('scroll', schedule, { passive: true });
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(schedule);
      ro.observe(el);
    }
    return () => {
      el.removeEventListener('scroll', schedule);
      if (ro) ro.disconnect();
      if (rafId != null) cancelAnimationFrame(rafId);
    };
  }, [active, scrollRef, items.length, rowHeight, overscan]);

  if (!active) {
    return <>{items.map((item, idx) => renderItem(item, idx))}</>;
  }

  const start = Math.min(range.start, items.length);
  const end = Math.min(Math.max(range.end, start), items.length);
  const topPad = start * rowHeight;
  const bottomPad = Math.max(0, (items.length - end) * rowHeight);

  return (
    <>
      {topPad > 0 && <div style={{ height: `${topPad}px`, flexShrink: 0 }} aria-hidden="true" />}
      {items.slice(start, end).map((item, offset) => renderItem(item, start + offset))}
      {bottomPad > 0 && (
        <div style={{ height: `${bottomPad}px`, flexShrink: 0 }} aria-hidden="true" />
      )}
    </>
  );
}
