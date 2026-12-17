import { useEffect, useState } from 'preact/hooks';
import { invalidateQueryCache, runCachedQuery } from './cache';

export { invalidateQueryCache };

export function prefersReducedMotion() {
  return (
    typeof window !== 'undefined' &&
    window.matchMedia &&
    window.matchMedia('(prefers-reduced-motion: reduce)').matches
  );
}

// ---- History API Router ----

const listeners = new Set();

export function getLocation() {
  return {
    pathname: window.location.pathname || '/',
    search: window.location.search || '',
    params: new URLSearchParams(window.location.search || ''),
  };
}

export function navigate(to, { replace = false } = {}) {
  const cur = window.location.pathname + window.location.search;
  if (cur === to) return;
  if (replace) window.history.replaceState(null, '', to);
  else window.history.pushState(null, '', to);
  listeners.forEach((fn) => fn(getLocation()));
}

if (typeof window !== 'undefined') {
  window.addEventListener('popstate', () => {
    const loc = getLocation();
    listeners.forEach((fn) => fn(loc));
  });
}

export function useLocation() {
  const [loc, setLoc] = useState(getLocation);
  useEffect(() => {
    listeners.add(setLoc);
    return () => listeners.delete(setLoc);
  }, []);
  return loc;
}

// ---- Auth-aware API client ----

let onUnauthorized = null;
export function setUnauthorizedHandler(fn) {
  onUnauthorized = fn;
}

export class ApiError extends Error {
  constructor(status, message) {
    super(message || `HTTP ${status}`);
    this.status = status;
  }
}

