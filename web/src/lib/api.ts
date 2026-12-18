import { useEffect, useState } from 'preact/hooks';
import { queryClient } from './query';
import type { RecentSearchEntry } from './ui-types';

export function invalidateQueryCache(prefix = ''): void {
  queryClient.invalidate(prefix || undefined);
}

export function prefersReducedMotion(): boolean {
  return (
    typeof window !== 'undefined' &&
    typeof window.matchMedia === 'function' &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches
  );
}

// ---- History API Router ----

export interface AppLocation {
  pathname: string;
  search: string;
  params: URLSearchParams;
}

const listeners = new Set<(loc: AppLocation) => void>();

export function getLocation(): AppLocation {
  return {
    pathname: window.location.pathname || '/',
    search: window.location.search || '',
    params: new URLSearchParams(window.location.search || ''),
  };
}

export function navigate(to: string, { replace = false }: { replace?: boolean } = {}): void {
  const cur = window.location.pathname + window.location.search;
  if (cur === to) return;
  if (replace) window.history.replaceState(null, '', to);
  else window.history.pushState(null, '', to);
  const loc = getLocation();
  listeners.forEach((fn) => fn(loc));
}

if (typeof window !== 'undefined') {
  window.addEventListener('popstate', () => {
    const loc = getLocation();
    listeners.forEach((fn) => fn(loc));
  });
}

export function useLocation(): AppLocation {
  const [loc, setLoc] = useState<AppLocation>(getLocation);
  useEffect(() => {
    listeners.add(setLoc);
    return () => {
      listeners.delete(setLoc);
    };
  }, []);
  return loc;
}

// ---- Auth-aware API client ----

let onUnauthorized: (() => void) | null = null;
export function setUnauthorizedHandler(fn: (() => void) | null): void {
  onUnauthorized = fn;
}

export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message?: string) {
    super(message || `HTTP ${status}`);
    this.status = status;
  }
}

export async function apiFetch(url: string, opts: RequestInit = {}): Promise<Response> {
  const resp = await fetch(url, {
    credentials: 'same-origin',
    ...opts,
  });
  if (resp.status === 401) {
    if (onUnauthorized && !url.startsWith('/api/auth/')) {
      onUnauthorized();
    }
    throw new ApiError(401, 'unauthorized');
  }
  if (!resp.ok) {
    const txt = await resp.text().catch(() => '');
    throw new ApiError(resp.status, txt || `HTTP ${resp.status}`);
  }
  return resp;
}

export interface ApiJsonOptions extends Omit<RequestInit, 'body' | 'headers'> {
  headers?: Record<string, string>;
  body?: unknown;
}

export async function apiJson<T = unknown>(url: string, opts: ApiJsonOptions = {}): Promise<T> {
  const headers: Record<string, string> = { ...(opts.headers || {}) };
  let body: BodyInit | null | undefined;
  if (
    opts.body !== undefined &&
    opts.body !== null &&
    typeof opts.body === 'object' &&
    !(opts.body instanceof ArrayBuffer) &&
    !(opts.body instanceof Uint8Array) &&
    !(opts.body instanceof Blob) &&
    !(opts.body instanceof FormData)
  ) {
    headers['Content-Type'] = 'application/json';
    body = JSON.stringify(opts.body);
  } else {
    body = opts.body as BodyInit | null | undefined;
  }
  const resp = await apiFetch(url, { ...opts, headers, body });
  return (await resp.json()) as T;
}

export function apiPost<T = unknown>(
  url: string,
  body?: unknown,
  opts: Omit<ApiJsonOptions, 'method' | 'body'> = {}
): Promise<T> {
  return apiJson<T>(url, { ...opts, method: 'POST', body });
}

export function cachedApiJson<T = unknown>(
  url: string,
  { ttlMs = 30_000, signal }: { ttlMs?: number; signal?: AbortSignal } = {}
): Promise<T> {
  return queryClient.fetch<T>(url, (sig) => apiJson<T>(url, { signal: sig }), {
    staleTimeMs: ttlMs,
    signal,
  });
}

