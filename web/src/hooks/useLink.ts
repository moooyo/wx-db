import { useCallback, useEffect, useRef, useState } from 'react';
import { toast } from '@ui-sdk/react/toast';
import { link as showLinkToast, place as placeToaster } from '../glass/ui';
import { emitReconnect, setConnectivityHandlers } from '../lib/api';
import { queryClient } from '../lib/query';
import type { ArchiveStatusResponse, AuthStatusResponse } from '../lib/ui-types';

export type LinkPhase = 'boot' | 'ok' | 'down' | 'lost' | 'new' | 'first';

export interface FirstSyncCounts {
  messages: number;
  blobs: number;
  contacts: number;
}

export interface UseLinkResult {
  phase: LinkPhase;
  stale: boolean;
  retryingCold: boolean;
  firstCounts: FirstSyncCounts;
  retry: () => void;
  finishFirst: () => void;
  isOffline: boolean;
}

const STALE_MS = 72 * 3600 * 1000;
const FIRST_IDLE_MS = 60_000;

function isUnreachableStatus(status: number): boolean {
  return status === 502 || status === 503 || status === 504;
}

function offlinePhaseFor(cur: LinkPhase): 'down' | 'lost' {
  return cur === 'boot' || cur === 'down' || cur === 'new' || cur === 'first' ? 'down' : 'lost';
}

type StatusCheckOutcome = 'ok' | 'new' | 'unauth' | 'unreachable' | 'stale-gen';

/**
 * Global server connectivity and first-sync lifecycle controller.
 * Manages `boot`, `ok`, `down`, `lost`, `new`, `first`, and `stale` states per spec/08-states.md.
 */
