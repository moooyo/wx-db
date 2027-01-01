import { useCallback, useEffect, useRef, useState } from 'react';
import { subscribeReconnect } from './api';
import { queryClient } from './query';

const DEFAULT_STALE_TIME_MS = 30_000;

function isAbortError(err: unknown): boolean {
  return Boolean(err && typeof err === 'object' && (err as { name?: string }).name === 'AbortError');
}

export interface UseInfiniteQueryOptions<TPage, TItem, TCursor = string> {
  /** Cache key for the first page; changing this key automatically resets pagination. Pass `null` to disable. */
  key: string | null;
  /** Fetch a page; `cursor` is `null` for the first page and the previous `getNextCursor` return value for subsequent pages. */
  fetchPage: (cursor: TCursor | null, signal: AbortSignal) => Promise<TPage>;
  /** Extract items array from a fetched page. */
  getItems: (page: TPage) => TItem[];
  /** Compute next cursor given the latest page and accumulated items; return `null`/`undefined` when done. */
  getNextCursor: (page: TPage, allItems: TItem[]) => TCursor | null | undefined;
  /** Stable deduplication key per item. */
  getItemKey: (item: TItem) => string | number;
  /** Whether fetching is enabled (default `true`). */
  enabled?: boolean;
  /** Keep showing the previous key's items while a new key loads (prevents blank flash & layout jump). */
  keepPreviousData?: boolean;
  /** SWR stale time for the first page in ms (default `30_000`). */
  staleTimeMs?: number;
}

export interface UseInfiniteQueryResult<TPage, TItem, TCursor = string> {
  items: TItem[];
  firstPage: TPage | undefined;
  lastPage: TPage | undefined;
  nextCursor: TCursor | null;
  hasMore: boolean;
  loading: boolean;
  loadingMore: boolean;
  error: Error | null;
  moreError: Error | null;
  loadMore: () => Promise<void>;
  refetch: () => Promise<TPage | undefined>;
}

interface InfiniteState<TPage, TItem, TCursor> {
  key: string | null;
  firstPage: TPage | undefined;
  lastPage: TPage | undefined;
  items: TItem[];
  nextCursor: TCursor | null;
  loading: boolean;
  loadingMore: boolean;
  error: Error | null;
  moreError: Error | null;
}

function dedupeAppend<TItem>(
  prev: TItem[],
  incoming: TItem[],
  getItemKey: (item: TItem) => string | number
): TItem[] {
  const seen = new Set<string | number>(prev.map(getItemKey));
  const fresh: TItem[] = [];
  for (const item of incoming) {
    const k = getItemKey(item);
    if (seen.has(k)) continue;
    seen.add(k);
    fresh.push(item);
  }
  return prev.length === 0 ? fresh : [...prev, ...fresh];
}

/**
 * Shared cursor-paginated data-fetching hook built on `queryClient`.
 * Encapsulates SWR caching for page 1, `AbortController` cleanup, monotonic `reqSeq`,
 * `loadingMore` re-entrancy guard, item deduplication by key, and automatic reset
 * whenever `key` changes.
 */
