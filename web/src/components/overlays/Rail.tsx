import { useLayoutEffect, useRef } from 'preact/hooks';
import {
  MessageSquare,
  Search,
  Aperture,
  BookOpen,
  Receipt,
  HardDrive,
  LogOut,
} from 'lucide-preact';
import { navigate, prefersReducedMotion } from '../../lib/api';
import type { AnchorRect } from '../../lib/ui-types';
import type { IconComponent } from '../Motion';

type NavKey = 'chat' | 'search' | 'moments' | 'articles' | 'ledger' | 'archive';

const NAV_ITEMS: Array<{ key: NavKey; label: string; path: string; Icon: IconComponent }> = [
  { key: 'chat', label: '聊天', path: '/chat', Icon: MessageSquare },
  { key: 'search', label: '检索', path: '/search', Icon: Search },
  { key: 'moments', label: '朋友圈', path: '/moments', Icon: Aperture },
  { key: 'articles', label: '文章', path: '/articles', Icon: BookOpen },
  { key: 'ledger', label: '账单', path: '/ledger', Icon: Receipt },
  { key: 'archive', label: '档案', path: '/archive', Icon: HardDrive },
];

export function Rail({
  active,
  logoutOpen = false,
  onRequestLogout,
}: {
  active: string;
  logoutOpen?: boolean;
  onRequestLogout?: (rect: AnchorRect) => void;
}) {
  const navRef = useRef<HTMLElement>(null);
  const lensRef = useRef<HTMLSpanElement>(null);
  const itemRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const physRef = useRef({ x: 0, y: 0, vx: 0, vy: 0, init: false });
  const rafRef = useRef<number | null>(null);

  const activeIdx = Math.max(
    0,
    NAV_ITEMS.findIndex((it) => it.key === active)
  );

  useLayoutEffect(() => {
    const lens = lensRef.current;
    const btn = itemRefs.current[activeIdx];
    if (!lens || !btn) return;

    const tx = btn.offsetLeft;
    const ty = btn.offsetTop;
    lens.style.width = `${btn.offsetWidth}px`;
    lens.style.height = `${btn.offsetHeight}px`;

    const st = physRef.current;
    if (!st.init || prefersReducedMotion()) {
      st.x = tx;
      st.y = ty;
      st.vx = 0;
      st.vy = 0;
      st.init = true;
      lens.style.transform = `translate3d(${tx}px, ${ty}px, 0)`;
      return;
    }

    if (rafRef.current) cancelAnimationFrame(rafRef.current);
    const k = 210;
    const c = 16;
    let last = performance.now();

    const tick = (now: number) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - last) / 1000));
      last = now;
      st.vx += ((tx - st.x) * k - st.vx * c) * dt;
      st.vy += ((ty - st.y) * k - st.vy * c) * dt;
      st.x += st.vx * dt;
      st.y += st.vy * dt;

      const sy = 1 + Math.min(0.18, Math.abs(st.vy) / 900);
      const sx = 1 + Math.min(0.18, Math.abs(st.vx) / 900);
      const scaleX = sx > sy ? sx : 1 - (sy - 1) * 0.65;
      const scaleY = sy >= sx ? sy : 1 - (sx - 1) * 0.65;
      lens.style.transform = `translate3d(${st.x.toFixed(2)}px, ${st.y.toFixed(
        2
      )}px, 0) scale(${scaleX.toFixed(3)}, ${scaleY.toFixed(3)})`;

      if (
        Math.abs(tx - st.x) < 0.2 &&
        Math.abs(ty - st.y) < 0.2 &&
        Math.abs(st.vx) < 1.5 &&
        Math.abs(st.vy) < 1.5
      ) {
        st.x = tx;
        st.y = ty;
        st.vx = 0;
        st.vy = 0;
        lens.style.transform = `translate3d(${tx}px, ${ty}px, 0)`;
        rafRef.current = null;
        return;
      }
      rafRef.current = requestAnimationFrame(tick);
    };
    rafRef.current = requestAnimationFrame(tick);
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
    };
  }, [activeIdx]);

  return (
    <aside class="rail" aria-label="主导航">
      <nav ref={navRef} class="rail-nav">
        <span ref={lensRef} class="rail-lens" aria-hidden="true" />
        {NAV_ITEMS.map(({ key, label, path, Icon }, idx) => (
          <button
            key={key}
            ref={(el) => {
              itemRefs.current[idx] = el;
            }}
            type="button"
            class={`rail-item press ${active === key ? 'active' : ''}`}
            aria-current={active === key ? 'page' : undefined}
            onClick={() => navigate(path)}
          >
            <Icon size={20} strokeWidth={1.7} aria-hidden="true" />
            <span>{label}</span>
          </button>
        ))}
      </nav>
      <div class="rail-foot">
        <button
          type="button"
          class={`rail-logout press ${logoutOpen ? 'confirming' : ''}`}
          onClick={(e) => onRequestLogout?.(e.currentTarget.getBoundingClientRect())}
          aria-label="退出登录"
          aria-haspopup="dialog"
          aria-expanded={logoutOpen}
          title="退出登录"
        >
          <LogOut size={18} strokeWidth={1.7} aria-hidden="true" />
          <span>退出</span>
        </button>
      </div>
    </aside>
  );
}
