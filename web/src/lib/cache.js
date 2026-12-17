// Lightweight bounded TTL + in-flight deduplicating GET query cache.
const MAX_CACHE_ENTRIES = 128;
const DEFAULT_TTL_MS = 30_000;

/** @type {Map<string, { value: any, expiresAt: number }>} */
const entries = new Map();
/** @type {Map<string, Promise<any>>} */
const inflight = new Map();

function pruneIfNeeded() {
  if (entries.size < MAX_CACHE_ENTRIES) return;
  const now = Date.now();
  for (const [k, v] of entries) {
    if (v.expiresAt <= now) entries.delete(k);
  }
  while (entries.size >= MAX_CACHE_ENTRIES) {
    const oldest = entries.keys().next().value;
    if (oldest === undefined) break;
    entries.delete(oldest);
  }
}

export function getCachedQuery(key) {
  const hit = entries.get(key);
  if (!hit) return undefined;
  if (hit.expiresAt <= Date.now()) {
    entries.delete(key);
    return undefined;
  }
  // Touch LRU order
  entries.delete(key);
  entries.set(key, hit);
  return hit.value;
}

export function setCachedQuery(key, value, ttlMs = DEFAULT_TTL_MS) {
  pruneIfNeeded();
  entries.delete(key);
  entries.set(key, { value, expiresAt: Date.now() + ttlMs });
}

export function invalidateQueryCache(prefix = '') {
  if (!prefix) {
    entries.clear();
    return;
  }
  for (const k of entries.keys()) {
    if (k.startsWith(prefix)) entries.delete(k);
  }
}

export function runCachedQuery(key, fetcher, { ttlMs = DEFAULT_TTL_MS, signal } = {}) {
  const cached = getCachedQuery(key);
  if (cached !== undefined) {
    return Promise.resolve(cached);
  }
  const existing = inflight.get(key);
  if (existing) {
    if (!signal) return existing;
    return new Promise((resolve, reject) => {
      if (signal.aborted) {
        reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }));
        return;
      }
      const onAbort = () => reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }));
      signal.addEventListener('abort', onAbort, { once: true });
      existing.then(
        (v) => {
          signal.removeEventListener('abort', onAbort);
          resolve(v);
        },
        (e) => {
          signal.removeEventListener('abort', onAbort);
          reject(e);
        }
      );
    });
  }
  const p = Promise.resolve()
    .then(() => fetcher())
    .then((val) => {
      setCachedQuery(key, val, ttlMs);
      return val;
    })
    .finally(() => {
      inflight.delete(key);
    });
  inflight.set(key, p);
  if (!signal) return p;
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }));
      return;
    }
    const onAbort = () => reject(Object.assign(new Error('Aborted'), { name: 'AbortError' }));
    signal.addEventListener('abort', onAbort, { once: true });
    p.then(
      (v) => {
        signal.removeEventListener('abort', onAbort);
        resolve(v);
      },
      (e) => {
        signal.removeEventListener('abort', onAbort);
        reject(e);
      }
    );
  });
}
