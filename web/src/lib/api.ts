import { useEffect, useState } from 'react';
import type { RecentSearchEntry } from './ui-types';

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

/**
 * Validates that a History API navigation target is a same-origin root-relative path.
 * Rejects protocol-relative URLs (`//...`), backslashes, control characters, and cross-origin resolutions.
 */
export function sanitizeInternalPath(
  raw: string | null | undefined,
  fallback = '/chat'
): string {
  if (
    typeof raw !== 'string' ||
    !raw.startsWith('/') ||
    raw.startsWith('//') ||
    raw.includes('\\')
  ) {
    return fallback;
  }
  if (/[\u0000-\u001F\u007F]/.test(raw)) {
    return fallback;
  }
  if (typeof window !== 'undefined' && window.location?.origin && window.location.origin !== 'null') {
    try {
      const resolved = new URL(raw, window.location.origin);
      if (resolved.origin !== window.location.origin) {
        return fallback;
      }
    } catch {
      return fallback;
    }
  }
  return raw;
}

export function navigate(to: string, { replace = false }: { replace?: boolean } = {}): void {
  const safeTo = sanitizeInternalPath(to, '/chat');
  const cur = window.location.pathname + window.location.search;
  if (cur === safeTo) return;
  if (replace) window.history.replaceState(null, '', safeTo);
  else window.history.pushState(null, '', safeTo);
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

// ---- Auth-aware API client & connectivity hooks ----

let onUnauthorized: (() => void) | null = null;
export function setUnauthorizedHandler(fn: (() => void) | null): void {
  onUnauthorized = fn;
}

let onNetworkDisconnect: (() => void) | null = null;
let onNetworkReachable: (() => void) | null = null;
const reconnectListeners = new Set<() => void>();

export function setConnectivityHandlers(handlers: {
  onDisconnect: (() => void) | null;
  onReachable: (() => void) | null;
}): void {
  onNetworkDisconnect = handlers.onDisconnect;
  onNetworkReachable = handlers.onReachable;
}

export function subscribeReconnect(fn: () => void): () => void {
  reconnectListeners.add(fn);
  return () => {
    reconnectListeners.delete(fn);
  };
}

export function emitReconnect(): void {
  reconnectListeners.forEach((fn) => fn());
}

export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message?: string) {
    super(message || `HTTP ${status}`);
    this.status = status;
  }
}

export function isConnectivityError(err: unknown, url = ''): boolean {
  if (err instanceof TypeError) return true;
  if (err instanceof ApiError) {
    if (err.status === 503 && url.startsWith('/api/admin/maintenance/enrich')) {
      return false;
    }
    return err.status === 502 || err.status === 503 || err.status === 504;
  }
  return false;
}

