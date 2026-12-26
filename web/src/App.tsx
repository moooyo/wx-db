import { lazy, Suspense } from 'preact/compat';
import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import { navigate, setUnauthorizedHandler, useLocation } from './lib/api';
import type {
  AppRoute,
  AuthStatusResponse,
  LightboxMedia,
  ToastItem,
  ToastTone,
} from './lib/ui-types';
import { LoadingState } from './components/Motion';
import { Lightbox, Rail } from './components/Overlays';
import { ToastDeck } from './components/ToastDeck';

const loadLogin = () => import('./pages/LoginPage').then((m) => ({ default: m.LoginPage }));
const loadChat = () => import('./pages/ChatPage').then((m) => ({ default: m.ChatPage }));
const loadSearch = () => import('./pages/SearchPage').then((m) => ({ default: m.SearchPage }));
const loadMoments = () => import('./pages/MomentsPage').then((m) => ({ default: m.MomentsPage }));
const loadArticles = () =>
  import('./pages/ArticlesPage').then((m) => ({ default: m.ArticlesPage }));
const loadLedger = () => import('./pages/LedgerPage').then((m) => ({ default: m.LedgerPage }));
const loadArchive = () => import('./pages/ArchivePage').then((m) => ({ default: m.ArchivePage }));

const LoginPage = lazy(loadLogin);
const ChatPage = lazy(loadChat);
const SearchPage = lazy(loadSearch);
const MomentsPage = lazy(loadMoments);
const ArticlesPage = lazy(loadArticles);
const LedgerPage = lazy(loadLedger);
const ArchivePage = lazy(loadArchive);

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
  if (p === '/ledger/check') return { page: 'ledger', subroute: 'check' };
  if (p === '/archive') return { page: 'archive' };
  return { page: 'chat', roomId: null };
}

export function App() {
  const loc = useLocation();
  const route = parseRoute(loc.pathname);
  const returnToRef = useRef('/chat');
  const [authReady, setAuthReady] = useState(route.page === 'login');
  const [lightbox, setLightbox] = useState<LightboxMedia | null>(null);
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
        : /已保存|已导入|已加入|已复制|已导出|已开始|已置顶|已取消/.test(text)
          ? 'success'
          : 'default');
    const id = toastSeqRef.current++;
    setToasts([{ id, message: text, tone: inferred }]);
    const scheduleRemove = () => {
      setTimeout(() => {
        if (toastPausedRef.current) {
          scheduleRemove();
          return;
        }
        setToasts((prev) => prev.filter((t) => t.id !== id));
      }, 2100);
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

  // Preload all lazy page chunks on idle after first paint so tab transitions never flash
  useEffect(() => {
    if (!authReady || route.page === 'login') return;
    const warm = () => {
      void Promise.all([
        loadChat(),
        loadSearch(),
        loadMoments(),
        loadArticles(),
        loadLedger(),
        loadArchive(),
      ]).catch(() => {});
    };
    const w = window as unknown as {
      requestIdleCallback?: (cb: () => void, opts?: { timeout: number }) => number;
      cancelIdleCallback?: (id: number) => void;
    };
    if (typeof w.requestIdleCallback === 'function') {
      const id = w.requestIdleCallback(warm, { timeout: 1500 });
      return () => w.cancelIdleCallback?.(id);
    }
    const timer = window.setTimeout(warm, 600);
    return () => window.clearTimeout(timer);
  }, [authReady, route.page]);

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
    return <div class="wx host" />;
  }

  return (
    <div class="wx host">
      <Rail active={route.page} />
      <Suspense fallback={null}>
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
          <MomentsPage
            aroundId={loc.params.get('around')}
            authorParam={loc.params.get('author')}
            onOpenLightbox={setLightbox}
          />
        )}
        {route.page === 'articles' && (
          <ArticlesPage
            articleId={
              route.articleId && Number.isFinite(Number(route.articleId))
                ? Number(route.articleId)
                : null
            }
            stateParam={loc.params.get('state')}
            showToast={showToast}
          />
        )}
        {route.page === 'ledger' && (
          <LedgerPage
            subroute={route.subroute}
            params={loc.params}
            showToast={showToast}
          />
        )}
        {route.page === 'archive' && (
          <ArchivePage
            tabParam={loc.params.get('tab')}
            showToast={showToast}
          />
        )}
      </Suspense>

      <Lightbox
        media={lightbox}
        onClose={() => setLightbox(null)}
        onLocate={(rid, mid) => navigate(`/chat/${encodeURIComponent(rid)}?around=${mid}`)}
      />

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
