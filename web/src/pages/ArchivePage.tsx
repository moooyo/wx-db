import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Page, Tabs, fail, say, type Item } from '../glass/ui';
import {
  ApiError,
  apiJson,
  apiPost,
  blobUrl,
  fmtDate,
  fmtSyncTime,
  navigate,
  qs,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  ArchiveStatusResponse,
  EmoticonPackageRow,
  EmoticonRow,
  FriendRequestRow,
  MaintenanceErrorCode,
  MaintenanceStatusResponse,
  SolitaireRow,
} from '../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../components/Common';
import { parseSolitaireText } from '../components/rich/SocialCards';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';

export interface ArchivePageProps {
  tabParam: string | null;
  stale: boolean;
  onRetryLink: () => void;
  isOffline: boolean;
}

type ArchiveTab = 'status' | 'stickers' | 'requests' | 'solitaire';

interface ArchiveMemState {
  tab: ArchiveTab;
  pack: string;
  dir: 'all' | 'in' | 'out';
}

interface EmoticonPageResult {
  rows: EmoticonRow[];
  rawCount: number;
  nextOffset: number;
  hasMissingBlob: boolean;
}

const EMOTICON_PAGE_SIZE = 120;
const VALID_TABS: ArchiveTab[] = ['status', 'stickers', 'requests', 'solitaire'];

function parseTab(raw: string | null): ArchiveTab | null {
  if (!raw) return null;
  if (raw === 'jobs') return 'status';
  return VALID_TABS.includes(raw as ArchiveTab) ? (raw as ArchiveTab) : null;
}

function sceneLabel(scene: number | null): string {
  switch (scene) {
    case 1:
      return 'QQ 搜索';
    case 3:
    case 1000003:
      return '微信号搜索';
    case 6:
      return '好友验证';
    case 10:
    case 13:
      return '手机通讯录';
    case 14:
    case 1000014:
      return '群聊';
    case 15:
      return '手机号';
    case 17:
    case 1000017:
      return '名片分享';
    case 18:
      return '附近的人';
    case 25:
      return '漂流瓶';
    case 30:
    case 1000030:
      return '扫一扫';
    case 48:
      return '雷达';
    case 58:
      return '通讯录';
    case 65:
      return '企业微信';
    default:
      return '';
  }
}

function parseArchiveSolitaire(s: SolitaireRow): { title: string; rows: string[] } {
  const content = s.content || '';
  const hashIdx = content.indexOf('#接龙');
  if (hashIdx >= 0) {
    const slice = content.slice(hashIdx);
    const parsed = parseSolitaireText(slice);
    if (parsed) {
      return {
        title: s.title || s.header || parsed.title || '群接龙',
        rows: parsed.rows,
      };
    }
    // Never treat the solitaire marker or header/title lines as participants when numbered rows are absent or non-standard
    const rawLines = slice.split(/\r?\n/);
    const firstRest = rawLines[0].replace(/^#接龙\s*/, '').trim();
    const headerLines: string[] = firstRest ? [firstRest] : [];
    const rows: string[] = [];
    let inRows = false;
    for (let i = 1; i < rawLines.length; i++) {
      const line = rawLines[i].trim();
      if (!line) continue;
      const m = /^\d+[.、．)]\s*(.+)$/.exec(line);
      if (m) {
        inRows = true;
        rows.push(m[1].trim());
      } else if (!inRows) {
        headerLines.push(line);
      }
    }
    return {
      title: s.title || s.header || headerLines[0] || '群接龙',
      rows,
    };
  }

  const rows = content
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => l.replace(/^\d+[.、．)\s]+/, '').trim())
    .filter(Boolean);
  return {
    title: s.title || s.header || '群接龙',
    rows,
  };
}

function canvasToPngBlob(
  source: CanvasImageSource,
  width: number,
  height: number
): Promise<Blob> {
  return new Promise<Blob>((resolve, reject) => {
    if (width <= 0 || height <= 0) {
      reject(new Error('Invalid image dimensions'));
      return;
    }
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    if (!ctx) {
      reject(new Error('Canvas 2D context unavailable'));
      return;
    }
    ctx.drawImage(source, 0, 0, width, height);
    canvas.toBlob((out) => {
      if (out) resolve(out);
      else reject(new Error('Canvas PNG export failed'));
    }, 'image/png');
  });
}