export function useLink({
  enabled,
  where,
  onUnauthorized,
}: {
  enabled: boolean;
  where: string;
  onUnauthorized: () => void;
}): UseLinkResult {
  const [phase, setPhase] = useState<LinkPhase>('boot');
  const [stale, setStale] = useState(false);
  const [retryingCold, setRetryingCold] = useState(false);
  const [firstCounts, setFirstCounts] = useState<FirstSyncCounts>({
    messages: 0,
    blobs: 0,
    contacts: 0,
  });

  const phaseRef = useRef<LinkPhase>(phase);
  phaseRef.current = phase;
  const enabledRef = useRef(enabled);
  enabledRef.current = enabled;
  const onUnauthRef = useRef(onUnauthorized);
  onUnauthRef.current = onUnauthorized;
  const firstLastChangeRef = useRef<number>(0);
  const firstPrevSigRef = useRef<string>('');
  const probingRef = useRef(false);
  const probeGenRef = useRef(0);
  const pendingPostLoginRef = useRef(false);

  const checkStatusAfterAuth = useCallback(async (gen: number): Promise<StatusCheckOutcome> => {
    try {
      const stResp = await fetch('/api/status', { credentials: 'same-origin' });
      if (gen !== probeGenRef.current || !enabledRef.current) return 'stale-gen';
      if (stResp.status === 401) {
        onUnauthRef.current();
        return 'unauth';
      }
      if (isUnreachableStatus(stResp.status)) {
        setPhase((cur) => offlinePhaseFor(cur));
        return 'unreachable';
      }
      if (!stResp.ok) {
        phaseRef.current = 'ok';
        setPhase('ok');
        return 'ok';
      }
      const st = (await stResp.json()) as ArchiveStatusResponse;
      if (gen !== probeGenRef.current || !enabledRef.current) return 'stale-gen';
      queryClient.set('/api/status', st);
      const isStale = Boolean(st.last_ingest_ms && Date.now() - st.last_ingest_ms > STALE_MS);
      setStale(isStale);
      if ((st.messages ?? 0) === 0) {
        phaseRef.current = 'new';
        setPhase('new');
        return 'new';
      }
      phaseRef.current = 'ok';
      setPhase('ok');
      return 'ok';
    } catch (err) {
      if (gen !== probeGenRef.current || !enabledRef.current) return 'stale-gen';
      if (err instanceof TypeError) {
        setPhase((cur) => offlinePhaseFor(cur));
        return 'unreachable';
      }
      phaseRef.current = 'ok';
      setPhase('ok');
      return 'ok';
    }
  }, []);

  const probeAuth = useCallback(
    async (manual = false) => {
      if (!enabledRef.current || probingRef.current) return;
      probingRef.current = true;
      const gen = ++probeGenRef.current;
      const prev = phaseRef.current;
      if (manual) {
        if (prev === 'down') {
          setRetryingCold(true);
        } else if (prev === 'lost') {
          showLinkToast('busy');
        }
      }
      try {
        const resp = await fetch('/api/auth/status', { credentials: 'same-origin' });
        if (gen !== probeGenRef.current || !enabledRef.current) return;
        if (isUnreachableStatus(resp.status)) {
          if (manual && phaseRef.current === 'lost') {
            showLinkToast('lost', () => void probeAuth(true));
          }
          setPhase((cur) => offlinePhaseFor(cur));
          return;
        }
        const st: AuthStatusResponse = resp.ok
          ? ((await resp.json()) as AuthStatusResponse)
          : { authenticated: true };
        if (gen !== probeGenRef.current || !enabledRef.current) return;
        if (st.auth_enabled && !st.authenticated) {
          onUnauthRef.current();
          return;
        }
        // Check live phase after await so racing with `onReachable` cannot double-fire recovery.
        if (phaseRef.current === 'lost') {
          phaseRef.current = 'ok';
          setPhase('ok');
          showLinkToast('ok');
          emitReconnect();
          return;
        }
        if (prev === 'lost') {
          return;
        }
        const wasDown = phaseRef.current === 'down';
        const wasPostLogin = pendingPostLoginRef.current;
        const outcome = await checkStatusAfterAuth(gen);
        if (gen !== probeGenRef.current || !enabledRef.current) return;
        if (outcome === 'ok' || outcome === 'new') {
          if (wasPostLogin) {
            pendingPostLoginRef.current = false;
            queryClient.invalidate((k) => k !== '/api/status');
            emitReconnect();
          } else if (wasDown || (manual && outcome === 'ok')) {
            emitReconnect();
          }
        }
      } catch {
        if (gen !== probeGenRef.current || !enabledRef.current) return;
        if (manual && phaseRef.current === 'lost') {
          showLinkToast('lost', () => void probeAuth(true));
        }
        setPhase((cur) => offlinePhaseFor(cur));
      } finally {
        if (gen === probeGenRef.current) {
          probingRef.current = false;
          setRetryingCold(false);
        }
      }
    },
    [checkStatusAfterAuth]
  );

  // Boot check and `/login` transition handling: reset stale offline state and dismiss
  // any active link toast when entering `/login`, then re-probe and refresh on return.
  useEffect(() => {
    if (!enabled) {
      pendingPostLoginRef.current = true;
      probeGenRef.current += 1;
      probingRef.current = false;
      toast.dismiss('link');
      setRetryingCold(false);
      phaseRef.current = 'boot';
      setPhase('boot');
      return;
    }
    if (phaseRef.current === 'boot' || pendingPostLoginRef.current) {
      void probeAuth(false);
    }
  }, [enabled, probeAuth]);

  // Register global apiFetch disconnect/recovery handlers.
  useEffect(() => {
    if (!enabled) {
      setConnectivityHandlers({ onDisconnect: null, onReachable: null });
      return;
    }
    setConnectivityHandlers({
      onDisconnect: () => {
        if (phaseRef.current === 'lost') {
          // Re-show the persistent toast if the user dismissed it and another request failed.
          showLinkToast('lost', () => void probeAuth(true));
          return;
        }
        setPhase((cur) => offlinePhaseFor(cur));
      },
      onReachable: () => {
        if (phaseRef.current === 'lost') {
          phaseRef.current = 'ok';
          setPhase('ok');
          showLinkToast('ok');
          emitReconnect();
        }
      },
    });
    return () => setConnectivityHandlers({ onDisconnect: null, onReachable: null });
  }, [enabled, probeAuth]);

  // Show/hide the lost-connection toast when transitioning into/out of `lost`,
  // and re-center the toast whenever the active route/room changes.
  const prevPhaseRef = useRef<LinkPhase>(phase);
  const prevWhereRef = useRef<string>(where);
  useEffect(() => {
    const prev = prevPhaseRef.current;
    const moved = prevWhereRef.current !== where;
    prevPhaseRef.current = phase;
    prevWhereRef.current = where;
    if (!enabled) return;
    if (phase === 'lost' && prev !== 'lost') {
      showLinkToast('lost', () => void probeAuth(true));
    } else if (phase === 'lost' && moved) {
      placeToaster();
    }
  }, [enabled, phase, where, probeAuth]);

  // Poll `/api/auth/status` every 5s and on visibility restore while `down` or `lost`.
  useEffect(() => {
    if (!enabled || (phase !== 'down' && phase !== 'lost')) return;
    const iv = window.setInterval(() => {
      void probeAuth(false);
    }, 5000);
    const onVis = () => {
      if (document.visibilityState === 'visible') {
        void probeAuth(false);
      }
    };
    const onOnline = () => void probeAuth(false);
    document.addEventListener('visibilitychange', onVis);
    window.addEventListener('online', onOnline);
    return () => {
      window.clearInterval(iv);
      document.removeEventListener('visibilitychange', onVis);
      window.removeEventListener('online', onOnline);
    };
  }, [enabled, phase, probeAuth]);

  // Poll `/api/status` every 2s while waiting for or receiving the first sync (`new` / `first`).
  useEffect(() => {
    if (!enabled || (phase !== 'new' && phase !== 'first')) return;
    if (phase === 'first' && firstLastChangeRef.current === 0) {
      firstLastChangeRef.current = Date.now();
    }
    let alive = true;
    const tick = async () => {
      try {
        const resp = await fetch('/api/status', { credentials: 'same-origin' });
        if (!alive) return;
        if (resp.status === 401) {
          onUnauthRef.current();
          return;
        }
        if (isUnreachableStatus(resp.status)) {
          setPhase((cur) => offlinePhaseFor(cur));
          return;
        }
        if (!resp.ok) return;
        const st = (await resp.json()) as ArchiveStatusResponse;
        if (!alive) return;
        queryClient.set('/api/status', st);
        const counts: FirstSyncCounts = {
          messages: st.messages ?? 0,
          blobs: st.blobs_present ?? 0,
          contacts: st.contacts ?? 0,
        };
        if (phase === 'new' && counts.messages > 0) {
          setFirstCounts(counts);
          firstPrevSigRef.current = `${counts.messages}:${counts.blobs}:${counts.contacts}`;
          firstLastChangeRef.current = Date.now();
          setPhase('first');
          return;
        }
        if (phase === 'first') {
          setFirstCounts(counts);
          const sig = `${counts.messages}:${counts.blobs}:${counts.contacts}`;
          if (sig !== firstPrevSigRef.current) {
            firstPrevSigRef.current = sig;
            firstLastChangeRef.current = Date.now();
          } else if (Date.now() - firstLastChangeRef.current >= FIRST_IDLE_MS) {
            setPhase('ok');
            queryClient.invalidate();
          }
        }
      } catch (err) {
        if (!alive) return;
        if (err instanceof TypeError) {
          setPhase((cur) => offlinePhaseFor(cur));
        }
      }
    };
    const iv = window.setInterval(() => void tick(), 2000);
    return () => {
      alive = false;
      window.clearInterval(iv);
    };
  }, [enabled, phase]);

  // Update stale indicator when `/api/status` cache is updated elsewhere (e.g. Archive page).
  useEffect(() => {
    if (!enabled) return;
    return queryClient.subscribe('/api/status', () => {
      const entry = queryClient.getEntry<ArchiveStatusResponse>('/api/status');
      if (entry?.data) {
        setStale(
          Boolean(
            entry.data.last_ingest_ms && Date.now() - entry.data.last_ingest_ms > STALE_MS
          )
        );
      }
    });
  }, [enabled]);

  const retry = useCallback(() => {
    void probeAuth(true);
  }, [probeAuth]);

  const finishFirst = useCallback(() => {
    setPhase('ok');
    queryClient.invalidate();
  }, []);

  return {
    phase,
    stale,
    retryingCold,
    firstCounts,
    retry,
    finishFirst,
    isOffline: phase === 'down' || phase === 'lost',
  };
}
