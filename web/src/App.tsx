import { lazy, Suspense } from 'preact/compat';
import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import {
  apiFetch,
  navigate,
  setUnauthorizedHandler,
  useLocation,
} from './lib/api';
import { queryClient } from './lib/query';
import type {
  AnchorRect,
  AppRoute,
  AuthStatusResponse,
  LightboxMedia,
  ToastItem,
  ToastTone,
} from './lib/ui-types';
import { LoadingState } from './components/Motion';
import { Lightbox, Popover, Rail } from './components/Overlays';
import { ToastDeck } from './components/ToastDeck';

const LoginPage = lazy(() => import('./pages/LoginPage').then((m) => ({ default: m.LoginPage })));
const ChatPage = lazy(() => import('./pages/ChatPage').then((m) => ({ default: m.ChatPage })));
const SearchPage = lazy(() => import('./pages/SearchPage').then((m) => ({ default: m.SearchPage })));
const MomentsPage = lazy(() =>
  import('./pages/MomentsPage').then((m) => ({ default: m.MomentsPage }))
);
const ArticlesPage = lazy(() =>
  import('./pages/ArticlesPage').then((m) => ({ default: m.ArticlesPage }))
);
const LedgerPage = lazy(() => import('./pages/LedgerPage').then((m) => ({ default: m.LedgerPage })));
const ArchivePage = lazy(() =>
  import('./pages/ArchivePage').then((m) => ({ default: m.ArchivePage }))
);

