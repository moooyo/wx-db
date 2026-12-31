import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Nav, Page, Toaster, place as placeToaster, type Item } from './glass/ui';
import { useLink } from './hooks/useLink';
import { navigate, setUnauthorizedHandler, useLocation } from './lib/api';
import type { AppRoute, LightboxMedia } from './lib/ui-types';
import { Skeleton } from './components/Skeleton';
import { Status } from './components/Status';
import { Viewer } from './components/Viewer';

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

const BASE_NAV: Item[] = [
  { v: 'chat', n: '聊天', icon: 'chat' },
  { v: 'search', n: '检索', icon: 'search' },
  { v: 'moments', n: '朋友圈', icon: 'moments' },
  { v: 'articles', n: '文章', icon: 'articles' },
  { v: 'ledger', n: '账单', icon: 'ledger' },
  { v: 'archive', n: '档案', icon: 'archive' },
];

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
  const [viewer, setViewer] = useState<LightboxMedia | null>(null);
  const [chatToastLift, setChatToastLift] = useState(0);

  const handleUnauthorized = useCallback(() => {
    const cur = window.location.pathname + window.location.search;
    if (cur !== '/login') returnToRef.current = cur || '/chat';
    setViewer(null);
    navigate('/login', { replace: true });
  }, []);

  useEffect(() => {
    setUnauthorizedHandler(handleUnauthorized);
    return () => setUnauthorizedHandler(null);
  }, [handleUnauthorized]);

  const whereKey = `${loc.pathname}${loc.search}`;
  const linkState = useLink({
    enabled: route.page !== 'login',
    where: whereKey,
    onUnauthorized: handleUnauthorized,
  });

  // Reset chat-specific toast lift when navigating away from Chat.
  useEffect(() => {
    if (route.page !== 'chat') setChatToastLift(0);
    placeToaster();
  }, [route.page, loc.pathname]);

  // Preload lazy page chunks during idle after boot completes.
  useEffect(() => {
    if (route.page === 'login' || linkState.phase === 'boot') return;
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
  }, [route.page, linkState.phase]);

  // Global Cmd/Ctrl+K shortcut: go to Search, or focus its input if already on Search.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        if (window.location.pathname === '/login') return;
        e.preventDefault();
        if (window.location.pathname === '/search') {
          window.dispatchEvent(new Event('wx-focus-search'));
        } else {
          navigate('/search');
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const navItems = useMemo(
    () =>
      BASE_NAV.map((item) =>
        item.v === 'archive' && linkState.stale
          ? { ...item, dot: '同步已超过 72 小时' }
          : item
      ),
    [linkState.stale]
  );

  const handleNav = useCallback((page: string) => {
    setViewer(null);
    const dest =
      page === 'chat'
        ? '/chat'
        : page === 'search'
          ? '/search'
          : page === 'moments'
            ? '/moments'
            : page === 'articles'
              ? '/articles'
              : page === 'ledger'
                ? '/ledger'
                : '/archive';
    navigate(dest);
  }, []);

  if (route.page === 'login') {
    return (
      <Suspense fallback={<Page className="login" />}>
        <LoginPage
          onSuccess={() => {
            const dest =
              returnToRef.current && returnToRef.current !== '/login'
                ? returnToRef.current
                : '/chat';
            navigate(dest, { replace: true });
            linkState.retry();
          }}
        />
      </Suspense>
    );
  }

  const hostClass = linkState.phase === 'lost' ? 'host lost' : 'host';
  const isFullPageBlank =
    linkState.phase === 'down' || linkState.phase === 'new' || linkState.phase === 'first';
  const showBootSkeleton = linkState.phase === 'boot' || linkState.retryingCold;

  const renderPage = () => {
    if (showBootSkeleton) {
      return (
        <Page className="solo">
          <div className="flow">
            <div className="conv">
              <Skeleton kind="talk" />
            </div>
          </div>
        </Page>
      );
    }

    if (isFullPageBlank) {
      return (
        <Page className={route.page === 'archive' ? 'solo gray' : 'solo'}>
          <Status
            kind={linkState.phase as 'down' | 'new' | 'first'}
            counts={linkState.firstCounts}
            onRetry={linkState.retry}
            onOpenChat={() => {
              linkState.finishFirst();
              navigate('/chat');
            }}
          />
        </Page>
      );
    }

    return (
      <Suspense fallback={<Page className="solo" />}>
        {route.page === 'chat' && (
          <ChatPage
            roomId={route.roomId}
            aroundId={loc.params.get('around')}
            onOpenViewer={setViewer}
            onToastLiftChange={setChatToastLift}
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
          />
        )}
        {route.page === 'search' && (
          <SearchPage
            params={loc.params}
            onOpenViewer={setViewer}
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
          />
        )}
        {route.page === 'moments' && (
          <MomentsPage
            aroundId={loc.params.get('around')}
            authorParam={loc.params.get('author')}
            onOpenViewer={setViewer}
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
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
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
          />
        )}
        {route.page === 'ledger' && (
          <LedgerPage
            subroute={route.subroute}
            params={loc.params}
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
          />
        )}
        {route.page === 'archive' && (
          <ArchivePage
            tabParam={loc.params.get('tab')}
            stale={linkState.stale}
            onRetryLink={linkState.retry}
            isOffline={linkState.isOffline}
          />
        )}
      </Suspense>
    );
  };

  return (
    <Page className={hostClass}>
      <div className="railw">
        <Nav items={navItems} value={route.page} onPick={handleNav} />
      </div>
      {renderPage()}
      {viewer && (
        <div className="over">
          <Viewer
            media={viewer}
            onClose={() => setViewer(null)}
            onLocate={(rid, mid) => {
              setViewer(null);
              navigate(`/chat/${encodeURIComponent(rid)}?around=${mid}`);
            }}
          />
        </div>
      )}
      <Toaster lift={viewer ? 44 : chatToastLift} />
    </Page>
  );
}