export async function apiBlobRefsBatch(
  shas: Array<string | null | undefined>,
  { signal }: { signal?: AbortSignal } = {}
): Promise<{ refs: Record<string, number> }> {
  const unique = Array.from(new Set((shas || []).filter((s): s is string => Boolean(s)))).slice(
    0,
    64
  );
  if (unique.length === 0) return { refs: {} };
  return apiJson<{ refs: Record<string, number> }>('/api/blobs/refs-batch', {
    method: 'POST',
    body: { shas: unique },
    signal,
  });
}

export function qs(
  obj: Record<string, string | number | boolean | null | undefined> | null | undefined
): string {
  const sp = new URLSearchParams();
  Object.entries(obj || {}).forEach(([k, v]) => {
    if (v !== undefined && v !== null && v !== '' && v !== false) {
      sp.set(k, String(v));
    }
  });
  const s = sp.toString();
  return s ? `?${s}` : '';
}

// ---- UTF-8 byte offsets -> JS UTF-16 char indices ----

const encoder = new TextEncoder();

export function utf8SpansToCharSpans(
  text: string,
  byteSpans: Array<[number, number]> | null | undefined
): Array<[number, number]> {
  if (!text || !Array.isArray(byteSpans) || byteSpans.length === 0) return [];
  const byteToChar = new Map<number, number>();
  let bytePos = 0;
  let charPos = 0;
  for (const ch of text) {
    byteToChar.set(bytePos, charPos);
    bytePos += encoder.encode(ch).length;
    charPos += ch.length;
  }
  byteToChar.set(bytePos, charPos);

  const out: Array<[number, number]> = [];
  for (const [bs, be] of byteSpans) {
    const cs = byteToChar.get(bs);
    const ce = byteToChar.get(be);
    if (cs !== undefined && ce !== undefined && ce > cs) {
      out.push([cs, ce]);
    }
  }
  return out;
}

// ---- Search query parser (quoted phrases + -exclude) ----

export function parseQueryInput(raw: string | null | undefined): { q: string; exclude: string[] } {
  const s = (raw || '').trim();
  if (!s) return { q: '', exclude: [] };
  const positive: string[] = [];
  const exclude: string[] = [];
  const re = /(-?"[^"]+"|\S+)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(s)) !== null) {
    const tok = m[1];
    if (tok.startsWith('-') && tok.length > 1) {
      exclude.push(tok.slice(1).replace(/^"|"$/g, ''));
    } else {
      positive.push(tok);
    }
  }
  return { q: positive.join(' '), exclude };
}

// ---- Recent searches (localStorage) ----

const RECENT_KEY = 'wx_db_recent_searches_v1';

export function loadRecentSearches(): RecentSearchEntry[] {
  try {
    const arr = JSON.parse(localStorage.getItem(RECENT_KEY) || '[]');
    return Array.isArray(arr) ? (arr as RecentSearchEntry[]).slice(0, 12) : [];
  } catch {
    return [];
  }
}

export function pushRecentSearch(entry: RecentSearchEntry): void {
  if (!entry || (!entry.q && !Object.values(entry.filters || {}).some(Boolean))) return;
  const list = loadRecentSearches().filter(
    (it) =>
      !(it.q === entry.q && JSON.stringify(it.filters || {}) === JSON.stringify(entry.filters || {}))
  );
  list.unshift({ ...entry, ts: Date.now() });
  try {
    localStorage.setItem(RECENT_KEY, JSON.stringify(list.slice(0, 12)));
  } catch {
    // ignore quota errors
  }
}

export function removeRecentSearch(idx: number): RecentSearchEntry[] {
  const list = loadRecentSearches();
  list.splice(idx, 1);
  try {
    localStorage.setItem(RECENT_KEY, JSON.stringify(list));
  } catch {
    // ignore
  }
  return list;
}

// ---- Formatting & Helpers ----

const WEEKDAYS = ['周日', '周一', '周二', '周三', '周四', '周五', '周六'] as const;

export function fmtTime(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

export function fmtFullDate(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day}`;
}

export function fmtShortDate(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const now = new Date();
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  if (
    y === now.getFullYear() &&
    d.getMonth() === now.getMonth() &&
    d.getDate() === now.getDate()
  ) {
    return fmtTime(ts);
  }
  if (y === now.getFullYear()) return `${m}.${day}`;
  return `${y}.${m}.${day}`;
}

export function fmtFullDateTime(ts: number | null | undefined): string {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day} ${fmtTime(ts)}:${String(d.getSeconds()).padStart(2, '0')}`;
}