function safeDecodeURIComponent(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

function parseRoute(pathname: string): AppRoute {
  const p = pathname.replace(/\/+$/, '') || '/';
  if (p === '/login') return { page: 'login' };
  if (p === '/' || p === '/chat') return { page: 'chat', roomId: null };
  if (p.startsWith('/chat/')) {
    return { page: 'chat', roomId: safeDecodeURIComponent(p.slice('/chat/'.length)) };
  }
  if (p === '/search') return { page: 'search' };
  if (p === '/moments') return { page: 'moments' };
  if (p === '/articles') return { page: 'articles', articleId: null };
  if (p.startsWith('/articles/')) {
    return { page: 'articles', articleId: safeDecodeURIComponent(p.slice('/articles/'.length)) };
  }
  if (p === '/ledger') return { page: 'ledger', subroute: 'entries' };
  if (p === '/ledger/transfers') return { page: 'ledger', subroute: 'transfers' };
  if (p === '/ledger/red-packets') return { page: 'ledger', subroute: 'red-packets' };
  if (p === '/archive') return { page: 'archive' };
  return { page: 'chat', roomId: null };
}

export function App() {
  const loc = useLocation();
  const route = parseRoute(loc.pathname);
  const returnToRef = useRef('/chat');
  const [authReady, setAuthReady] = useState(route.page === 'login');
  const [lightbox, setLightbox] = useState<LightboxMedia | null>(null);
  const [logoutRect, setLogoutRect] = useState<AnchorRect | null>(null);
  const [toasts, setToasts] = useState<ToastItem[]>([]);
  const toastSeqRef = useRef(1);
  const toastPausedRef = useRef(false);

  const dismissToast = useCallback((id: number) => {
    setToasts((prev) => prev.filter((t) => t.id !== id));
  }, []);

  const showToast = useCallback((msg: string, tone?: ToastTone) => {
    const text = String(msg || '');
    const inferred: ToastTone =
      tone ||
      (/失败|错误|无法/.test(text)
        ? 'error'
        : /已保存|已导入|已加入|已复制|已导出|已开始/.test(text)
          ? 'success'
          : 'default');
    const id = toastSeqRef.current++;
    setToasts((prev) => [...prev.slice(-3), { id, message: text, tone: inferred }]);
    const scheduleRemove = () => {
      setTimeout(() => {
        if (toastPausedRef.current) {
          scheduleRemove();
          return;
        }
        setToasts((prev) => prev.filter((t) => t.id !== id));
      }, 2800);
    };
    scheduleRemove();
  }, []);

  useEffect(() => {
    setUnauthorizedHandler(() => {
      const cur = window.location.pathname + window.location.search;
      if (cur !== '/login') returnToRef.current = cur || '/chat';
      setAuthReady(true);
      navigate('/login', { replace: true });
    });
  }, []);

  useEffect(() => {
    if (route.page === 'login') {
      setAuthReady(true);
      return;
    }
    if (authReady) return;
    let alive = true;
    fetch('/api/auth/status', { credentials: 'same-origin' })
      .then((r): Promise<AuthStatusResponse> => (r.ok ? r.json() : Promise.resolve({ authenticated: true })))
      .then((st) => {
        if (!alive) return;
        if (st && st.auth_enabled && !st.authenticated) {
          const cur = window.location.pathname + window.location.search;
          if (cur !== '/login') returnToRef.current = cur || '/chat';
          setAuthReady(true);
          navigate('/login', { replace: true });
        } else {
          setAuthReady(true);
        }
      })
      .catch(() => {
        if (alive) setAuthReady(true);
      });
    return () => {
      alive = false;
    };
  }, [route.page, authReady]);

  // Global Cmd/Ctrl+K shortcut to jump to Search from any page
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        if (window.location.pathname !== '/search' && window.location.pathname !== '/login') {
          e.preventDefault();
          navigate('/search');
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const handleLogout = async () => {
    await apiFetch('/api/auth/logout', { method: 'POST' }).catch(() => {});
    queryClient.clear();
    returnToRef.current = '/chat';
    navigate('/login', { replace: true });
  };

  if (route.page === 'login') {
    return (
      <Suspense fallback={<LoadingState />}>
        <LoginPage
          onSuccess={() => {
            setAuthReady(true);
            const dest =
              returnToRef.current && returnToRef.current !== '/login' ? returnToRef.current : '/chat';
            navigate(dest, { replace: true });
          }}
        />
      </Suspense>
    );
  }

  if (!authReady) {
    return <div class="shell" />;
  }

  return (
    <div class="shell">
      <Rail
        active={route.page}
        logoutOpen={Boolean(logoutRect)}
        onRequestLogout={(rect) => setLogoutRect(rect)}
      />
      <div class="main-stage">
        <Suspense fallback={<LoadingState />}>
          {route.page === 'chat' && (
            <ChatPage
              roomId={route.roomId}
              aroundId={loc.params.get('around')}
              onOpenLightbox={setLightbox}
              showToast={showToast}
            />
          )}
          {route.page === 'search' && (
            <SearchPage params={loc.params} onOpenLightbox={setLightbox} showToast={showToast} />
          )}
          {route.page === 'moments' && (
            <MomentsPage aroundId={loc.params.get('around')} onOpenLightbox={setLightbox} />
          )}
          {route.page === 'articles' && (
            <ArticlesPage articleId={route.articleId} showToast={showToast} />
          )}
          {route.page === 'ledger' && (
            <LedgerPage subroute={route.subroute} showToast={showToast} />
          )}
          {route.page === 'archive' && (
            <ArchivePage
              onOpenLightbox={setLightbox}
              onRequestLogout={(rect) => setLogoutRect(rect)}
            />
          )}
        </Suspense>
      </div>

      <Lightbox
        media={lightbox}
        onClose={() => setLightbox(null)}
        onLocate={(rid, mid) => navigate(`/chat/${encodeURIComponent(rid)}?around=${mid}`)}
      />

      {logoutRect && (
        <Popover
          anchorRect={logoutRect}
          onClose={() => setLogoutRect(null)}
          title="退出登录"
          width={248}
        >
          <p class="muted" style={{ margin: '0 0 14px', fontSize: 'var(--fs-small)' }}>
            退出后需要重新输入访问口令。
          </p>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: '8px' }}>
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              onClick={() => setLogoutRect(null)}
            >
              取消
            </button>
            <button
              type="button"
              class="btn btn-danger btn-sm press"
              onClick={() => {
                setLogoutRect(null);
                void handleLogout();
              }}
            >
              确认退出
            </button>
          </div>
        </Popover>
      )}

      <ToastDeck
        toasts={toasts}
        onDismiss={dismissToast}
        onHoverChange={(paused) => {
          toastPausedRef.current = paused;
        }}
      />
    </div>
  );
}
