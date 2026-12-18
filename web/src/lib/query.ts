import { useCallback, useEffect, useRef, useState } from 'preact/hooks';

export interface CacheEntry<T = unknown> {
  data: T;
  updatedAt: number;
}

export interface QueryFetchOptions {
  staleTimeMs?: number;
  signal?: AbortSignal;
  force?: boolean;
}

export interface UseQueryOptions {
  staleTimeMs?: number;
  enabled?: boolean;
  keepPreviousData?: boolean;
}

export interface UseQueryResult<T> {
  data: T | undefined;
  error: Error | null;
  loading: boolean;
  isFetching: boolean;
  refetch: () => Promise<T | undefined>;
  setData: (updater: T | ((prev: T | undefined) => T)) => void;
}

export interface UseMutationOptions<TInput, TResult> {
  invalidate?: string[];
  onSuccess?: (result: TResult, input: TInput) => void;
  onError?: (error: Error, input: TInput) => void;
}

export interface UseMutationResult<TInput, TResult> {
  mutate: (input: TInput) => Promise<TResult>;
  loading: boolean;
  error: Error | null;
}

const DEFAULT_STALE_TIME_MS = 30_000;
const DEFAULT_MAX_ENTRIES = 192;

function makeAbortError(): Error {
  const err = new Error('Aborted');
  err.name = 'AbortError';
  return err;
}

function isAbortError(err: unknown): boolean {
  return Boolean(err && typeof err === 'object' && (err as { name?: string }).name === 'AbortError');
}

interface InflightEntry<T = unknown> {
  promise: Promise<T>;
  ctrl: AbortController;
  waiters: number;
}

export type InvalidationTarget = string | ((key: string) => boolean);

/**
 * Unified in-memory SWR cache with LRU eviction, in-flight request deduplication,
 * tag/prefix invalidation, and reactive subscriber notifications.
 */
export class QueryClient {
  private readonly maxEntries: number;
  private readonly entries = new Map<string, CacheEntry>();
  private readonly inflight = new Map<string, InflightEntry>();
  private readonly subscribers = new Map<string, Set<() => void>>();

  constructor(maxEntries = DEFAULT_MAX_ENTRIES) {
    this.maxEntries = maxEntries;
  }

  private prune(): void {
    while (this.entries.size >= this.maxEntries) {
      const oldest = this.entries.keys().next().value;
      if (oldest === undefined) break;
      this.entries.delete(oldest);
    }
  }

  private notify(key: string): void {
    const subs = this.subscribers.get(key);
    if (!subs) return;
    subs.forEach((fn) => fn());
  }

  subscribe(key: string, listener: () => void): () => void {
    let set = this.subscribers.get(key);
    if (!set) {
      set = new Set();
      this.subscribers.set(key, set);
    }
    set.add(listener);
    return () => {
      const current = this.subscribers.get(key);
      if (!current) return;
      current.delete(listener);
      if (current.size === 0) this.subscribers.delete(key);
    };
  }

  getEntry<T>(key: string): CacheEntry<T> | undefined {
    const hit = this.entries.get(key);
    if (!hit) return undefined;
    // Refresh LRU order on read.
    this.entries.delete(key);
    this.entries.set(key, hit);
    return hit as CacheEntry<T>;
  }

  get<T>(key: string, staleTimeMs = DEFAULT_STALE_TIME_MS): T | undefined {
    const hit = this.getEntry<T>(key);
    if (!hit) return undefined;
    if (Date.now() - hit.updatedAt > staleTimeMs) return undefined;
    return hit.data;
  }

  isStale(key: string, staleTimeMs = DEFAULT_STALE_TIME_MS): boolean {
    const hit = this.entries.get(key);
    if (!hit) return true;
    return Date.now() - hit.updatedAt > staleTimeMs;
  }

  set<T>(key: string, data: T): void {
    this.prune();
    this.entries.delete(key);
    this.entries.set(key, { data, updatedAt: Date.now() });
    this.notify(key);
  }

  /** Drop matching cached entries without forcing mounted subscribers to refetch immediately. */
  evict(target?: InvalidationTarget): void {
    const matches = (k: string): boolean => {
      if (!target) return true;
      return typeof target === 'function' ? target(k) : k.startsWith(target);
    };
    for (const k of Array.from(this.entries.keys())) {
      if (matches(k)) {
        this.entries.delete(k);
      }
    }
  }

  /** Clear all cached entries and inflight map (e.g., on logout). */
  clear(): void {
    this.entries.clear();
    this.inflight.forEach((entry) => entry.ctrl.abort());
    this.inflight.clear();
  }