export async function apiFetch(url, opts = {}) {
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

export async function apiJson(url, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  let body = opts.body;
  if (body && typeof body === 'object' && !(body instanceof ArrayBuffer) && !(body instanceof Uint8Array)) {
    headers['Content-Type'] = 'application/json';
    body = JSON.stringify(body);
  }
  const method = (opts.method || 'GET').toUpperCase();
  const resp = await apiFetch(url, { ...opts, headers, body });
  const data = await resp.json();
  if (method !== 'GET' && method !== 'HEAD' && url !== '/api/blobs/refs-batch') {
    invalidateQueryCache();
  }
  return data;
}

export function cachedApiJson(url, { ttlMs = 30_000, signal } = {}) {
  return runCachedQuery(url, () => apiJson(url), { ttlMs, signal });
}

export async function apiBlobRefsBatch(shas, { signal } = {}) {
  const unique = Array.from(new Set((shas || []).filter(Boolean))).slice(0, 64);
  if (unique.length === 0) return { refs: {} };
  return apiJson('/api/blobs/refs-batch', {
    method: 'POST',
    body: { shas: unique },
    signal,
  });
}

export function qs(obj) {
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

export function utf8SpansToCharSpans(text, byteSpans) {
  if (!text || !Array.isArray(byteSpans) || byteSpans.length === 0) return [];
  // Build byte -> char index table once for this snippet.
  const byteToChar = new Map();
  let bytePos = 0;
  let charPos = 0;
  for (const ch of text) {
    byteToChar.set(bytePos, charPos);
    bytePos += encoder.encode(ch).length;
    charPos += ch.length;
  }
  byteToChar.set(bytePos, charPos);

  return byteSpans
    .map(([bs, be]) => {
      const cs = byteToChar.get(bs);
      const ce = byteToChar.get(be);
      if (cs === undefined || ce === undefined || ce <= cs) return null;
      return [cs, ce];
    })
    .filter(Boolean);
}

// ---- Search query parser (quoted phrases + -exclude) ----

export function parseQueryInput(raw) {
  const s = (raw || '').trim();
  if (!s) return { q: '', exclude: [] };
  const positive = [];
  const exclude = [];
  const re = /(-?"[^"]+"|\S+)/g;
  let m;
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

export function loadRecentSearches() {
  try {
    const arr = JSON.parse(localStorage.getItem(RECENT_KEY) || '[]');
    return Array.isArray(arr) ? arr.slice(0, 12) : [];
  } catch {
    return [];
  }
}

export function pushRecentSearch(entry) {
  if (!entry || (!entry.q && !Object.values(entry.filters || {}).some(Boolean))) return;
  const list = loadRecentSearches().filter(
    (it) => !(it.q === entry.q && JSON.stringify(it.filters || {}) === JSON.stringify(entry.filters || {}))
  );
  list.unshift({ ...entry, ts: Date.now() });
  try {
    localStorage.setItem(RECENT_KEY, JSON.stringify(list.slice(0, 12)));
  } catch {
    // ignore quota errors
  }
}

export function removeRecentSearch(idx) {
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

const WEEKDAYS = ['周日', '周一', '周二', '周三', '周四', '周五', '周六'];

export function fmtTime(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

export function fmtFullDate(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day}`;
}

export function fmtShortDate(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const now = new Date();
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  if (y === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate()) {
    return fmtTime(ts);
  }
  if (y === now.getFullYear()) return `${m}.${day}`;
  return `${y}.${m}.${day}`;
}

export function fmtFullDateTime(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day} ${fmtTime(ts)}:${String(d.getSeconds()).padStart(2, '0')}`;
}

export function fmtDateDivider(ts) {
  const d = new Date(ts * 1000);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  return `${y}.${m}.${day} · ${WEEKDAYS[d.getDay()]}`;
}

export function fmtDateKey(ts) {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`;
}

export function fmtMonthKey(ts) {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}.${String(d.getMonth() + 1).padStart(2, '0')}`;
}

export function fmtDuration(ms) {
  if (!ms || ms <= 0) return '0:00';
  const totalSec = Math.round(ms / 1000);
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

export function fmtOffset(ms) {
  const totalSec = Math.max(0, Math.floor((ms || 0) / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}`;
}

export function fmtBytes(bytes) {
  if (bytes == null) return '';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`;
}

export function fmtMinorMoney(minor, scale = 2, currency = 'CNY') {
  const neg = minor < 0;
  const abs = Math.abs(minor || 0);
  const factor = Math.pow(10, scale);
  const val = (abs / factor).toLocaleString('en-US', {
    minimumFractionDigits: scale,
    maximumFractionDigits: scale,
  });
  const sym = currency === 'CNY' || currency === 'JPY' ? '¥' : currency === 'USD' ? '$' : `${currency} `;
  return `${neg ? '-' : ''}${sym}${val}`;
}

export function monthToUnixRange(ym) {
  const m = /^(\d{4})-(\d{2})$/.exec(ym || '');
  if (!m) return { after: null, before: null };
  const year = Number(m[1]);
  const month = Number(m[2]);
  const after = Math.floor(Date.UTC(year, month - 1, 1) / 1000);
  const before = Math.floor(Date.UTC(year, month, 1) / 1000);
  return { after, before };
}

export function avatarTone(id) {
  let h = 0;
  const s = String(id || '');
  for (let i = 0; i < s.length; i++) {
    h = (h * 31 + s.charCodeAt(i)) >>> 0;
  }
  return h % 5;
}

export function parseJsonSafe(raw, fallback) {
  if (!raw) return fallback;
  try {
    return JSON.parse(raw);
  } catch {
    return fallback;
  }
}

export function stripLinkCardPrefix(text) {
  return String(text || '').replace(/^\[(?:链接|视频链接|音乐|笔记|卡片)\]\s*/, '');
}

export function extractUrlHost(raw) {
  if (!raw) return '';
  try {
    return new URL(raw).hostname.replace(/^www\./i, '');
  } catch {
    return '';
  }
}

export function blobUrl(sha, { thumb = null, raw = false } = {}) {
  if (!sha) return '';
  const p = new URLSearchParams();
  if (thumb) p.set('thumb', String(thumb));
  if (raw) p.set('raw', '1');
  const q = p.toString();
  return `/blob/${sha}${q ? `?${q}` : ''}`;
}

/**
 * Returns true when a video attachment carries an actual playable video blob
 * rather than only a cover thumbnail (`quality === 'thumb'` / `image/*`).
 */
export function isPlayableVideo(att) {
  if (!att || !att.blob_sha256) return false;
  if (att.blob_status && att.blob_status !== 'present') return false;
  if (att.quality && att.quality !== 'original') return false;
  if (att.mime && att.mime.startsWith('image/')) return false;
  return true;
}