export async function apiFetch(url: string, opts: RequestInit = {}): Promise<Response> {
  let resp: Response;
  try {
    resp = await fetch(url, {
      credentials: 'same-origin',
      ...opts,
    });
  } catch (err) {
    if (err instanceof TypeError && !url.startsWith('/api/auth/')) {
      onNetworkDisconnect?.();
    }
    throw err;
  }
  if (resp.status === 401) {
    if (onUnauthorized && !url.startsWith('/api/auth/')) {
      onUnauthorized();
    }
    throw new ApiError(401, 'unauthorized');
  }
  if (!resp.ok) {
    const txt = await resp.text().catch(() => '');
    const apiErr = new ApiError(resp.status, txt || `HTTP ${resp.status}`);
    if (!url.startsWith('/api/auth/') && isConnectivityError(apiErr, url)) {
      onNetworkDisconnect?.();
    }
    throw apiErr;
  }
  if (!url.startsWith('/api/auth/')) {
    onNetworkReachable?.();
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

// ---- Formatting & Helpers ----

const WEEKDAYS = ['周日', '周一', '周二', '周三', '周四', '周五', '周六'] as const;

export function getLocalTzOffsetMins(): number {
  return -new Date().getTimezoneOffset();
}

export function fmtTime(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

/** Always includes year: `2026年12月24日` */
export function fmtFullDate(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}年${d.getMonth() + 1}月${d.getDate()}日`;
}

/** Same year -> `12月24日`; other years -> `2025年7月19日` */
export function fmtDate(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const now = new Date();
  if (d.getFullYear() === now.getFullYear()) {
    return `${d.getMonth() + 1}月${d.getDate()}日`;
  }
  return `${d.getFullYear()}年${d.getMonth() + 1}月${d.getDate()}日`;
}

/** Today -> `12:15`; yesterday -> `昨天`; this year -> `12月24日`; prior years -> `2025年7月19日` */
export function fmtShortDate(ts: number | null | undefined): string {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const now = new Date();
  const sameDay = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  if (sameDay(d, now)) {
    return fmtTime(ts);
  }
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1);
  if (sameDay(d, yesterday)) {
    return '昨天';
  }
  return fmtDate(ts);
}

/** `2026年12月24日 12:15` (or `12月24日 12:15` when `compactThisYear` is true) */
export function fmtFullDateTime(
  ts: number | null | undefined,
  { compactThisYear = false }: { compactThisYear?: boolean } = {}
): string {
  if (!ts) return '—';
  const datePart = compactThisYear ? fmtDate(ts) : fmtFullDate(ts);
  return `${datePart} ${fmtTime(ts)}`;
}

/** Relative sync/maintenance timestamp from Unix milliseconds: `今天 12:31`, `昨天 04:10`, `12月24日 04:10`, or `2025年7月19日` */
export function fmtSyncTime(ms: number | null | undefined): string {
  if (!ms) return '—';
  const ts = Math.floor(ms / 1000);
  const d = new Date(ms);
  const now = new Date();
  const sameDay = (a: Date, b: Date) =>
    a.getFullYear() === b.getFullYear() &&
    a.getMonth() === b.getMonth() &&
    a.getDate() === b.getDate();
  if (sameDay(d, now)) return `今天 ${fmtTime(ts)}`;
  const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1);
  if (sameDay(d, yesterday)) return `昨天 ${fmtTime(ts)}`;
  if (d.getFullYear() === now.getFullYear()) return `${fmtDate(ts)} ${fmtTime(ts)}`;
  return fmtFullDate(ts);
}

/** Chat timeline divider: `12月25日 周五` (this year) or `2025年7月19日 周六` (prior year) */
export function fmtDateDivider(ts: number): string {
  const d = new Date(ts * 1000);
  return `${fmtDate(ts)} ${WEEKDAYS[d.getDay()]}`;
}

export function fmtDateKey(ts: number): string {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
}

export function fmtMonthKey(ts: number): string {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
}

export function fmtMonthLabel(ym: string | null | undefined): string {
  const m = /^(\d{4})-(\d{2})$/.exec(ym || '');
  if (!m) return ym || '';
  return `${m[1]}年${Number(m[2])}月`;
}

export function dayToLocalUnixStart(ymd: string): number | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(ymd || '');
  if (!m) return null;
  const d = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]), 0, 0, 0, 0);
  return Math.floor(d.getTime() / 1000);
}

export function fmtDuration(ms: number | null | undefined): string {
  if (!ms || ms <= 0) return '0:00';
  const totalSec = Math.round(ms / 1000);
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

export function fmtBytes(bytes: number | null | undefined): string {
  if (bytes == null) return '';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

export function currencySymbol(currency = 'CNY'): string {
  const code = (currency || 'CNY').toUpperCase();
  if (code === 'CNY' || code === 'RMB' || code === 'JPY') return '¥';
  if (code === 'USD') return '$';
  if (code === 'EUR') return '€';
  if (code === 'GBP') return '£';
  if (code === 'HKD') return 'HK$';
  return `${code} `;
}

export function fmtMinorMoney(minor: number, scale = 2, currency = 'CNY'): string {
  const neg = minor < 0;
  const abs = Math.abs(minor || 0);
  const factor = Math.pow(10, scale);
  const val = (abs / factor).toLocaleString('en-US', {
    minimumFractionDigits: scale,
    maximumFractionDigits: scale,
  });
  return `${neg ? '-' : ''}${currencySymbol(currency)}${val}`;
}

export function monthToUnixRange(ym: string | null | undefined): {
  after: number | null;
  before: number | null;
} {
  const m = /^(\d{4})-(\d{2})$/.exec(ym || '');
  if (!m) return { after: null, before: null };
  const year = Number(m[1]);
  const month = Number(m[2]);
  const after = Math.floor(new Date(year, month - 1, 1, 0, 0, 0, 0).getTime() / 1000);
  const before = Math.floor(new Date(year, month, 1, 0, 0, 0, 0).getTime() / 1000);
  return { after, before };
}

/**
 * Copies plain text to the clipboard using `navigator.clipboard.writeText` first,
 * falling back to an off-screen textarea and `document.execCommand('copy')` on
 * non-HTTPS origins or restricted contexts.
 */
export async function copyText(text: string): Promise<boolean> {
  if (!text) return false;
  if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Fall through to legacy textarea copy.
    }
  }
  if (typeof document === 'undefined' || !document.body) return false;
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.setAttribute('readonly', '');
  ta.style.position = 'fixed';
  ta.style.top = '-9999px';
  ta.style.left = '-9999px';
  ta.style.opacity = '0';
  const prevFocus = document.activeElement as HTMLElement | null;
  document.body.appendChild(ta);
  try {
    ta.focus();
    ta.select();
    ta.setSelectionRange(0, text.length);
    return document.execCommand('copy');
  } catch {
    return false;
  } finally {
    ta.remove();
    if (prevFocus && prevFocus.isConnected && typeof prevFocus.focus === 'function') {
      prevFocus.focus({ preventScroll: true });
    }
  }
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

const SHA256_HEX_RE = /^[0-9a-f]{64}$/;
const BIDI_CONTROL_RE = /[\u202A-\u202E\u2066-\u2069\u200E\u200F\u061C]/g;
const CONTROL_CHAR_RE = /[\u0000-\u001F\u007F-\u009F\u2028\u2029]/g;
const PATH_SEP_RE = /[/\\]/g;
const RESERVED_OS_FILENAME_RE = /^(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(?:\.|$)/i;
const MAX_DOWNLOAD_FILENAME_LEN = 200;

function truncateCodeUnits(str: string, maxUnits: number): string {
  if (str.length <= maxUnits) return str;
  let end = maxUnits;
  // Avoid splitting a UTF-16 surrogate pair at the truncation boundary.
  if (end > 0) {
    const code = str.charCodeAt(end - 1);
    if (code >= 0xd800 && code <= 0xdbff) {
      end -= 1;
    }
  }
  return str.slice(0, end);
}

function cleanFilenameSegment(raw: string): string {
  let name = raw
    .replace(BIDI_CONTROL_RE, '')
    .replace(CONTROL_CHAR_RE, '')
    .replace(PATH_SEP_RE, '')
    .replace(/^[\s.]+/, '')
    .replace(/[\s.]+$/, '');

  if (!name) return '';

  if (RESERVED_OS_FILENAME_RE.test(name)) {
    name = `_${name}`;
  }

  if (name.length > MAX_DOWNLOAD_FILENAME_LEN) {
    const lastDot = name.lastIndexOf('.');
    const hasReasonableExt = lastDot > 0 && name.length - lastDot <= 16;
    if (hasReasonableExt) {
      const ext = name.slice(lastDot);
      const maxStemLen = MAX_DOWNLOAD_FILENAME_LEN - ext.length;
      const stem = truncateCodeUnits(name.slice(0, lastDot), maxStemLen).replace(/[\s.]+$/, '');
      name = stem
        ? `${stem}${ext}`
        : truncateCodeUnits(name, MAX_DOWNLOAD_FILENAME_LEN).replace(/[\s.]+$/, '');
    } else {
      name = truncateCodeUnits(name, MAX_DOWNLOAD_FILENAME_LEN).replace(/[\s.]+$/, '');
    }
    if (RESERVED_OS_FILENAME_RE.test(name)) {
      name = `_${truncateCodeUnits(name, MAX_DOWNLOAD_FILENAME_LEN - 1).replace(/[\s.]+$/, '')}`;
    }
  }

  return name;
}

/**
 * Sanitizes an untrusted attachment filename for safe display and `<a download>` attributes.
 * Strips Unicode BiDi overrides/isolates, ASCII/C1 control characters, path separators,
 * leading/trailing dots and whitespace, guards Windows reserved names, and caps length.
 */
export function sanitizeDownloadFilename(
  raw: string | null | undefined,
  fallback = 'file'
): string {
  const safeFallback =
    typeof fallback === 'string' ? cleanFilenameSegment(fallback) || 'file' : 'file';
  if (typeof raw !== 'string') return safeFallback;
  return cleanFilenameSegment(raw) || safeFallback;
}

export function blobUrl(
  sha: string | null | undefined,
  { thumb = null, raw = false }: { thumb?: number | null; raw?: boolean } = {}
): string {
  if (typeof sha !== 'string') return '';
  const cleanSha = sha.trim().toLowerCase();
  if (!SHA256_HEX_RE.test(cleanSha)) return '';
  const p = new URLSearchParams();
  if (thumb && thumb > 0) {
    // Backend allowlists longest-edge thumbnail buckets: 240, 480, 800
    const bucket = thumb <= 240 ? 240 : thumb <= 480 ? 480 : 800;
    p.set('thumb', String(bucket));
  }
  if (raw) p.set('raw', '1');
  const q = p.toString();
  return `/blob/${cleanSha}${q ? `?${q}` : ''}`;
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
