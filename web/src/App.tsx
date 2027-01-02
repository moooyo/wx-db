import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Button,
  Field,
  Nav,
  Page,
  Surface,
  Tabs,
  Toaster,
  place as placeToaster,
  type Item,
} from './glass/ui';
import { useFit } from './hooks/useFit';
import { useLink } from './hooks/useLink';
import {
  navigate,
  sanitizeInternalPath,
  setUnauthorizedHandler,
  useLocation,
} from './lib/api';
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

const ROUTE_TITLES: Record<AppRoute['page'], string> = {
  login: 'wx-db · 登录',
  chat: 'wx-db · 聊天',
  search: 'wx-db · 检索',
  moments: 'wx-db · 朋友圈',
  articles: 'wx-db · 文章',
  ledger: 'wx-db · 账单',
  archive: 'wx-db · 档案',
};

const CHAT_FILTER_TABS: Item[] = [
  { v: 'all', n: '全部' },
  { v: 'person', n: '联系人' },
  { v: 'group', n: '群聊' },
  { v: 'biz', n: '公众号' },
];

const MOMENTS_SCOPE_TABS: Item[] = [
  { v: 'all', n: '全部' },
  { v: 'me', n: '我发布的' },
];

const ARTICLES_FILTER_TABS: Item[] = [
  { v: 'all', n: '全部' },
  { v: 'ok', n: '已保存' },
  { v: 'todo', n: '待处理' },
  { v: 'del', n: '已删除' },
];

const LEDGER_NAV_TABS: Item[] = [
  { v: 'entries', n: '流水' },
  { v: 'transfers', n: '转账' },
  { v: 'red-packets', n: '红包' },
  { v: 'check', n: '对账' },
];

const ARCHIVE_TABS: Item[] = [
  { v: 'status', n: '状态' },
  { v: 'stickers', n: '表情' },
  { v: 'requests', n: '好友验证' },
  { v: 'solitaire', n: '群接龙' },
];

const NOOP = () => {};

function articleFilterFromParam(raw: string | null): string {
  if (!raw || raw === 'all') return 'all';
  if (raw === 'complete' || raw === 'ok') return 'ok';
  if (raw === 'deleted' || raw === 'del') return 'del';
  return 'todo';
}

function archiveTabFromParam(raw: string | null): string {
  if (raw === 'stickers' || raw === 'requests' || raw === 'solitaire') return raw;
  return 'status';
}

function normalizePathname(pathname: string): string {
  return pathname.replace(/\/+$/, '') || '/';
}

/**
 * Ensures post-login return paths stay same-origin root-relative (starting with `/`
 * and never `//` or containing `\`) and never loop back to `/login`.
 */