export function useInfiniteQuery<TPage, TItem, TCursor = string>(
  options: UseInfiniteQueryOptions<TPage, TItem, TCursor>
): UseInfiniteQueryResult<TPage, TItem, TCursor> {
  const {
    key,
    fetchPage,
    getItems,
    getNextCursor,
    getItemKey,
    enabled = true,
    keepPreviousData = false,
    staleTimeMs = DEFAULT_STALE_TIME_MS,
  } = options;

  const activeKey = enabled && key ? key : null;

  const fetchPageRef = useRef(fetchPage);
  fetchPageRef.current = fetchPage;
  const getItemsRef = useRef(getItems);
  getItemsRef.current = getItems;
  const getNextCursorRef = useRef(getNextCursor);
  getNextCursorRef.current = getNextCursor;
  const getItemKeyRef = useRef(getItemKey);
  getItemKeyRef.current = getItemKey;

  const buildPageOneState = useCallback(
    (k: string, page: TPage): InfiniteState<TPage, TItem, TCursor> => {
      const items = dedupeAppend([], getItemsRef.current(page) || [], getItemKeyRef.current);
      const nextCursor = getNextCursorRef.current(page, items) ?? null;
      return {
        key: k,
        firstPage: page,
        lastPage: page,
        items,
        nextCursor,
        loading: false,
        loadingMore: false,
        error: null,
        moreError: null,
      };
    },
    []
  );

  const [state, setState] = useState<InfiniteState<TPage, TItem, TCursor>>(() => {
    if (activeKey) {
      const cached = queryClient.getEntry<TPage>(activeKey);
      if (cached) return buildPageOneState(activeKey, cached.data);
    }
    return {
      key: activeKey,
      firstPage: undefined,
      lastPage: undefined,
      items: [],
      nextCursor: null,
      loading: Boolean(activeKey),
      loadingMore: false,
      error: null,
      moreError: null,
    };
  });

  const stateRef = useRef(state);
  stateRef.current = state;

  const reqSeqRef = useRef(0);
  const loadingMoreRef = useRef(false);
  const firstAbortRef = useRef<AbortController | null>(null);
  const moreAbortRef = useRef<AbortController | null>(null);
  const loadMoreRef = useRef<() => Promise<void>>(() => Promise.resolve());

  const executeFirstPage = useCallback(
    async (force: boolean): Promise<TPage | undefined> => {
      if (!activeKey) return undefined;
      firstAbortRef.current?.abort();
      moreAbortRef.current?.abort();
      moreAbortRef.current = null;
      loadingMoreRef.current = false;

      const ctrl = new AbortController();
      firstAbortRef.current = ctrl;
      const reqSeq = ++reqSeqRef.current;

      const cached = queryClient.getEntry<TPage>(activeKey);
      const isFresh = cached && !force && !queryClient.isStale(activeKey, staleTimeMs);
      if (isFresh) {
        setState(buildPageOneState(activeKey, cached.data));
        return cached.data;
      }

      if (cached) {
        setState(buildPageOneState(activeKey, cached.data));
      } else if (keepPreviousData && stateRef.current.items.length > 0) {
        setState((prev) => ({
          ...prev,
          loading: true,
          loadingMore: false,
          error: null,
          moreError: null,
        }));
      } else {
        setState({
          key: activeKey,
          firstPage: undefined,
          lastPage: undefined,
          items: [],
          nextCursor: null,
          loading: true,
          loadingMore: false,
          error: null,
          moreError: null,
        });
      }

      try {
        const page = await queryClient.fetch<TPage>(
          activeKey,
          (sig) => fetchPageRef.current(null, sig),
          { staleTimeMs, signal: ctrl.signal, force }
        );
        if (ctrl.signal.aborted || reqSeq !== reqSeqRef.current) return undefined;
        setState(buildPageOneState(activeKey, page));
        return page;
      } catch (err) {
        if (ctrl.signal.aborted || isAbortError(err) || reqSeq !== reqSeqRef.current) {
          return undefined;
        }
        const error = err instanceof Error ? err : new Error(String(err));
        setState((prev) =>
          prev.key === activeKey
            ? { ...prev, loading: false, loadingMore: false, error }
            : {
                key: activeKey,
                firstPage: undefined,
                lastPage: undefined,
                items: [],
                nextCursor: null,
                loading: false,
                loadingMore: false,
                error,
                moreError: null,
              }
        );
        return undefined;
      } finally {
        if (firstAbortRef.current === ctrl) firstAbortRef.current = null;
      }
    },
    [activeKey, staleTimeMs, keepPreviousData, buildPageOneState]
  );

  useEffect(() => {
    if (!activeKey) {
      reqSeqRef.current += 1;
      firstAbortRef.current?.abort();
      firstAbortRef.current = null;
      moreAbortRef.current?.abort();
      moreAbortRef.current = null;
      loadingMoreRef.current = false;
      setState({
        key: null,
        firstPage: undefined,
        lastPage: undefined,
        items: [],
        nextCursor: null,
        loading: false,
        loadingMore: false,
        error: null,
        moreError: null,
      });
      return;
    }

    void executeFirstPage(false);

    const unsubscribe = queryClient.subscribe(activeKey, () => {
      const entry = queryClient.getEntry<TPage>(activeKey);
      if (entry) {
        if (stateRef.current.key !== activeKey || stateRef.current.firstPage !== entry.data) {
          reqSeqRef.current += 1;
          moreAbortRef.current?.abort();
          moreAbortRef.current = null;
          loadingMoreRef.current = false;
          setState(buildPageOneState(activeKey, entry.data));
        }
      } else {
        // Cache was invalidated -> revalidate from page 1.
        void executeFirstPage(true);
      }
    });

    const unsubReconnect = subscribeReconnect(() => {
      if (stateRef.current.error) {
        void executeFirstPage(true);
      } else if (stateRef.current.moreError) {
        void loadMoreRef.current();
      }
    });

    return () => {
      unsubscribe();
      unsubReconnect();
      reqSeqRef.current += 1;
      firstAbortRef.current?.abort();
      firstAbortRef.current = null;
      moreAbortRef.current?.abort();
      moreAbortRef.current = null;
      loadingMoreRef.current = false;
    };
  }, [activeKey, executeFirstPage, buildPageOneState]);

  const loadMore = useCallback(async () => {
    const cur = stateRef.current;
    if (!activeKey || cur.key !== activeKey || cur.loading || loadingMoreRef.current) return;
    const cursor = cur.nextCursor;
    if (cursor == null) return;

    const reqSeq = reqSeqRef.current;
    moreAbortRef.current?.abort();
    const ctrl = new AbortController();
    moreAbortRef.current = ctrl;
    loadingMoreRef.current = true;

    setState((prev) =>
      prev.key === activeKey ? { ...prev, loadingMore: true, moreError: null } : prev
    );

    try {
      const page = await fetchPageRef.current(cursor, ctrl.signal);
      if (ctrl.signal.aborted || reqSeq !== reqSeqRef.current) return;
      setState((prev) => {
        if (prev.key !== activeKey) return prev;
        const incoming = getItemsRef.current(page) || [];
        const merged = dedupeAppend(prev.items, incoming, getItemKeyRef.current);
        const nextCursor = getNextCursorRef.current(page, merged) ?? null;
        return {
          ...prev,
          items: merged,
          lastPage: page,
          nextCursor,
          loadingMore: false,
          moreError: null,
        };
      });
    } catch (err) {
      if (ctrl.signal.aborted || isAbortError(err) || reqSeq !== reqSeqRef.current) return;
      const error = err instanceof Error ? err : new Error(String(err));
      setState((prev) =>
        prev.key === activeKey ? { ...prev, loadingMore: false, moreError: error } : prev
      );
    } finally {
      if (moreAbortRef.current === ctrl) moreAbortRef.current = null;
      if (reqSeq === reqSeqRef.current) {
        loadingMoreRef.current = false;
      }
    }
  }, [activeKey]);

  loadMoreRef.current = loadMore;

  const refetch = useCallback(() => executeFirstPage(true), [executeFirstPage]);

  // Never leak items from a previous key unless `keepPreviousData` is enabled.
  if (state.key !== activeKey) {
    if (keepPreviousData && activeKey && state.items.length > 0) {
      return {
        items: state.items,
        firstPage: state.firstPage,
        lastPage: state.lastPage,
        nextCursor: null,
        hasMore: false,
        loading: true,
        loadingMore: false,
        error: null,
        moreError: null,
        loadMore,
        refetch,
      };
    }
    return {
      items: [],
      firstPage: undefined,
      lastPage: undefined,
      nextCursor: null,
      hasMore: false,
      loading: Boolean(activeKey),
      loadingMore: false,
      error: null,
      moreError: null,
      loadMore,
      refetch,
    };
  }

  return {
    items: state.items,
    firstPage: state.firstPage,
    lastPage: state.lastPage,
    nextCursor: state.nextCursor,
    hasMore: state.nextCursor != null && !state.loading,
    loading: state.loading,
    loadingMore: state.loadingMore,
    error: state.error,
    moreError: state.moreError,
    loadMore,
    refetch,
  };
}
