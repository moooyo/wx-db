import type { ComponentChildren } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { X } from 'lucide-preact';
import type { AnchorRect } from '../../lib/ui-types';

export interface PopoverProps {
  anchorRect: AnchorRect | null;
  onClose: () => void;
  title?: string;
  children?: ComponentChildren;
  width?: number;
}

export function Popover({ anchorRect, onClose, title, children, width = 340 }: PopoverProps) {
  const ref = useRef<HTMLDivElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: 16, top: 16, maxHeight: 560 });

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !anchorRect) return;

    const reposition = () => {
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const margin = 16;
      const pw = Math.min(width, vw - margin * 2);
      const availMax = Math.max(240, vh - margin * 2);

      const first = el.firstElementChild as HTMLElement | null;
      const headH = first?.classList?.contains('popover-head') ? first.offsetHeight : 0;
      const bodyScrollH = bodyRef.current ? bodyRef.current.scrollHeight : 320;
      const naturalH = Math.min(availMax, headH + bodyScrollH + 2);

      let left = anchorRect.right + 10;
      if (left + pw > vw - margin) left = anchorRect.left - pw - 10;
      if (left < margin) left = Math.max(margin, Math.min(vw - pw - margin, anchorRect.left));

      let top = anchorRect.top;
      if (top + naturalH > vh - margin) {
        top = Math.max(margin, vh - naturalH - margin);
      }
      if (top < margin) top = margin;

      const maxHeight = Math.max(200, vh - top - margin);
      setPos((prev) =>
        prev.left === left && prev.top === top && prev.maxHeight === maxHeight
          ? prev
          : { left, top, maxHeight }
      );
    };

    reposition();
    window.addEventListener('resize', reposition);
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined' && bodyRef.current) {
      ro = new ResizeObserver(reposition);
      ro.observe(bodyRef.current);
      if (bodyRef.current.firstElementChild) {
        ro.observe(bodyRef.current.firstElementChild);
      }
    }
    return () => {
      window.removeEventListener('resize', reposition);
      ro?.disconnect();
    };
  }, [anchorRect, width, title]);

  useEffect(() => {
    const prevFocus = document.activeElement as HTMLElement | null;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && typeof prevFocus.focus === 'function') prevFocus.focus();
    };
  }, [onClose]);

  return (
    <>
      <div class="popover-backdrop" onClick={onClose} />
      <div
        ref={ref}
        role="dialog"
        aria-label={title || '详情'}
        class="popover pop-in"
        style={{
          left: `${pos.left}px`,
          top: `${pos.top}px`,
          width: `${width}px`,
          maxHeight: `${pos.maxHeight}px`,
        }}
      >
        {title && (
          <div class="popover-head">
            <strong class="truncate" style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>
              {title}
            </strong>
            <button type="button" class="icon-btn" aria-label="关闭" onClick={onClose}>
              <X size={16} aria-hidden="true" />
            </button>
          </div>
        )}
        <div ref={bodyRef} class={`popover-body ${title ? 'has-head' : ''}`}>
          <div>{children}</div>
        </div>
      </div>
    </>
  );
}

export interface DrawerProps {
  title: string;
  subtitle?: string;
  onClose: () => void;
  footer?: ComponentChildren;
  children?: ComponentChildren;
  width?: number;
}

export function Drawer({ title, subtitle, onClose, footer, children, width }: DrawerProps) {
  useEffect(() => {
    const prevFocus = document.activeElement as HTMLElement | null;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && typeof prevFocus.focus === 'function') prevFocus.focus();
    };
  }, [onClose]);

  return (
    <div
      class="scrim scrim-in"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={title}
        class="drawer drawer-in"
        style={width ? { width: `min(${width}px, 100vw)` } : undefined}
      >
        <div class="drawer-head">
          <div style={{ minWidth: 0 }}>
            <h2 class="truncate">{title}</h2>
            {subtitle && (
              <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginTop: '2px' }}>
                {subtitle}
              </div>
            )}
          </div>
          <button type="button" class="icon-btn" aria-label="关闭抽屉" onClick={onClose}>
            <X size={18} aria-hidden="true" />
          </button>
        </div>
        <div class="drawer-body">{children}</div>
        {footer && <div class="drawer-foot">{footer}</div>}
      </div>
    </div>
  );
}