function safeReturnPath(raw: string): string {
  const safe = sanitizeInternalPath(raw, '/chat');
  const pathPart = safe.split(/[?#]/, 1)[0];
  return normalizePathname(pathPart) === '/login' ? '/chat' : safe;
}

function safeDecodeURIComponent(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

function parseRoute(pathname: string): AppRoute {
  const p = normalizePathname(pathname);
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

/**
 * Route-matched boot, cold-retry, and Suspense fallback skeleton with already-known chrome.
 * Mirrors `design/StateLoading.dc.html` and `spec/08-states.md` so content arrives without jumping.
 */
function RouteBootSkeleton({
  route,
  params,
}: {
  route: Exclude<AppRoute, { page: 'login' }>;
  params: URLSearchParams;
}) {
  const { nar, slim, pageRef } = useFit();

  if (route.page === 'chat') {
    return (
      <Page ref={pageRef} className={route.roomId ? 'in' : undefined}>
        <div className="stage">
          <aside className="list" aria-label="会话列表">
            <div className="scr lscr">
              <Skeleton kind="rooms" />
            </div>
            <span className="fade" aria-hidden="true" />
            <div className="dock">
              <div className="grow">
                <Tabs
                  items={CHAT_FILTER_TABS}
                  value="all"
                  onPick={NOOP}
                  label="会话筛选"
                  fill
                  className="grow"
                />
              </div>
            </div>
          </aside>
          <main className="main" aria-label="聊天">
            <div className="flow">
              <div className="conv">
                <Skeleton kind="talk" />
              </div>
            </div>
            <span className="fade" aria-hidden="true" />
          </main>
          {!nar && (
            <aside className="side" aria-label="会话信息">
              <Surface glass={false} panel className="side-in">
                <div className="scr side-w">
                  <Skeleton kind="people" />
                </div>
              </Surface>
            </aside>
          )}
        </div>
      </Page>
    );
  }

  if (route.page === 'search') {
    const hasParams = Boolean(params.toString());
    const qVal = params.get('q') || '';
    const placeholder =
      hasParams && !qVal
        ? '输入关键词'
        : slim
          ? '检索'
          : '消息、图片文字、语音、文件、文章、账单';
    return (
      <Page ref={pageRef} className="solo">
        <div className="stage">
          <main className="main" aria-label="检索">
            <div className={hasParams ? 'flow tall' : 'flow'}>
              <div className="res">
                <Skeleton kind={hasParams ? 'hits' : 'land'} />
              </div>
            </div>
            <span className={hasParams ? 'fade tall' : 'fade'} aria-hidden="true" />
            <div className="fh">
              <div className="sbar">
                <div className="row">
                  <div className="grow">
                    <Field
                      value={qVal}
                      onChange={NOOP}
                      placeholder={placeholder}
                      label="检索"
                      className="grow"
                    />
                  </div>
                </div>
              </div>
            </div>
          </main>
        </div>
      </Page>
    );
  }

  if (route.page === 'moments') {
    return (
      <Page ref={pageRef} className="solo">
        <div className="stage">
          <main className="main" aria-label="朋友圈">
            <div className="flow">
              <div className="feed">
                <Skeleton kind="feed" />
              </div>
            </div>
            <span className="fade" aria-hidden="true" />
            <div className="fh">
              <Tabs
                items={MOMENTS_SCOPE_TABS}
                value={params.get('author') === 'self' ? 'me' : 'all'}
                onPick={NOOP}
                label="范围"
              />
            </div>
          </main>
          {!nar && (
            <aside className="side" aria-label="浏览、赞与评论">
              <Surface glass={false} panel className="side-in">
                <div className="scr side-w">
                  <Skeleton kind="people" />
                </div>
              </Surface>
            </aside>
          )}
        </div>
      </Page>
    );
  }

  if (route.page === 'articles') {
    return (
      <Page ref={pageRef} className={route.articleId ? 'in' : undefined}>
        <div className="stage">
          <aside className="list w" aria-label="文章列表">
            <div className="scr lscr">
              <Skeleton kind="items" />
            </div>
            <span className="fade" aria-hidden="true" />
            <div className="dock">
              <div className="grow">
                <Tabs
                  items={ARTICLES_FILTER_TABS}
                  value={articleFilterFromParam(params.get('state'))}
                  onPick={NOOP}
                  label="状态"
                  fill
                  className="grow"
                />
              </div>
              <Button icon="import" label="导入 .mhtml" />
            </div>
          </aside>
          <main className="main" aria-label="阅读">
            <div className="flow paper">
              <Skeleton kind="paper" />
            </div>
            <span className="fade" aria-hidden="true" />
          </main>
        </div>
      </Page>
    );
  }

  if (route.page === 'ledger') {
    return (
      <Page ref={pageRef} className="solo">
        <div className="stage">
          <main className="main" aria-label="账单">
            <div className="flow">
              <div className="led">
                <Skeleton kind="table" />
              </div>
            </div>
            <span className="fade" aria-hidden="true" />
            <div className="fh">
              <Tabs
                items={LEDGER_NAV_TABS}
                value={route.subroute}
                onPick={NOOP}
                label="账单分类"
              />
            </div>
          </main>
        </div>
      </Page>
    );
  }

  return (
    <Page ref={pageRef} className="solo gray">
      <div className="stage">
        <main className="main" aria-label="档案">
          <div className="flow">
            <div className="set">
              <Skeleton kind="group" />
            </div>
          </div>
          <span className="fade" aria-hidden="true" />
          <div className="fh">
            <Tabs
              items={ARCHIVE_TABS}
              value={archiveTabFromParam(params.get('tab'))}
              onPick={NOOP}
              label="档案分类"
            />
          </div>
        </main>
      </div>
    </Page>
  );
}

/** Re-centers active toasts once a lazy page resolves out of `<Suspense>`. */
function SuspenseToastPlacer({ routeKey }: { routeKey: string }) {
  useEffect(() => {
    placeToaster();
    const raf = window.requestAnimationFrame(() => placeToaster());
    return () => window.cancelAnimationFrame(raf);
  }, [routeKey]);
  return null;
}

export function App() {
  const loc = useLocation();
  const route = parseRoute(loc.pathname);
  const returnToRef = useRef('/chat');
  const [viewer, setViewer] = useState<LightboxMedia | null>(null);
  const [chatToastLift, setChatToastLift] = useState(0);

  useEffect(() => {
    document.title = ROUTE_TITLES[route.page];
  }, [route.page]);

  const handleUnauthorized = useCallback(() => {
    const normPath = normalizePathname(window.location.pathname);
    if (normPath !== '/login') {
      returnToRef.current = safeReturnPath(window.location.pathname + window.location.search);
    }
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

  const hasViewer = Boolean(viewer);

  // Reset chat-specific toast lift when navigating away from Chat, and re-center active toasts
  // across route, overlay, and connection-phase transitions.
  useEffect(() => {
    if (route.page !== 'chat') setChatToastLift(0);
    placeToaster();
    const raf = window.requestAnimationFrame(() => placeToaster());
    return () => window.cancelAnimationFrame(raf);
  }, [route.page, loc.pathname, hasViewer, linkState.phase, linkState.retryingCold]);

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

  // Global Cmd/Ctrl+K shortcut: dismiss viewer and go to Search, or focus its input if already on Search.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        const normPath = normalizePathname(window.location.pathname);
        if (normPath === '/login') return;
        e.preventDefault();
        setViewer(null);
        if (normPath === '/search') {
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
            const dest = safeReturnPath(returnToRef.current);
            navigate(dest, { replace: true });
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
      return <RouteBootSkeleton route={route} params={loc.params} />;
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
      <Suspense fallback={<RouteBootSkeleton route={route} params={loc.params} />}>
        <SuspenseToastPlacer routeKey={`${route.page}:${loc.pathname}`} />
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