  invalidate(target?: InvalidationTarget): void {
    const matches = (k: string): boolean => {
      if (!target) return true;
      return typeof target === 'function' ? target(k) : k.startsWith(target);
    };

    const touched = new Set<string>();
    for (const k of Array.from(this.entries.keys())) {
      if (matches(k)) {
        this.entries.delete(k);
        touched.add(k);
      }
    }
    for (const k of this.subscribers.keys()) {
      if (matches(k)) touched.add(k);
    }
    touched.forEach((k) => this.notify(k));
  }

  private attachWaiter<T>(
    key: string,
    entry: InflightEntry<T>,
    signal?: AbortSignal
  ): Promise<T> {
    if (signal?.aborted) {
      return Promise.reject(makeAbortError());
    }
    entry.waiters += 1;
    if (!signal) {
      return entry.promise;
    }
    return new Promise<T>((resolve, reject) => {
      let settled = false;
      const onAbort = () => {
        if (settled) return;
        settled = true;
        entry.waiters -= 1;
        if (entry.waiters <= 0) {
          if (this.inflight.get(key) === entry) {
            this.inflight.delete(key);
          }
          entry.ctrl.abort();
        }
        reject(makeAbortError());
      };
      signal.addEventListener('abort', onAbort, { once: true });
      entry.promise.then(
        (value) => {
          if (settled) return;
          settled = true;
          signal.removeEventListener('abort', onAbort);
          resolve(value);
        },
        (err) => {
          if (settled) return;
          settled = true;
          signal.removeEventListener('abort', onAbort);
          reject(err);
        }
      );
    });
  }

  fetch<T>(
    key: string,
    fetcher: (signal: AbortSignal) => Promise<T>,
    options: QueryFetchOptions = {}
  ): Promise<T> {
    const { staleTimeMs = DEFAULT_STALE_TIME_MS, signal, force = false } = options;
    if (!force) {
      const fresh = this.get<T>(key, staleTimeMs);
      if (fresh !== undefined) {
        return Promise.resolve(fresh);
      }
    }

    if (signal?.aborted) {
      return Promise.reject(makeAbortError());
    }

    const existing = this.inflight.get(key) as InflightEntry<T> | undefined;
    if (existing && !existing.ctrl.signal.aborted) {
      return this.attachWaiter(key, existing, signal);
    }

    // Use a dedicated controller for the shared promise so one aborted caller
    // only cancels the underlying fetch when all attached waiters have aborted.
    const sharedCtrl = new AbortController();
    const entry: InflightEntry<T> = {
      promise: null as unknown as Promise<T>,
      ctrl: sharedCtrl,
      waiters: 0,
    };
    entry.promise = Promise.resolve()
      .then(() => fetcher(sharedCtrl.signal))
      .then((val) => {
        if (!sharedCtrl.signal.aborted) {
          this.prune();
          this.entries.delete(key);
          this.entries.set(key, { data: val, updatedAt: Date.now() });
          this.notify(key);
        }
        return val;
      })
      .finally(() => {
        if (this.inflight.get(key) === entry) {
          this.inflight.delete(key);
        }
      });

    this.inflight.set(key, entry);
    return this.attachWaiter(key, entry, signal);
  }

  prefetch<T>(
    key: string,
    fetcher: (signal: AbortSignal) => Promise<T>,
    options: { staleTimeMs?: number } = {}
  ): Promise<T | undefined> {
    return this.fetch(key, fetcher, options).catch(() => undefined);
  }
}

export const queryClient = new QueryClient();

/**
 * Typed SWR data-fetching hook with automatic AbortController lifecycle,
 * request deduplication, stale-while-revalidate caching, and invalidation.
 */
