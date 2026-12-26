import { useEffect, useLayoutEffect, useRef } from 'preact/hooks';
import {
  Aperture,
  BookOpen,
  HardDrive,
  MessageSquare,
  ReceiptText,
  Search,
  type LucideIcon,
} from 'lucide-preact';
import { navigate, prefersReducedMotion } from '../../lib/api';

export interface RailNavItem {
  id: 'chat' | 'search' | 'moments' | 'articles' | 'ledger' | 'archive';
  label: string;
  to: string;
  Icon: LucideIcon;
}

export const RAIL_ITEMS: RailNavItem[] = [
  { id: 'chat', label: '聊天', to: '/chat', Icon: MessageSquare },
  { id: 'search', label: '检索', to: '/search', Icon: Search },
  { id: 'moments', label: '朋友圈', to: '/moments', Icon: Aperture },
  { id: 'articles', label: '文章', to: '/articles', Icon: BookOpen },
  { id: 'ledger', label: '账单', to: '/ledger', Icon: ReceiptText },
  { id: 'archive', label: '档案', to: '/archive', Icon: HardDrive },
];

export interface RailProps {
  active: string;
}

/**
 * Floating Liquid Glass primary navigation rail (vertically centered left pill on desktop,
 * bottom horizontal pill on phone <= 760px). Spring lens parameters: k=210, c=16.
 */
export function Rail({ active }: RailProps) {
  const navRef = useRef<HTMLDivElement>(null);
  const lensRef = useRef<HTMLSpanElement>(null);
  const btnRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const physRef = useRef({ x: 0, y: 0, vx: 0, vy: 0, init: false });
  const rafRef = useRef<number | null>(null);
  const runRef = useRef(false);

  const activeIdx = Math.max(
    0,
    RAIL_ITEMS.findIndex((it) => it.id === active)
  );
  const activeIdxRef = useRef(activeIdx);
  activeIdxRef.current = activeIdx;

  const snapTo = (idx: number) => {
    const lens = lensRef.current;
    const btn = btnRefs.current[idx];
    if (!lens || !btn) return;
    lens.style.width = `${btn.offsetWidth}px`;
    lens.style.height = `${btn.offsetHeight}px`;
    physRef.current = { x: btn.offsetLeft, y: btn.offsetTop, vx: 0, vy: 0, init: true };
    lens.style.transform = `translate3d(${btn.offsetLeft}px,${btn.offsetTop}px,0)`;
  };

  useLayoutEffect(() => {
    const lens = lensRef.current;
    const btn = btnRefs.current[activeIdx];
    if (!lens || !btn) return;

    if (!physRef.current.init || prefersReducedMotion()) {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
      runRef.current = false;
      snapTo(activeIdx);
      return;
    }

    const tx = btn.offsetLeft;
    const ty = btn.offsetTop;
    lens.style.width = `${btn.offsetWidth}px`;
    lens.style.height = `${btn.offsetHeight}px`;
    if (rafRef.current) cancelAnimationFrame(rafRef.current);
    runRef.current = true;
    const s = physRef.current;
    let last = performance.now();

    const step = (now: number) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - last) / 1000));
      last = now;
      s.vx += ((tx - s.x) * 210 - s.vx * 16) * dt;
      s.vy += ((ty - s.y) * 210 - s.vy * 16) * dt;
      s.x += s.vx * dt;
      s.y += s.vy * dt;
      const sx = 1 + Math.min(0.18, Math.abs(s.vx) / 900);
      const sy = 1 + Math.min(0.18, Math.abs(s.vy) / 900);
      const scaleX = sx > sy ? sx : 1 - (sy - 1) * 0.65;
      const scaleY = sy >= sx ? sy : 1 - (sx - 1) * 0.65;
      if (!lensRef.current) {
        runRef.current = false;
        return;
      }
      lensRef.current.style.transform = `translate3d(${s.x.toFixed(2)}px,${s.y.toFixed(2)}px,0) scale(${scaleX.toFixed(3)},${scaleY.toFixed(3)})`;
      if (
        Math.abs(tx - s.x) < 0.2 &&
        Math.abs(ty - s.y) < 0.2 &&
        Math.abs(s.vx) < 1.5 &&
        Math.abs(s.vy) < 1.5
      ) {
        runRef.current = false;
        rafRef.current = null;
        snapTo(activeIdx);
        return;
      }
      rafRef.current = requestAnimationFrame(step);
    };
    rafRef.current = requestAnimationFrame(step);
  }, [activeIdx]);

  useEffect(() => {
    const nav = navRef.current;
    if (!nav || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (!runRef.current) snapTo(activeIdxRef.current);
    });
    ro.observe(nav);
    return () => {
      ro.disconnect();
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
      runRef.current = false;
    };
  }, []);

  return (
    <div class="railw">
      <nav class="rail gl" aria-label="主导航">
        <div ref={navRef} class="rail-nav">
          <span ref={lensRef} class="rail-lens" aria-hidden="true" />
          {RAIL_ITEMS.map(({ id, label, to, Icon }, i) => {
            const isActive = active === id;
            return (
              <button
                key={id}
                ref={(el) => {
                  btnRefs.current[i] = el;
                }}
                type="button"
                class={`rail-item ${isActive ? 'active' : ''}`}
                aria-current={isActive ? 'page' : undefined}
                onClick={() => navigate(to)}
              >
                <Icon size={21} strokeWidth={1.6} aria-hidden="true" />
                <span>{label}</span>
              </button>
            );
          })}
        </div>
      </nav>
    </div>
  );
}
