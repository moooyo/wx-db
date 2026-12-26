import type { ComponentChildren } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import type { AnchorRect } from '../../lib/ui-types';

export interface PopoverProps {
  anchorRect: AnchorRect | null;
  onClose: () => void;
  ariaLabel?: string;
  /** Optional placement bias: 'side' (default: right then left) or 'below' (under trigger) or 'center' (modal). */
  placement?: 'side' | 'below' | 'center';
  /** Darken backdrop (only for Article `.mhtml` import modal per spec). */
  dimBackdrop?: boolean;
  /** Reserve height for expandable content (e.g. `<details>`) so expanding grows downward without shifting top. */
  reserveHeight?: number;
  className?: string;
  children?: ComponentChildren;
  width?: number;
}

/**
 * Floating Liquid Glass Popover — no title bar, no close button, opens beside trigger
 * with 14px viewport margin, dismisses on outside click or Escape, and restores focus.
 */
export function Popover({
  anchorRect,
  onClose,
  ariaLabel = '浮层',
  placement = 'side',
  dimBackdrop = false,
  reserveHeight,
  className = '',
  children,
  width = 320,
}: PopoverProps) {
  const ref = useRef<HTMLDivElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: 14, top: 14, maxHeight: 560, origin: 'top left' });

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;

    const reposition = () => {
      const host = (el.offsetParent as HTMLElement | null) || document.documentElement;
      const hostRect = host.getBoundingClientRect();
      const vw = host.clientWidth || hostRect.width || window.innerWidth;
      const vh = host.clientHeight || hostRect.height || window.innerHeight;
      const margin = 14;
      const pw = Math.min(width, vw - margin * 2);
      const availMax = Math.max(200, vh - margin * 2);
      const bodyScrollH = bodyRef.current ? bodyRef.current.scrollHeight : 280;
      const naturalH = Math.min(
        availMax,
        Math.max(bodyScrollH + 2, reserveHeight ?? 0)
      );

      if (placement === 'center' || !anchorRect) {
        const left = Math.max(margin, Math.round((vw - pw) / 2));
        const top = Math.max(margin, Math.round((vh - naturalH) / 2));
        setPos({ left, top, maxHeight: availMax, origin: 'center center' });
        return;
      }

      const rel = {
        left: anchorRect.left - hostRect.left,
        right: anchorRect.right - hostRect.left,
        top: anchorRect.top - hostRect.top,
        bottom: anchorRect.bottom - hostRect.top,
      };

      let left: number;
      let top: number;
      let origin = 'top left';

      if (placement === 'below') {
        left = rel.left;
        if (left + pw > vw - margin) {
          left = rel.right - pw;
          origin = 'top right';
        }
        left = Math.max(margin, Math.min(vw - pw - margin, left));
        top = rel.bottom + 8;
        if (top + naturalH > vh - margin) {
          top = Math.max(margin, rel.top - naturalH - 8);
          origin = origin.replace('top', 'bottom');
        }
      } else {
        // Side placement: keep inside <main> bounds when anchor is in main column, and clear top floating header
        const mainEl = host.querySelector<HTMLElement>('.main') || document.querySelector<HTMLElement>('.main');
        const mainRaw = mainEl ? mainEl.getBoundingClientRect() : null;
        const mainRect = mainRaw
          ? {
              left: mainRaw.left - hostRect.left,
              right: mainRaw.right - hostRect.left,
            }
          : null;
        const inMain =
          mainRect &&
          rel.left >= mainRect.left - 8 &&
          rel.right <= mainRect.right + 8;
        const boundLeft = inMain ? Math.max(margin, mainRect.left + 12) : margin;
        const boundRight = inMain ? Math.min(vw - margin, mainRect.right - 12) : vw - margin;
        const topSafe = inMain ? 72 : margin;

        left = rel.right + 10;
        origin = 'left top';
        if (left + pw > boundRight) {
          if (rel.left - pw - 10 >= boundLeft) {
            left = rel.left - pw - 10;
            origin = 'right top';
          } else if (rel.right + 10 + pw <= vw - margin) {
            left = rel.right + 10;
            origin = 'left top';
          } else {
            left = Math.max(margin, Math.min(vw - pw - margin, rel.left));
            origin = 'center top';
          }
        }
        top = Math.max(topSafe, rel.top);
        if (top + naturalH > vh - margin) {
          top = Math.max(topSafe, vh - naturalH - margin);
        }
      }

      const maxHeight = Math.max(180, vh - top - margin);
      setPos((prev) =>
        prev.left === left &&
        prev.top === top &&
        prev.maxHeight === maxHeight &&
        prev.origin === origin
          ? prev
          : { left, top, maxHeight, origin }
      );
    };

    reposition();
    window.addEventListener('resize', reposition);
    let ro: ResizeObserver | null = null;
    if (!reserveHeight && typeof ResizeObserver !== 'undefined' && bodyRef.current) {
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
  }, [anchorRect, width, placement, reserveHeight]);

  useEffect(() => {
    const prevFocus = document.activeElement as HTMLElement | null;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.stopPropagation();
        onClose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && prevFocus.isConnected && typeof prevFocus.focus === 'function') {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, [onClose]);

  return (
    <>
      <div class={`veil ${dimBackdrop ? 'dim' : ''}`} onClick={onClose} />
      <div
        ref={ref}
        role="dialog"
        aria-label={ariaLabel}
        class={`popover sheet-pop pop-in ${className}`}
        style={{
          left: `${pos.left}px`,
          top: `${pos.top}px`,
          width: `min(${width}px, calc(100% - 28px))`,
          maxHeight: `${pos.maxHeight}px`,
          transformOrigin: pos.origin,
        }}
      >
        <div ref={bodyRef} class="popover-body">
          <div>{children}</div>
        </div>
      </div>
    </>
  );
}