export function useQuery<T>(
  key: string | null,
  fetcher: (signal: AbortSignal) => Promise<T>,
  options: UseQueryOptions = {}
): UseQueryResult<T> {
  const {
    staleTimeMs = DEFAULT_STALE_TIME_MS,
    enabled = true,
    keepPreviousData = false,
  } = options;

  const activeKey = enabled && key ? key : null;
  const fetcherRef = useRef(fetcher);
  fetcherRef.current = fetcher;

  const [state, setState] = useState<{
    data: T | undefined;
    error: Error | null;
    loading: boolean;
    isFetching: boolean;
  }>(() => {
    const cached = activeKey ? queryClient.getEntry<T>(activeKey) : undefined;
    return {
      data: cached?.data,
      error: null,
      loading: Boolean(activeKey && !cached),
      isFetching: Boolean(activeKey && (!cached || queryClient.isStale(activeKey, staleTimeMs))),
    };
  });

  const abortRef = useRef<AbortController | null>(null);
  const versionRef = useRef(0);

  const execute = useCallback(
    async (force: boolean): Promise<T | undefined> => {
      if (!activeKey) return undefined;
      if (abortRef.current) abortRef.current.abort();
      const ctrl = new AbortController();
      abortRef.current = ctrl;
      const runVer = ++versionRef.current;

      const cached = queryClient.getEntry<T>(activeKey);
      const isFresh = cached && !force && !queryClient.isStale(activeKey, staleTimeMs);
      if (isFresh) {
        setState({ data: cached.data, error: null, loading: false, isFetching: false });
        return cached.data;
      }

      setState((prev) => ({
        data: cached ? cached.data : keepPreviousData ? prev.data : undefined,
        error: null,
        loading: !cached && !(keepPreviousData && prev.data !== undefined),
        isFetching: true,
      }));

      try {
        const result = await queryClient.fetch<T>(activeKey, (sig) => fetcherRef.current(sig), {
          staleTimeMs,
          signal: ctrl.signal,
          force,
        });
        if (ctrl.signal.aborted || runVer !== versionRef.current) return undefined;
        setState({ data: result, error: null, loading: false, isFetching: false });
        return result;
      } catch (err) {
        if (ctrl.signal.aborted || isAbortError(err) || runVer !== versionRef.current) {
          return undefined;
        }
        const error = err instanceof Error ? err : new Error(String(err));
        setState((prev) => ({
          data: prev.data,
          error,
          loading: false,
          isFetching: false,
        }));
        return undefined;
      }
    },
    [activeKey, staleTimeMs, keepPreviousData]
  );

  useEffect(() => {
    if (!activeKey) {
      if (abortRef.current) {
        abortRef.current.abort();
        abortRef.current = null;
      }
      setState((prev) => ({
        data: keepPreviousData ? prev.data : undefined,
        error: null,
        loading: false,
        isFetching: false,
      }));
      return;
    }

    void execute(false);

    const unsubscribe = queryClient.subscribe(activeKey, () => {
      const entry = queryClient.getEntry<T>(activeKey);
      if (entry) {
        setState((prev) =>
          prev.data === entry.data
            ? prev
            : { ...prev, data: entry.data, error: null, loading: false }
        );
      } else {
        // Cache was invalidated -> revalidate in the background.
        void execute(true);
      }
    });

    return () => {
      unsubscribe();
      if (abortRef.current) {
        abortRef.current.abort();
        abortRef.current = null;
      }
    };
  }, [activeKey, execute, keepPreviousData]);

  const refetch = useCallback(() => execute(true), [execute]);

  const setData = useCallback(
    (updater: T | ((prev: T | undefined) => T)) => {
      setState((prev) => {
        const next =
          typeof updater === 'function'
            ? (updater as (p: T | undefined) => T)(prev.data)
            : updater;
        if (activeKey) {
          queryClient.set(activeKey, next);
        }
        return { ...prev, data: next, error: null, loading: false };
      });
    },
    [activeKey]
  );

  return {
    data: state.data,
    error: state.error,
    loading: state.loading,
    isFetching: state.isFetching,
    refetch,
    setData,
  };
}

/**
 * Typed mutation hook with automatic prefix/tag invalidation via `queryClient`.
 */
export function useMutation<TInput, TResult>(
  fn: (input: TInput) => Promise<TResult>,
  options: UseMutationOptions<TInput, TResult> = {}
): UseMutationResult<TInput, TResult> {
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<Error | null>(null);
  const fnRef = useRef(fn);
  fnRef.current = fn;
  const optsRef = useRef(options);
  optsRef.current = options;

  const mutate = useCallback(async (input: TInput): Promise<TResult> => {
    setLoading(true);
    setError(null);
    try {
      const result = await fnRef.current(input);
      const tags = optsRef.current.invalidate;
      if (tags && tags.length > 0) {
        tags.forEach((prefix) => queryClient.invalidate(prefix));
      }
      optsRef.current.onSuccess?.(result, input);
      return result;
    } catch (err) {
      const e = err instanceof Error ? err : new Error(String(err));
      setError(e);
      optsRef.current.onError?.(e, input);
      throw e;
    } finally {
      setLoading(false);
    }
  }, []);

  return { mutate, loading, error };
}