async function blobToPng(blob: Blob): Promise<Blob> {
  if (blob.type === 'image/png') return blob;
  if (typeof createImageBitmap === 'function') {
    try {
      const bmp = await createImageBitmap(blob);
      try {
        return await canvasToPngBlob(bmp, bmp.width, bmp.height);
      } finally {
        bmp.close();
      }
    } catch {
      // Fall back to HTMLImageElement decoding below
    }
  }
  const objUrl = URL.createObjectURL(blob);
  try {
    const img = await new Promise<HTMLImageElement>((resolve, reject) => {
      const el = new Image();
      el.onload = () => resolve(el);
      el.onerror = () => reject(new Error('Image decode failed'));
      el.src = objUrl;
    });
    return await canvasToPngBlob(
      img,
      img.naturalWidth || img.width,
      img.naturalHeight || img.height
    );
  } finally {
    URL.revokeObjectURL(objUrl);
  }
}

function maintenanceEndpoint(jobKey: string): string {
  if (jobKey === 'enrich-ocr') return '/api/admin/maintenance/enrich?kind=ocr&async=1';
  if (jobKey === 'enrich-transcript') {
    return '/api/admin/maintenance/enrich?kind=transcript&async=1';
  }
  if (jobKey === 'flush-index') return '/api/admin/maintenance/flush-index';
  return `/api/admin/maintenance/${encodeURIComponent(jobKey)}?async=1`;
}

function mapJobError(
  code: MaintenanceErrorCode | null | undefined,
  err: string | null | undefined,
  isEnrich: boolean
): string | null {
  if (!code && !err) return null;
  if (!code) return '上次没有完成';
  switch (code) {
    case 'service_unreachable':
      return isEnrich ? '上次没有完成，识别服务没有回应' : '上次没有完成，外部服务没有回应';
    case 'source_blocked':
      return '上次没有完成，触发微信验证';
    case 'rate_limited':
      return '上次没有完成，请求过于频繁，请稍后重试';
    case 'busy':
      return '上次没有完成，同类任务正在运行';
    case 'cancelled':
      return '上次没有完成，任务被中断';
    case 'io_error':
    case 'internal':
      return '上次没有完成';
    default: {
      const _exhaustive: never = code;
      void _exhaustive;
      return '上次没有完成';
    }
  }
}

