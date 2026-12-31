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
  MaintenanceStatusResponse,
  SolitaireRow,
} from '../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../components/Common';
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

function parseSolitaireLines(content: string): string[] {
  return content
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean)
    .map((l) => l.replace(/^\d+[.、．)\s]+/, '').trim())
    .filter(Boolean);
}

function mapJobError(err: string | null | undefined, isEnrich: boolean): string | null {
  if (!err) return null;
  if (isEnrich && /connect|timed out|refused/i.test(err)) {
    return '上次没有完成，识别服务没有回应';
  }
  return '上次没有完成';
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

  useEffect(() => {
    const parsed = parseTab(tabParam);
    if (parsed) setTab(parsed);
    else if (!tabParam && tab !== 'status') {
      navigate(`/archive?tab=${tab}`, { replace: true });
    }
  }, [tabParam, tab]);

  useEffect(() => {
    savePageState<ArchiveMemState>('archive:state', { tab, pack, dir });
  }, [tab, pack, dir]);

  useLayoutEffect(() => {
    if (scrRef.current) scrRef.current.scrollTop = getSavedScroll(`archive:${tab}`);
  }, [tab]);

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

  const { data: maint, refetch: refetchJobs } = useQuery<MaintenanceStatusResponse>(
    tab === 'status' ? '/api/admin/maintenance/status' : null,
    (signal) => apiJson<MaintenanceStatusResponse>('/api/admin/maintenance/status', { signal }),
    { staleTimeMs: 4_000 }
  );

  const jobs = useMemo(() => maint?.jobs || {}, [maint?.jobs]);

  const hasRunningJob = useMemo(
    () =>
      Object.values(jobs).some((j) => j.running) ||
      Object.keys(pendingJobs).length > 0,
    [jobs, pendingJobs]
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
        if (!j.last_error) {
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
          await apiPost('/api/admin/maintenance/flush-index');
          prevRunningRef.current[jobKey] = false;
          setJustDone((d) => ({ ...d, [jobKey]: true }));
          void refetchStatus();
          void refetchJobs();
        } catch (e) {
          if (e instanceof ApiError && e.status === 409) {
            markPending(jobKey, prevRuns);
            void refetchJobs();
          } else {
            fail(`没有运行${label}`, () => void startJob(jobKey, label));
          }
        } finally {
          setSyncRunningJob((cur) => (cur === jobKey ? null : cur));
        }
        return;
      }

      try {
        await apiPost(`/api/admin/maintenance/${encodeURIComponent(jobKey)}?async=1`);
        markPending(jobKey, prevRuns);
        void refetchJobs();
        window.setTimeout(() => void refetchJobs(), 400);
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          markPending(jobKey, prevRuns);
          void refetchJobs();
        } else if (jobKey === 'enrich' && e instanceof ApiError && e.status === 503) {
          setEnrichUnavailable(true);
        } else {
          fail(`没有启动${label}`, () => void startJob(jobKey, label));
        }
      }
    },
    [jobs, markPending, refetchJobs, refetchStatus]
  );

  // Stickers tab
  const { data: packages } = useQuery<EmoticonPackageRow[]>(
    tab === 'stickers' ? '/api/emoticons/packages' : null,
    (signal) => apiJson<EmoticonPackageRow[]>('/api/emoticons/packages', { signal }),
    { staleTimeMs: 60_000 }
  );

  const stickersKey =
    tab === 'stickers'
      ? `/api/emoticons${qs({ package_id: pack === 'all' ? undefined : pack, limit: 120 })}`
      : null;

  const stickersFeed = useInfiniteQuery<EmoticonRow[], EmoticonRow, number>({
    key: stickersKey,
    enabled: Boolean(stickersKey),
    keepPreviousData: true,
    fetchPage: (offset, signal) =>
      apiJson<EmoticonRow[]>(
        `/api/emoticons${qs({
          package_id: pack === 'all' ? undefined : pack,
          offset: offset ?? 0,
          limit: 120,
        })}`,
        { signal }
      ),
    getItems: (p) => (Array.isArray(p) ? p.filter((s) => Boolean(s.blob_sha256)) : []),
    getNextCursor: (p, allItems) => {
      if (!Array.isArray(p) || p.length < 120) return null;
      return allItems.length;
    },
    getItemKey: (s) => s.md5,
  });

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
    try {
      if (typeof ClipboardItem !== 'undefined' && navigator.clipboard?.write) {
        const resp = await fetch(url, { credentials: 'same-origin' });
        const blob = await resp.blob();
        if (blob.type === 'image/png') {
          await navigator.clipboard.write([new ClipboardItem({ 'image/png': blob })]);
          say('已复制');
          return;
        }
      }
      await navigator.clipboard.writeText(url);
      say('已复制');
    } catch {
      try {
        await navigator.clipboard.writeText(url);
        say('已复制');
      } catch {
        fail('没有复制');
      }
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
        jobKey: 'enrich',
        name: '识别图片文字',
        st: enrUnconfigured ? '未配置' : `${ocrDone} / ${ocrTotal}`,
        unconfigured: enrUnconfigured,
        isEnrich: true,
      },
      {
        id: 'voice',
        jobKey: 'enrich',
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
      const why = !running && !d.unconfigured ? mapJobError(live?.last_error, Boolean(d.isEnrich)) : null;
      return {
        ...d,
        running,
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
    (tab === 'stickers' && Boolean(stickersFeed.error) && stickersFeed.items.length === 0) ||
    (tab === 'requests' && Boolean(reqsError) && !reqs) ||
    (tab === 'solitaire' && Boolean(solError) && !solitaires);

  return (
    <Page className="gray solo">
      <div className="stage">
        <main className="main" aria-label="档案">
          {hasMissError ? (
            <Status kind="miss" onRetry={onRetryLink} />
          ) : (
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
                            <span className={`v${j.warn ? ' warn' : ''}`}>{j.st}</span>
                            {!j.unconfigured && (
                              <button
                                type="button"
                                className="run"
                                disabled={j.running}
                                aria-label={
                                  j.running
                                    ? `${j.name}运行中`
                                    : `${j.why ? '重试' : '运行'}${j.name}`
                                }
                                onClick={() => void startJob(j.jobKey, j.name)}
                              >
                                {j.running ? '运行中' : j.why ? '重试' : '运行'}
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
                    {stickersFeed.loading && stickersFeed.items.length === 0 ? (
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
                          const name = r.remark || r.display_name || r.username || '陌生人';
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
                      const lines = parseSolitaireLines(s.content);
                      return (
                        <Fragment key={s.sid}>
                          <h2 className="row">
                            <span className="grow">
                              {s.room_title || s.room_id || '群聊'}，{fmtDate(s.active_ts)}
                            </span>
                            {s.room_id && (
                              <button
                                type="button"
                                className="lnk"
                                onClick={() =>
                                  navigate(`/chat/${encodeURIComponent(s.room_id!)}`)
                                }
                              >
                                打开会话
                              </button>
                            )}
                          </h2>
                          <div className="grp">
                            <div className="job">
                              <b className="grow">{s.title || s.header || '群接龙'}</b>
                              <span className="v">{lines.length} 人</span>
                            </div>
                            {lines.map((line, idx) => (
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
          )}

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
