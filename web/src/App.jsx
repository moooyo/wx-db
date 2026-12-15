import { useCallback, useEffect, useRef, useState } from 'preact/hooks';
import {
  apiFetch,
  navigate,
  setUnauthorizedHandler,
  useLocation,
} from './lib/api';
import { Lightbox, Rail } from './components/Overlays';
import { LoginPage } from './pages/LoginPage';
import { ChatPage } from './pages/ChatPage';
import { SearchPage } from './pages/SearchPage';
import { MomentsPage } from './pages/MomentsPage';
import { ArticlesPage } from './pages/ArticlesPage';
import { LedgerPage } from './pages/LedgerPage';
import { ArchivePage } from './pages/ArchivePage';

function parseRoute(pathname) {
  const p = pathname.replace(/\/+$/, '') || '/';
  if (p === '/login') return { page: 'login' };
  if (p === '/' || p === '/chat') return { page: 'chat', roomId: null };
  if (p.startsWith('/chat/')) {
    return { page: 'chat', roomId: decodeURIComponent(p.slice('/chat/'.length)) };
  }
  if (p === '/search') return { page: 'search' };
  if (p === '/moments') return { page: 'moments' };
  if (p === '/articles') return { page: 'articles', articleId: null };
  if (p.startsWith('/articles/')) {
    return { page: 'articles', articleId: decodeURIComponent(p.slice('/articles/'.length)) };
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
  const [lightbox, setLightbox] = useState(null);
  const [toast, setToast] = useState(null);
  const toastTimerRef = useRef(null);

  const showToast = useCallback((msg) => {
    setToast(msg);
    if (toastTimerRef.current) clearTimeout(toastTimerRef.current);
    toastTimerRef.current = setTimeout(() => setToast(null), 2400);
  }, []);

  useEffect(() => {
    setUnauthorizedHandler(() => {
      const cur = window.location.pathname + window.location.search;
      if (cur !== '/login') returnToRef.current = cur || '/chat';
      navigate('/login', { replace: true });
    });
  }, []);

  // Global Cmd/Ctrl+K shortcut to jump to Search from any page
  useEffect(() => {
    const onKey = (e) => {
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
    returnToRef.current = '/chat';
    navigate('/login', { replace: true });
  };

  if (route.page === 'login') {
    return (
      <LoginPage
        onSuccess={() => {
          const dest = returnToRef.current && returnToRef.current !== '/login' ? returnToRef.current : '/chat';
          navigate(dest, { replace: true });
        }}
      />
    );
  }

  return (
    <div class="shell">
      <Rail active={route.page} onLogout={handleLogout} />
      <div class="main-stage">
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
        {route.page === 'moments' && <MomentsPage onOpenLightbox={setLightbox} />}
        {route.page === 'articles' && (
          <ArticlesPage articleId={route.articleId} showToast={showToast} />
        )}
        {route.page === 'ledger' && <LedgerPage subroute={route.subroute} />}
        {route.page === 'archive' && <ArchivePage />}
      </div>

      <Lightbox
        media={lightbox}
        onClose={() => setLightbox(null)}
        onLocate={(rid, mid) => navigate(`/chat/${encodeURIComponent(rid)}?around=${mid}`)}
      />

      {toast && (
        <div class="toast pop-in" role="status" aria-live="polite">
          {toast}
        </div>
      )}
    </div>
  );
}