export function fmtDateDivider(ts: number): string {
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day} · ${WEEKDAYS[d.getDay()]}`;
}

export function fmtDateKey(ts: number): string {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`;
}

export function fmtMonthKey(ts: number): string {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}.${String(d.getMonth() + 1).padStart(2, '0')}`;
}

export function fmtDuration(ms: number | null | undefined): string {
  if (!ms || ms <= 0) return '0:00';
  const totalSec = Math.round(ms / 1000);
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

export function fmtOffset(ms: number | null | undefined): string {
  const totalSec = Math.max(0, Math.floor((ms || 0) / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
}

export function fmtBytes(bytes: number | null | undefined): string {
  if (bytes == null) return '';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

export function fmtMinorMoney(minor: number, scale = 2, currency = 'CNY'): string {
  const neg = minor < 0;
  const abs = Math.abs(minor || 0);
  const factor = Math.pow(10, scale);
  const val = (abs / factor).toLocaleString('en-US', {
    minimumFractionDigits: scale,
    maximumFractionDigits: scale,
  });
  const sym =
    currency === 'CNY' || currency === 'JPY'
      ? '¥'
      : currency === 'USD'
        ? '$'
        : `${currency} `;
  return `${neg ? '-' : ''}${sym}${val}`;
}

export function monthToUnixRange(ym: string | null | undefined): {
  after: number | null;
  before: number | null;
} {
  const m = /^(\d{4})-(\d{2})$/.exec(ym || '');
  if (!m) return { after: null, before: null };
  const year = Number(m[1]);
  const month = Number(m[2]);
  const after = Math.floor(Date.UTC(year, month - 1, 1) / 1000);
  const before = Math.floor(Date.UTC(year, month, 1) / 1000);
  return { after, before };
}

export function avatarTone(id: string | number | null | undefined): number {
  let h = 0;
  const s = String(id || '');
  for (let i = 0; i < s.length; i++) {
    h = (h * 31 + s.charCodeAt(i)) >>> 0;
  }
  return h % 5;
}

export function parseJsonSafe<T>(raw: string | null | undefined, fallback: T): T {
  if (!raw) return fallback;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return fallback;
  }
}

export function stripLinkCardPrefix(text: string | null | undefined): string {
  return String(text || '').replace(/^\[(?:链接|视频链接|音乐|笔记|卡片)\]\s*/, '');
}

/**
 * Accepts only `http://` or `https://` URLs (case-insensitive) after trimming.
 * Rejects unsafe schemes such as `javascript:`, `data:`, and `vbscript:`.
 */
export function safeHttpUrl(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!/^https?:\/\//i.test(trimmed)) return null;
  try {
    const parsed = new URL(trimmed);
    return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? trimmed : null;
  } catch {
    return null;
  }
}

export function extractUrlHost(raw: string | null | undefined): string {
  if (!raw) return '';
  try {
    return new URL(raw).hostname.replace(/^www\./i, '');
  } catch {
    return '';
  }
}

export function blobUrl(
  sha: string | null | undefined,
  { thumb = null, raw = false }: { thumb?: number | null; raw?: boolean } = {}
): string {
  if (!sha) return '';
  const p = new URLSearchParams();
  if (thumb) p.set('thumb', String(thumb));
  if (raw) p.set('raw', '1');
  const q = p.toString();
  return `/blob/${sha}${q ? `?${q}` : ''}`;
}

export interface VideoLikeAttachment {
  blob_sha256?: string | null;
  blob_status?: string | null;
  quality?: string | null;
  mime?: string | null;
}

/**
 * Returns true when a video attachment carries an actual playable video blob
 * rather than only a cover thumbnail (`quality === 'thumb'` / `image/*`).
 */
export function isPlayableVideo(att: VideoLikeAttachment | null | undefined): boolean {
  if (!att || !att.blob_sha256) return false;
  if (att.blob_status && att.blob_status !== 'present') return false;
  if (att.quality && att.quality !== 'original') return false;
  if (att.mime && att.mime.startsWith('image/')) return false;
  return true;
}