export function ArchivePage({ tabParam, stale, onRetryLink, isOffline }: ArchivePageProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const mem = !tabParam ? getPageState<ArchiveMemState>('archive:state') : undefined;

  const [tab, setTab] = useState<ArchiveTab>(parseTab(tabParam) ?? mem?.tab ?? 'status');
  const [pack, setPack] = useState<string>(mem?.pack ?? 'all');
  const [dir, setDir] = useState<'all' | 'in' | 'out'>(mem?.dir ?? 'all');
  const [justDone, setJustDone] = useState<Record<string, boolean>>({});
  const [pendingJobs, setPendingJobs] = useState<Record<string, { prevRuns: number }>>({});
  const [syncRunningJob, setSyncRunningJob] = useState<string | null>(null);
  const [enrichUnavailable, setEnrichUnavailable] = useState(false);

  const prevRunningRef = useRef<Record<string, boolean>>({});
  const pendingJobsRef = useRef<Record<string, { prevRuns: number }>>({});
  const initialRestoredTabRef = useRef<ArchiveTab | null>(
    !tabParam && mem?.tab && mem.tab !== 'status' ? mem.tab : null
  );
  const prevTabParamRef = useRef<string | null>(tabParam);

  // Restore saved tab from pageMemory only once on initial mount when `!tabParam`;
  // subsequent navigations or back-button transitions to bare `/archive` switch cleanly to `status`.
  useEffect(() => {
    const parsed = parseTab(tabParam);
    if (tabParam === prevTabParamRef.current) {
      if (!parsed && initialRestoredTabRef.current) {
        navigate(`/archive?tab=${initialRestoredTabRef.current}`, { replace: true });
      }
      return;
    }
    prevTabParamRef.current = tabParam;
    initialRestoredTabRef.current = null;
    setTab(parsed ?? 'status');
  }, [tabParam]);

  useEffect(() => {
    savePageState<ArchiveMemState>('archive:state', { tab, pack, dir });
  }, [tab, pack, dir]);

  // Status & maintenance jobs
  const {
    data: status,
    loading: statusLoading,
    error: statusError,
    refetch: refetchStatus,
  } = useQuery<ArchiveStatusResponse>(
    tab === 'status' ? '/api/status' : null,
    (signal) => apiJson<ArchiveStatusResponse>('/api/status', { signal }),
    { staleTimeMs: 15_000 }
  );

  const {
    data: maint,
    error: maintError,
    refetch: refetchJobs,
  } = useQuery<MaintenanceStatusResponse>(
    tab === 'status' ? '/api/admin/maintenance/status' : null,
    (signal) => apiJson<MaintenanceStatusResponse>('/api/admin/maintenance/status', { signal }),
    { staleTimeMs: 4_000 }
  );

  const jobs = useMemo(() => maint?.jobs || {}, [maint?.jobs]);

  const hasRunningJob = useMemo(
    () =>
      Object.values(jobs).some((j) => j.running) ||
      Object.keys(pendingJobs).length > 0 ||
      syncRunningJob !== null,
    [jobs, pendingJobs, syncRunningJob]
  );

  useEffect(() => {
    if (!maint) return;
    const prev = prevRunningRef.current;
    const pending = pendingJobsRef.current;
    const next: Record<string, boolean> = {};
    const completedKeys: string[] = [];
    for (const [k, j] of Object.entries(jobs)) {
      next[k] = j.running;
      const pend = pending[k];
      const finishedFromRunning = prev[k] && !j.running;
      const finishedFast = Boolean(pend && !j.running && j.run_count > pend.prevRuns);
      if (finishedFromRunning || finishedFast) {
        if (pend) completedKeys.push(k);
        if (!j.last_error && !j.last_error_code) {
          setJustDone((d) => ({ ...d, [k]: true }));
        }
        void refetchStatus();
      }
    }
    if (completedKeys.length > 0) {
      const copy = { ...pendingJobsRef.current };
      let changed = false;
      for (const k of completedKeys) {
        if (k in copy) {
          delete copy[k];
          changed = true;
        }
      }
      if (changed) {
        pendingJobsRef.current = copy;
        setPendingJobs(copy);
      }
    }
    prevRunningRef.current = next;
  }, [maint, jobs, refetchStatus]);

  // Poll both maintenance status and `/api/status` every 2s while any job is running
  useEffect(() => {
    if (tab !== 'status' || !hasRunningJob) return;
    const iv = window.setInterval(() => {
      void refetchJobs();
      void refetchStatus();
    }, 2000);
    return () => window.clearInterval(iv);
  }, [tab, hasRunningJob, refetchJobs, refetchStatus]);

  const markPending = useCallback((jobKey: string, prevRuns: number) => {
    const next = { ...pendingJobsRef.current, [jobKey]: { prevRuns } };
    pendingJobsRef.current = next;
    setPendingJobs(next);
  }, []);

  const startJob = useCallback(
    async (jobKey: string, label: string) => {
      const prevRuns = jobs[jobKey]?.run_count ?? 0;
      setJustDone((d) => (d[jobKey] ? { ...d, [jobKey]: false } : d));

      if (jobKey === 'flush-index') {
        setSyncRunningJob(jobKey);
        try {
          await apiPost(maintenanceEndpoint(jobKey));
          prevRunningRef.current[jobKey] = false;
          setJustDone((d) => ({ ...d, [jobKey]: true }));
          void refetchStatus();
          void refetchJobs();
        } catch (e) {
          if (e instanceof ApiError && e.status === 409) {
            markPending(jobKey, prevRuns);
            void refetchJobs();
          } else {
            void refetchJobs();
            fail(`没有运行${label}`, () => void startJob(jobKey, label));
          }
        } finally {
          setSyncRunningJob((cur) => (cur === jobKey ? null : cur));
        }
        return;
      }

      try {
        await apiPost(maintenanceEndpoint(jobKey));
        markPending(jobKey, prevRuns);
        void refetchJobs();
        window.setTimeout(() => void refetchJobs(), 400);
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          markPending(jobKey, prevRuns);
          void refetchJobs();
        } else if (
          (jobKey === 'enrich-ocr' || jobKey === 'enrich-transcript') &&
          e instanceof ApiError &&
          e.status === 503
        ) {
          setEnrichUnavailable(true);
        } else {
          fail(`没有启动${label}`, () => void startJob(jobKey, label));
        }
      }
    },
    [jobs, markPending, refetchJobs, refetchStatus]
  );

  // Stickers tab
  const {
    data: packages,
    error: packagesError,
    refetch: refetchPackages,
  } = useQuery<EmoticonPackageRow[]>(
    tab === 'stickers' ? '/api/emoticons/packages' : null,
    (signal) => apiJson<EmoticonPackageRow[]>('/api/emoticons/packages', { signal }),
    { staleTimeMs: 60_000 }
  );

  const stickersKey =
    tab === 'stickers'
      ? `/api/emoticons${qs({ package_id: pack === 'all' ? undefined : pack, limit: EMOTICON_PAGE_SIZE })}`
      : null;

  const stickersFeed = useInfiniteQuery<EmoticonPageResult, EmoticonRow, number>({
    key: stickersKey,
    enabled: Boolean(stickersKey),
    keepPreviousData: true,
    fetchPage: async (cursor, signal) => {
      const offset = cursor ?? 0;
      const raw = await apiJson<EmoticonRow[]>(
        `/api/emoticons${qs({
          package_id: pack === 'all' ? undefined : pack,
          offset,
          limit: EMOTICON_PAGE_SIZE,
        })}`,
        { signal }
      );
      const rows = Array.isArray(raw) ? raw : [];
      return {
        rows,
        rawCount: rows.length,
        nextOffset: offset + rows.length,
        hasMissingBlob: rows.some((s) => !s.blob_sha256),
      };
    },
    getItems: (p) => p.rows.filter((s) => Boolean(s.blob_sha256)),
    getNextCursor: (p) => {
      if (p.rawCount < EMOTICON_PAGE_SIZE) return null;
      // In "all" view the backend orders rows with blobs first, so the first missing blob marks the end
      if (pack === 'all' && p.hasMissingBlob) return null;
      return p.nextOffset;
    },
    getItemKey: (s) => s.md5,
  });

  // If a filtered package page contained only unarchived rows, advance automatically to find saved ones
  useEffect(() => {
    if (
      tab === 'stickers' &&
      stickersFeed.items.length === 0 &&
      stickersFeed.hasMore &&
      !stickersFeed.loading &&
      !stickersFeed.loadingMore &&
      !stickersFeed.moreError &&
      !isOffline
    ) {
      void stickersFeed.loadMore();
    }
  }, [
    tab,
    stickersFeed.items.length,
    stickersFeed.hasMore,
    stickersFeed.loading,
    stickersFeed.loadingMore,
    stickersFeed.moreError,
    stickersFeed.loadMore,
    isOffline,
  ]);

  // Friend requests tab
  const reqsUrl =
    tab === 'requests'
      ? `/api/friend-requests${qs({
          direction: dir === 'all' ? undefined : dir,
          limit: 500,
        })}`
      : null;
  const {
    data: reqs,
    loading: reqsLoading,
    error: reqsError,
    refetch: refetchReqs,
  } = useQuery<FriendRequestRow[]>(
    reqsUrl,
    (signal) => apiJson<FriendRequestRow[]>(reqsUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  // Solitaire tab
  const {
    data: solitaires,
    loading: solLoading,
    error: solError,
    refetch: refetchSolitaires,
  } = useQuery<SolitaireRow[]>(
    tab === 'solitaire' ? '/api/solitaires?limit=100' : null,
    (signal) => apiJson<SolitaireRow[]>('/api/solitaires?limit=100', { signal }),
    { staleTimeMs: 30_000 }
  );

  const stickerPacks: Item[] = useMemo(() => {
    const items: Item[] = [{ v: 'all', n: '全部' }];
    (packages || []).forEach((p, idx) => {
      items.push({
        v: p.package_id,
        n: p.name || (p.package_id === 'custom' ? '自己做的' : `表情组 ${idx + 1}`),
      });
    });
    return items;
  }, [packages]);

  const copySticker = async (s: EmoticonRow) => {
    if (!s.blob_sha256) return;
    const url = new URL(blobUrl(s.blob_sha256), window.location.origin).toString();
    if (typeof ClipboardItem === 'undefined' || !navigator.clipboard?.write) {
      fail('没有复制');
      return;
    }
    const loadPng = async (): Promise<Blob> => {
      const resp = await fetch(url, { credentials: 'same-origin' });
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      const blob = await resp.blob();
      return blobToPng(blob);
    };
    try {
      const pngPromise = loadPng();
      let item: ClipboardItem;
      try {
        item = new ClipboardItem({ 'image/png': pngPromise });
      } catch {
        const pngBlob = await pngPromise;
        item = new ClipboardItem({ 'image/png': pngBlob });
      }
      await navigator.clipboard.write([item]);
      say('已复制');
    } catch {
      fail('没有复制');
    }
  };

  // Seven maintenance rows per spec/06-archive.md & HANDOFF Section 9 (#1, #2, #7)
  const maintenanceJobs = useMemo(() => {
    const artTodo = status?.articles_pending || 0;
    const missingFiles = (status?.blobs_missing || 0) + (status?.corrupt_blobs || 0);
    const enrUnconfigured = status?.enrich?.configured === false || enrichUnavailable;
    const ocrDone = (status?.enrich?.ocr_done || 0).toLocaleString('en-US');
    const ocrTotal = (status?.enrich?.ocr_total || 0).toLocaleString('en-US');
    const voiceDone = (status?.enrich?.voice_done || 0).toLocaleString('en-US');
    const voiceTotal = (status?.enrich?.voice_total || 0).toLocaleString('en-US');

    const verifyTime = justDone.verify
      ? '刚刚'
      : status?.last_verify_ms
        ? fmtSyncTime(status.last_verify_ms)
        : jobs.verify?.last_run_ms
          ? fmtSyncTime(jobs.verify.last_run_ms)
          : null;

    const flushTime = justDone['flush-index']
      ? '刚刚'
      : jobs['flush-index']?.last_run_ms
        ? fmtSyncTime(jobs['flush-index'].last_run_ms)
        : status?.last_ingest_ms
          ? fmtSyncTime(status.last_ingest_ms)
          : null;

    const rebuildTime = justDone.rebuild
      ? '刚刚'
      : jobs.rebuild?.last_run_ms
        ? fmtDate(Math.floor(jobs.rebuild.last_run_ms / 1000))
        : null;

    const emoTime = justDone['fetch-emoticons']
      ? '刚刚'
      : jobs['fetch-emoticons']?.last_run_ms
        ? fmtDate(Math.floor(jobs['fetch-emoticons'].last_run_ms / 1000))
        : null;

    const defs: Array<{
      id: string;
      jobKey: string;
      name: string;
      st: string;
      warn?: boolean;
      unconfigured?: boolean;
      isEnrich?: boolean;
    }> = [
      {
        id: 'verify',
        jobKey: 'verify',
        name: '校验完整性',
        st: verifyTime
          ? missingFiles > 0
            ? `${verifyTime}，缺 ${missingFiles} 个文件`
            : verifyTime
          : missingFiles > 0
            ? `缺 ${missingFiles} 个文件`
            : '还没有运行',
        warn: missingFiles > 0,
      },
      {
        id: 'flush-index',
        jobKey: 'flush-index',
        name: '更新检索索引',
        st:
          status?.index_dirty && status.index_dirty > 0
            ? `${status.index_dirty} 条待更新`
            : flushTime || '还没有运行',
        warn: Boolean(status?.index_dirty && status.index_dirty > 0),
      },
      {
        id: 'rebuild',
        jobKey: 'rebuild',
        name: '重建检索索引',
        st: rebuildTime || '还没有运行',
      },
      {
        id: 'fetch-articles',
        jobKey: 'fetch-articles',
        name: '抓取文章',
        st: artTodo > 0 ? `${artTodo} 篇待处理` : '全部已保存',
        warn: artTodo > 0,
      },
      {
        id: 'fetch-emoticons',
        jobKey: 'fetch-emoticons',
        name: '下载表情原图',
        st: emoTime || '还没有运行',
      },
      {
        id: 'ocr',
        jobKey: 'enrich-ocr',
        name: '识别图片文字',
        st: enrUnconfigured ? '未配置' : `${ocrDone} / ${ocrTotal}`,
        unconfigured: enrUnconfigured,
        isEnrich: true,
      },
      {
        id: 'voice',
        jobKey: 'enrich-transcript',
        name: '转写语音',
        st: enrUnconfigured ? '未配置' : `${voiceDone} / ${voiceTotal}`,
        unconfigured: enrUnconfigured,
        isEnrich: true,
      },
    ];

    return defs.map((d) => {
      const live = jobs[d.jobKey];
      const running =
        Boolean(live?.running) ||
        Boolean(pendingJobs[d.jobKey]) ||
        syncRunningJob === d.jobKey;
      const progress =
        !d.unconfigured && running && live?.running && live.progress && live.progress.total > 0
          ? live.progress
          : null;
      const pct = progress
        ? progress.done >= progress.total
          ? 100
          : Math.min(99, Math.max(0, Math.floor((progress.done / progress.total) * 100)))
        : null;
      const why =
        !running && !d.unconfigured
          ? mapJobError(live?.last_error_code, live?.last_error, Boolean(d.isEnrich))
          : null;
      return {
        ...d,
        running,
        progress,
        pct,
        why,
      };
    });
  }, [status, jobs, justDone, pendingJobs, syncRunningJob, enrichUnavailable]);

  const contentRows = useMemo(() => {
    const fmt = (n: number | undefined) => (n != null ? n.toLocaleString('en-US') : '—');
    return [
      { label: '消息', value: fmt(status?.messages), route: '/chat' },
      { label: '图片、视频与文件', value: fmt(status?.blobs_present), route: '/search?scope=images' },
      { label: '联系人与群', value: fmt(status?.contacts), route: '/chat' },
      { label: '朋友圈', value: fmt(status?.moments), route: '/moments' },
      { label: '文章', value: fmt(status?.articles_total), route: '/articles' },
    ];
  }, [status]);

  const staleDays =
    stale && status?.last_ingest_ms
      ? Math.max(3, Math.floor((Date.now() - status.last_ingest_ms) / 86_400_000))
      : null;

  const hasMissError =
    (tab === 'status' && Boolean(statusError) && !status) ||
    (tab === 'stickers' &&
      Boolean(stickersFeed.error || stickersFeed.moreError) &&
      stickersFeed.items.length === 0) ||
    (tab === 'requests' && Boolean(reqsError) && !reqs) ||
    (tab === 'solitaire' && Boolean(solError) && !solitaires);

  useLayoutEffect(() => {
    if (!hasMissError && scrRef.current) {
      scrRef.current.scrollTop = getSavedScroll(`archive:${tab}`);
    }
  }, [tab, hasMissError]);

  const handleRetryMiss = useCallback(() => {
    onRetryLink();
    if (tab === 'status') {
      if (statusError || !status) void refetchStatus();
      if (maintError || !maint) void refetchJobs();
    } else if (tab === 'stickers') {
      if (packagesError || !packages) void refetchPackages();
      if (stickersFeed.moreError && !stickersFeed.error) {
        void stickersFeed.loadMore();
      } else if (stickersFeed.error || stickersFeed.items.length === 0) {
        void stickersFeed.refetch();
      }
    } else if (tab === 'requests') {
      void refetchReqs();
    } else if (tab === 'solitaire') {
      void refetchSolitaires();
    }
  }, [
    onRetryLink,
    tab,
    statusError,
    status,
    maintError,
    maint,
    packagesError,
    packages,
    stickersFeed.error,
    stickersFeed.moreError,
    stickersFeed.items.length,
    stickersFeed.loadMore,
    stickersFeed.refetch,
    refetchStatus,
    refetchJobs,
    refetchPackages,
    refetchReqs,
    refetchSolitaires,
  ]);

  if (hasMissError) {
    return (
      <Page className="gray solo">
        <Status kind="miss" onRetry={handleRetryMiss} />
      </Page>
    );
  }

  return (
    <Page className="gray solo">
      <div className="stage">
        <main className="main" aria-label="档案">
          <div
            ref={scrRef}
            className="scr flow"
            tabIndex={0}
            aria-label="档案内容"
            onScroll={(e) => saveScroll(`archive:${tab}`, e.currentTarget.scrollTop)}
          >
            <div className="set">
              {tab === 'status' &&
                (statusLoading && !status ? (
                  <Skeleton kind="group" />
                ) : (
                  <>
                    <div className="grp">
                      <div className="job">
                        <span className="grow">
                          同步
                          {staleDays != null && (
                            <span className="meta">
                              Mac 已有 {staleDays} 天没有发来数据，在 WxDbSync 里点“立即同步”
                            </span>
                          )}
                        </span>
                        <span className={`v${staleDays != null ? ' warn' : ''}`}>
                          {status?.last_ingest_ms ? fmtSyncTime(status.last_ingest_ms) : '还没有同步'}
                        </span>
                      </div>
                      <div className="job">
                        <span className="grow">备份</span>
                        <span className="v">
                          {status?.last_backup_ms ? fmtSyncTime(status.last_backup_ms) : '还没有备份'}
                        </span>
                      </div>
                      <div className="job">
                        <span className="grow">数据库快照</span>
                        <a
                          href="/api/admin/maintenance/snapshot"
                          download="wx-db-snapshot.sqlite"
                          className="run"
                          onClick={() => say('已开始下载')}
                        >
                          下载
                        </a>
                      </div>
                    </div>

                    <h2>维护</h2>
                    <div className="grp">
                      {maintenanceJobs.map((j) => (
                        <div key={j.id} className="job">
                          <span className="grow">
                            {j.name}
                            {j.why && <span className="meta">{j.why}</span>}
                          </span>
                          {!j.unconfigured && j.running && j.pct != null ? (
                            <span
                              className="meter"
                              style={{ flex: 'none' }}
                              role="progressbar"
                              aria-valuenow={j.pct}
                              aria-valuemin={0}
                              aria-valuemax={100}
                              aria-valuetext={`${j.progress!.done.toLocaleString('en-US')} / ${j.progress!.total.toLocaleString('en-US')} (${j.pct}%)`}
                              aria-label={`${j.name}进度`}
                            >
                              <i style={{ width: `${j.pct}%` }} />
                            </span>
                          ) : (
                            <span className={`v${j.warn ? ' warn' : ''}`}>{j.st}</span>
                          )}
                          {!j.unconfigured && (
                            <button
                              type="button"
                              className={j.running && j.pct != null ? 'run mono' : 'run'}
                              disabled={j.running}
                              aria-label={
                                j.running
                                  ? j.pct != null
                                    ? `${j.name}运行中 ${j.pct}%`
                                    : `${j.name}运行中`
                                  : `${j.why ? '重试' : '运行'}${j.name}`
                              }
                              onClick={() => void startJob(j.jobKey, j.name)}
                            >
                              {j.running
                                ? j.pct != null
                                  ? `${j.pct}%`
                                  : '运行中'
                                : j.why
                                  ? '重试'
                                  : '运行'}
                            </button>
                          )}
                        </div>
                      ))}
                    </div>

                    <h2>内容</h2>
                    <div className="grp">
                      {contentRows.map((n) => (
                        <button
                          key={n.label}
                          type="button"
                          className="job"
                          onClick={() => navigate(n.route)}
                        >
                          <span className="grow">{n.label}</span>
                          <span className="v">{n.value}</span>
                          <svg className="i xs" viewBox="0 0 24 24" aria-hidden="true">
                            <path d="m9 5 7 7-7 7" />
                          </svg>
                        </button>
                      ))}
                    </div>
                  </>
                ))}

              {tab === 'stickers' && (
                <>
                  {stickerPacks.length > 1 && (
                    <div
                      className="dirs"
                      style={{ overflowX: 'auto', scrollbarWidth: 'none' }}
                    >
                      <Tabs
                        items={stickerPacks}
                        value={pack}
                        onPick={setPack}
                        label="表情包"
                        inline
                      />
                    </div>
                  )}
                  {stickersFeed.items.length === 0 &&
                  (stickersFeed.loading ||
                    stickersFeed.loadingMore ||
                    (stickersFeed.hasMore && !stickersFeed.moreError && !isOffline)) ? (
                    <Skeleton kind="group" />
                  ) : stickersFeed.items.length === 0 ? (
                    <p className="empty">暂无表情</p>
                  ) : (
                    <>
                      <div className="stk">
                        {stickersFeed.items.map((s) => (
                          <button
                            key={s.md5}
                            type="button"
                            className="bare"
                            aria-label={`复制表情 ${s.caption || ''}`}
                            onClick={() => void copySticker(s)}
                          >
                            <img
                              src={blobUrl(s.blob_sha256!, { thumb: 240 })}
                              alt=""
                              loading="lazy"
                            />
                          </button>
                        ))}
                      </div>
                      <InfiniteSentinel
                        hasMore={stickersFeed.hasMore}
                        loading={stickersFeed.loadingMore}
                        error={Boolean(stickersFeed.moreError)}
                        offline={isOffline}
                        cursor={
                          stickersFeed.nextCursor != null ? String(stickersFeed.nextCursor) : null
                        }
                        onLoadMore={() => void stickersFeed.loadMore()}
                      />
                    </>
                  )}
                </>
              )}

              {tab === 'requests' && (
                <>
                  <div className="dirs">
                    <Tabs
                      items={[
                        { v: 'all', n: '全部' },
                        { v: 'in', n: '收到' },
                        { v: 'out', n: '发出' },
                      ]}
                      value={dir}
                      onPick={(v) => setDir(v as 'all' | 'in' | 'out')}
                      label="方向"
                      inline
                    />
                  </div>
                  {reqsLoading && !reqs ? (
                    <Skeleton kind="group" />
                  ) : !reqs || reqs.length === 0 ? (
                    <p className="empty">暂无好友验证记录</p>
                  ) : (
                    <div className="grp">
                      {reqs.map((r) => {
                        const name = r.display_name || r.remark || r.username || '陌生人';
                        const rawSrc = sceneLabel(r.scene);
                        const src =
                          dir === 'all' && r.is_sender
                            ? rawSrc
                              ? `我发出，${rawSrc}`
                              : '我发出'
                            : rawSrc;
                        return (
                          <div key={r.id} className="job tall">
                            <Avatar
                              id={r.username || String(r.id)}
                              name={name}
                              sha256={r.avatar_sha256}
                              size={44}
                            />
                            <div className="grow">
                              <p>{name}</p>
                              <p className="meta truncate">{r.content || '请求添加好友'}</p>
                            </div>
                            <div className="end">
                              <p className="meta mono">{fmtDate(r.ts)}</p>
                              {src && <p className="meta">{src}</p>}
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </>
              )}

              {tab === 'solitaire' &&
                (solLoading && !solitaires ? (
                  <Skeleton kind="group" />
                ) : !solitaires || solitaires.length === 0 ? (
                  <p className="empty">暂无群接龙</p>
                ) : (
                  solitaires.map((s) => {
                    const parsed = parseArchiveSolitaire(s);
                    const activeDate = fmtDate(s.active_ts);
                    return (
                      <Fragment key={s.sid}>
                        <h2 className="row">
                          <span className="grow">
                            {s.room_title || s.room_id || '群聊'}
                            {activeDate ? `，${activeDate}` : ''}
                          </span>
                          {s.room_id && (
                            <button
                              type="button"
                              className="lnk"
                              onClick={() =>
                                navigate(
                                  s.message_id != null
                                    ? `/chat/${encodeURIComponent(s.room_id!)}?around=${s.message_id}`
                                    : `/chat/${encodeURIComponent(s.room_id!)}`
                                )
                              }
                            >
                              打开会话
                            </button>
                          )}
                        </h2>
                        <div className="grp">
                          <div className="job">
                            <b className="grow">{parsed.title}</b>
                            <span className="v">{parsed.rows.length} 人</span>
                          </div>
                          {parsed.rows.map((line, idx) => (
                            <div key={idx} className="job low">
                              <span className="v">{idx + 1}</span>
                              <span>{line}</span>
                            </div>
                          ))}
                        </div>
                      </Fragment>
                    );
                  })
                ))}
            </div>
          </div>

          <span className="fade" aria-hidden="true" />
          <div className="fh">
            <Tabs
              items={[
                { v: 'status', n: '状态' },
                { v: 'stickers', n: '表情' },
                { v: 'requests', n: '好友验证' },
                { v: 'solitaire', n: '群接龙' },
              ]}
              value={tab}
              onPick={(v) => {
                const next = v as ArchiveTab;
                setTab(next);
                setDir('all');
                if (scrRef.current) scrRef.current.scrollTop = 0;
                navigate(next === 'status' ? '/archive' : `/archive?tab=${next}`, {
                  replace: true,
                });
              }}
              label="档案分类"
            />
          </div>
        </main>
      </div>
    </Page>
  );
}
