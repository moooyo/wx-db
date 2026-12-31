import { prefersReducedMotion } from '../lib/api';

type GlideScrollEl = HTMLElement & { _glideRaf?: number };

/**
 * Smoothly scrolls `sc` so the element returned by `getEl()` lands `offset` px from the top.
 * Jumps directly with a gentle fade-in when distance exceeds 2.5 viewports or reduced motion is enabled.
 */
export function glide(
  sc: HTMLElement | null,
  getEl: () => HTMLElement | null,
  offset: number
): void {
  if (!sc || !getEl()) return;
  const host = sc as GlideScrollEl;
  if (host._glideRaf) cancelAnimationFrame(host._glideRaf);

  const gap = () => {
    const el = getEl();
    return el ? el.getBoundingClientRect().top - sc.getBoundingClientRect().top - offset : 0;
  };

  const x0 = gap();
  if (Math.abs(x0) > sc.clientHeight * 2.5 || prefersReducedMotion()) {
    sc.scrollTop += x0;
    const body = sc.firstElementChild;
    if (body && !prefersReducedMotion()) {
      body.animate([{ opacity: 0 }, { opacity: 1 }], { duration: 260, easing: 'ease-out' });
    }
    return;
  }

  const cancel = () => {
    if (host._glideRaf) cancelAnimationFrame(host._glideRaf);
  };
  sc.addEventListener('wheel', cancel, { once: true, passive: true });
  sc.addEventListener('touchstart', cancel, { once: true, passive: true });

  const t0 = performance.now();
  let last = t0;
  const step = (now: number) => {
    const dt = Math.min(0.034, (now - last) / 1000);
    const x = gap();
    const was = sc.scrollTop;
    last = now;
    if (Math.abs(x) < 1 || now - t0 > 1100) {
      sc.scrollTop += x;
      return;
    }
    let s = x * (1 - Math.exp(-dt * 10));
    if (Math.abs(s) < 0.7) s = x > 0 ? 0.7 : -0.7;
    sc.scrollTop += s;
    if (sc.scrollTop !== was) {
      host._glideRaf = requestAnimationFrame(step);
    }
  };
  host._glideRaf = requestAnimationFrame(step);
}

/** Records vertical positions of keyed rows prior to reordering (FLIP step 1). */
export function flipPre(box: HTMLElement | null, key: string): Record<string, number> {
  const m: Record<string, number> = {};
  if (!box) return m;
  box.querySelectorAll<HTMLElement>(`[data-${key}]`).forEach((el) => {
    const k = el.dataset[key];
    if (k !== undefined) m[k] = el.getBoundingClientRect().top;
  });
  return m;
}

/** Animates reordered rows from their previous vertical positions (FLIP step 2). */
export function flipPost(
  box: HTMLElement | null,
  key: string,
  prev: Record<string, number>
): void {
  if (!box || prefersReducedMotion()) return;
  box.querySelectorAll<HTMLElement>(`[data-${key}]`).forEach((el) => {
    const k = el.dataset[key];
    if (k === undefined) return;
    const oldTop = prev[k];
    const newTop = el.getBoundingClientRect().top;
    if (oldTop != null && Math.abs(oldTop - newTop) > 1) {
      el.animate([{ transform: `translateY(${oldTop - newTop}px)` }, { transform: 'none' }], {
        duration: 340,
        easing: 'cubic-bezier(.32,.72,0,1)',
      });
    }
  });
}

/** Finds a currently visible thumbnail inside `box` matching a blob sha or URL for viewer fly-back. */
export function thumbIn(
  box: HTMLElement | null,
  selector: string,
  match: (el: HTMLElement) => boolean
): HTMLElement | null {
  if (!box) return null;
  const B = box.getBoundingClientRect();
  const list = Array.from(box.querySelectorAll<HTMLElement>(selector));
  return (
    list.find((el) => {
      if (!match(el)) return false;
      const r = el.getBoundingClientRect();
      return r.width > 4 && r.bottom > B.top + 60 && r.top < B.bottom - 20;
    }) || null
  );
}