export interface ContextMenuItem {
  label: string;
  onSelect: () => void;
  danger?: boolean;
}

export interface ContextMenuProps {
  anchorRect: AnchorRect;
  items: ContextMenuItem[];
  onClose: () => void;
  width?: number;
  gap?: number;
  className?: string;
}

/** Compact floating glass action menu (right-click on rooms, message `...` menu, ledger export). */
export function ContextMenu({
  anchorRect,
  items,
  onClose,
  width = 184,
  gap = 6,
  className = '',
}: ContextMenuProps) {
  const menuRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ left: 14, top: 14, origin: 'top left' });

  useLayoutEffect(() => {
    const el = menuRef.current;
    const host = (el?.offsetParent as HTMLElement | null) || document.documentElement;
    const hostRect = host.getBoundingClientRect();
    const vw = host.clientWidth || hostRect.width || window.innerWidth;
    const vh = host.clientHeight || hostRect.height || window.innerHeight;
    const margin = 14;
    const mh = items.length * 36 + 14;
    const mw = Math.min(width, vw - margin * 2);

    const relLeft = anchorRect.left - hostRect.left;
    const relRight = anchorRect.right - hostRect.left;
    const relTop = anchorRect.top - hostRect.top;
    const relBottom = anchorRect.bottom - hostRect.top;

    let left = relLeft;
    let origin = 'top left';
    if (left + mw > vw - margin) {
      left = Math.max(margin, relRight - mw);
      origin = 'top right';
    }
    let top = relBottom + gap;
    if (top + mh > vh - margin) {
      top = Math.max(margin, relTop - mh - gap);
      origin = origin.replace('top', 'bottom');
    }
    if (top < margin) top = margin;
    setPos({ left, top, origin });
  }, [anchorRect, items.length, width, gap]);

  useEffect(() => {
    const prevFocus = document.activeElement as HTMLElement | null;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose();
        return;
      }
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        const btns = Array.from(menuRef.current?.querySelectorAll<HTMLButtonElement>('.mi') || []);
        if (!btns.length) return;
        e.preventDefault();
        const cur = btns.indexOf(document.activeElement as HTMLButtonElement);
        const next =
          e.key === 'ArrowDown'
            ? (cur + 1) % btns.length
            : (cur <= 0 ? btns.length - 1 : cur - 1);
        btns[next]?.focus();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && prevFocus.isConnected && typeof prevFocus.focus === 'function') {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, [onClose]);

  return (
    <>
      <div class="veil" onClick={onClose} onContextMenu={(e) => { e.preventDefault(); onClose(); }} />
      <div
        ref={menuRef}
        role="menu"
        class={`popover sheet-pop pop-in menu ${className}`}
        style={{
          left: `${pos.left}px`,
          top: `${pos.top}px`,
          width: `${width}px`,
          transformOrigin: pos.origin,
        }}
      >
        {items.map((it) => (
          <button
            key={it.label}
            type="button"
            role="menuitem"
            class="mi"
            style={it.danger ? { color: 'var(--danger-ink)' } : undefined}
            onClick={() => {
              onClose();
              it.onSelect();
            }}
          >
            {it.label}
          </button>
        ))}
      </div>
    </>
  );
}
