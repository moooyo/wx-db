import { Fragment } from 'preact';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { ChevronRight } from 'lucide-preact';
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
  ShowToastFn,
  SolitaireRow,
} from '../lib/ui-types';
import {
  Avatar,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../components/Motion';

export interface ArchivePageProps {
  tabParam: string | null;
  showToast: ShowToastFn;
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
    .map((l) => l.replace(/^\d+[.、)\s]+/, '').trim())
    .filter(Boolean);
}

export function ArchivePage({ tabParam, showToast }: ArchivePageProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const mem = !tabParam ? getPageState<ArchiveMemState>('archive:state') : undefined;

  const [tab, setTab] = useState<ArchiveTab>(parseTab(tabParam) ?? mem?.tab ?? 'status');
  const [pack, setPack] = useState<string>(mem?.pack ?? 'all');
  const [dir, setDir] = useState<'all' | 'in' | 'out'>(mem?.dir ?? 'all');
  const [justDone, setJustDone] = useState<Record<string, boolean>>({});
  const [pendingJobs, setPendingJobs] = useState<Record<string, { label: string; prevRuns: number }>>(
    {}
  );
  const [syncRunningJob, setSyncRunningJob] = useState<string | null>(null);
  const [enrichUnavailable, setEnrichUnavailable] = useState(false);
  const prevRunningRef = useRef<Record<string, boolean>>({});
  const pendingJobsRef = useRef<Record<string, { label: string; prevRuns: number }>>({});

  useEffect(() => {
    const parsed = parseTab(tabParam);
    if (parsed) {
      setTab(parsed);
    } else if (!tabParam && tab !== 'status') {
      navigate(`/archive?tab=${tab}`, { replace: true });
    }
  }, [tabParam, tab]);

  useEffect(() => {
    savePageState<ArchiveMemState>('archive:state', { tab, pack, dir });
  }, [tab, pack, dir]);

  useLayoutEffect(() => {
    const sc = scrRef.current;
    if (!sc) return;
    sc.scrollTop = getSavedScroll(`archive:${tab}`);
  }, [tab]);

  // Status & maintenance jobs
  const { data: status, refetch: refetchStatus } = useQuery<ArchiveStatusResponse>(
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
    const labels: Record<string, string> = {
      verify: '校验完整性',
      'flush-index': '更新检索索引',
      rebuild: '重建检索索引',
      'fetch-articles': '抓取文章',
      'fetch-emoticons': '下载表情原图',
      enrich: '识别图片与语音',
    };
    const next: Record<string, boolean> = {};
    const completedKeys: string[] = [];
    for (const [k, j] of Object.entries(jobs)) {
      next[k] = j.running;
      const pend = pending[k];
      const finishedFromRunning = prev[k] && !j.running;
      const finishedFast = Boolean(pend && !j.running && j.run_count > pend.prevRuns);
      if (finishedFromRunning || finishedFast) {
        if (pend) completedKeys.push(k);
        if (j.last_error) {
          showToast(`${labels[k] || pend?.label || k}失败`, 'error');
        } else {
          setJustDone((d) => ({ ...d, [k]: true }));
          showToast(`${labels[k] || pend?.label || k}已完成`);
          refetchStatus();
        }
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
  }, [maint, jobs, showToast, refetchStatus]);

  // Poll maintenance job status every 2 seconds while any job is running
  useEffect(() => {
    if (tab !== 'status' || !hasRunningJob) return;
    const iv = window.setInterval(() => {
      void refetchJobs();
    }, 2000);
    return () => window.clearInterval(iv);
  }, [tab, hasRunningJob, refetchJobs]);

  const markPending = useCallback((jobKey: string, label: string, prevRuns: number) => {
    const next = { ...pendingJobsRef.current, [jobKey]: { label, prevRuns } };
    pendingJobsRef.current = next;
    setPendingJobs(next);
  }, []);

  const startJob = useCallback(
    async (jobKey: string, label: string) => {
      const prevRuns = jobs[jobKey]?.run_count ?? 0;
      setJustDone((d) => (d[jobKey] ? { ...d, [jobKey]: false } : d));

      if (jobKey === 'flush-index') {
        // flush-index is synchronous on the server (no ?async=1)
        setSyncRunningJob(jobKey);
        try {
          await apiPost('/api/admin/maintenance/flush-index');
          prevRunningRef.current[jobKey] = false;
          setJustDone((d) => ({ ...d, [jobKey]: true }));
          showToast(`${label}已完成`);
          void refetchStatus();
          void refetchJobs();
        } catch (e) {
          if (e instanceof ApiError && e.status === 409) {
            markPending(jobKey, label, prevRuns);
            void refetchJobs();
          } else {
            showToast(`${label}失败`, 'error');
          }
        } finally {
          setSyncRunningJob((cur) => (cur === jobKey ? null : cur));
        }
        return;
      }

      try {
        await apiPost(`/api/admin/maintenance/${encodeURIComponent(jobKey)}?async=1`);
        markPending(jobKey, label, prevRuns);
        void refetchJobs();
        window.setTimeout(() => void refetchJobs(), 400);
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          markPending(jobKey, label, prevRuns);
          void refetchJobs();
        } else if (jobKey === 'enrich' && e instanceof ApiError && e.status === 503) {
          setEnrichUnavailable(true);
        } else {
          showToast(`${label}启动失败`, 'error');
        }
      }
    },
    [jobs, markPending, refetchJobs, refetchStatus, showToast]
  );

  // Stickers tab: packages + paginated emoticons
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
    getItems: (p) => (Array.isArray(p) ? p : []),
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
  const { data: reqs, loading: reqsLoading } = useQuery<FriendRequestRow[]>(
    reqsUrl,
    (signal) => apiJson<FriendRequestRow[]>(reqsUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  // Solitaire tab
  const { data: solitaires, loading: solLoading } = useQuery<SolitaireRow[]>(
    tab === 'solitaire' ? '/api/solitaires?limit=100' : null,
    (signal) => apiJson<SolitaireRow[]>('/api/solitaires?limit=100', { signal }),
    { staleTimeMs: 30_000 }
  );

  const stickerPacks = useMemo(() => {
    const items = [{ value: 'all', label: '全部' }];
    (packages || []).forEach((p, idx) => {
      items.push({
        value: p.package_id,
        label: p.name || (p.package_id === 'custom' ? '自己做的' : `表情组 ${idx + 1}`),
      });
    });
    return items;
  }, [packages]);

  const copySticker = async (s: EmoticonRow) => {
    if (!s.blob_sha256) return;
    const url = new URL(blobUrl(s.blob_sha256), window.location.origin).toString();
    try {
      await navigator.clipboard.writeText(url);
      showToast('已复制');
    } catch {
      showToast('已选中表情');
    }
  };

  const maintenanceJobs = useMemo(() => {
    const artTodo = status?.articles_pending || 0;
    const enrUnconfigured = status?.enrich?.configured === false || enrichUnavailable;
    const ocrRemain = Math.max(0, (status?.enrich?.ocr_total || 0) - (status?.enrich?.ocr_done || 0));
    const voiceRemain = Math.max(
      0,
      (status?.enrich?.voice_total || 0) - (status?.enrich?.voice_done || 0)
    );
    const enrRemain = ocrRemain + voiceRemain;

    const defs: Array<{
      key: string;
      name: string;
      idleText: string;
      warn?: boolean;
      unconfigured?: boolean;
    }> = [
      {
        key: 'verify',
        name: '校验完整性',
        idleText: status?.last_verify_ms
          ? `${fmtSyncTime(status.last_verify_ms)} 通过`
          : jobs.verify?.last_run_ms
            ? `${fmtSyncTime(jobs.verify.last_run_ms)} 通过`
            : '未运行',
      },
      {
        key: 'flush-index',
        name: '更新检索索引',
        idleText: status?.index_dirty
          ? `${status.index_dirty} 条待更新`
          : status?.last_ingest_ms
            ? fmtSyncTime(status.last_ingest_ms)
            : '就绪',
        warn: Boolean(status?.index_dirty && status.index_dirty > 0),
      },
      {
        key: 'rebuild',
        name: '重建检索索引',
        idleText: jobs.rebuild?.last_run_ms
          ? fmtDate(Math.floor(jobs.rebuild.last_run_ms / 1000))
          : '就绪',
      },
      {
        key: 'fetch-articles',
        name: '抓取文章',
        idleText: artTodo > 0 ? `${artTodo} 篇待处理` : '全部完成',
        warn: artTodo > 0,
      },
      {
        key: 'fetch-emoticons',
        name: '下载表情原图',
        idleText: jobs['fetch-emoticons']?.last_run_ms
          ? fmtDate(Math.floor(jobs['fetch-emoticons'].last_run_ms / 1000))
          : '就绪',
      },
      {
        key: 'enrich',
        name: '识别图片与语音',
        idleText: enrUnconfigured
          ? ''
          : status
            ? enrRemain > 0
              ? `余 ${enrRemain.toLocaleString('en-US')} 项`
              : '全部完成'
            : '',
        warn: !enrUnconfigured && enrRemain > 0,
        unconfigured: enrUnconfigured,
      },
    ];

    return defs.map((d) => {
      const live = jobs[d.key];
      const running = Boolean(live?.running) || Boolean(pendingJobs[d.key]) || syncRunningJob === d.key;
      const st = d.unconfigured ? '' : justDone[d.key] ? '刚刚完成' : d.idleText;
      return {
        ...d,
        running,
        st,
        warnStyle: d.warn && !justDone[d.key] ? { color: 'var(--warn-ink)' } : undefined,
      };
    });
  }, [status, jobs, justDone, pendingJobs, syncRunningJob, enrichUnavailable]);

  const contentRows = useMemo(() => {
    const fmt = (n: number | undefined) => (n != null ? n.toLocaleString('en-US') : '—');
    return [
      { label: '消息', value: fmt(status?.messages), route: '/chat' },
      { label: '图片、视频与文件', value: fmt(status?.blobs_present), route: '/chat' },
      { label: '联系人与群', value: fmt(status?.contacts), route: '/chat' },
      { label: '朋友圈', value: fmt(status?.moments), route: '/moments' },
      { label: '文章', value: fmt(status?.articles_total), route: '/articles' },
    ];
  }, [status]);

  const ocrDone = status?.enrich?.ocr_done || 0;
  const ocrTotal = status?.enrich?.ocr_total || 0;
  const voiceDone = status?.enrich?.voice_done || 0;
  const voiceTotal = status?.enrich?.voice_total || 0;

  const handleScroll = () => {
    const sc = scrRef.current;
    if (!sc) return;
    saveScroll(`archive:${tab}`, sc.scrollTop);
  };

  return (
    <div
      class="wx gray solo"
      onKeyDown={(e) => {
        if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          navigate('/search');
        }
      }}
    >
      <div class="stage">
        <main class="main" aria-label="档案">
          <div
            ref={scrRef}
            class="scr flow"
            tabIndex={0}
            aria-label="档案内容"
            onScroll={handleScroll}
          >
            <div class="set">
              {tab === 'status' && (
                <>
                  <div class="grp">
                    <div class="job">
                      <span class="grow">同步</span>
                      <span class="v">
                        {status?.last_ingest_ms ? fmtSyncTime(status.last_ingest_ms) : '未同步'}
                      </span>
                    </div>
                    <div class="job">
                      <span class="grow">备份</span>
                      <span class="v">
                        {status?.last_backup_ms ? fmtSyncTime(status.last_backup_ms) : '未配置'}
                      </span>
                    </div>
                    <div class="job">
                      <span class="grow">数据库快照</span>
                      <button
                        type="button"
                        class="run"
                        onClick={() => {
                          const a = document.createElement('a');
                          a.href = '/api/admin/maintenance/snapshot';
                          a.download = 'wx-db-snapshot.sqlite';
                          document.body.appendChild(a);
                          a.click();
                          a.remove();
                          showToast('已开始下载快照');
                        }}
                      >
                        下载
                      </button>
                    </div>
                  </div>

                  <h2>维护</h2>
                  <div class="grp">
                    {maintenanceJobs.map((j) => (
                      <div key={j.key} class="job">
                        <span class="grow">{j.name}</span>
                        {j.running ? (
                          <span class="meter indet" style={{ width: '110px' }}>
                            <i />
                          </span>
                        ) : j.st ? (
                          <span class="v" style={j.warnStyle}>
                            {j.st}
                          </span>
                        ) : null}
                        <button
                          type="button"
                          class="run"
                          disabled={j.running || j.unconfigured}
                          aria-label={
                            j.unconfigured
                              ? `${j.name}未配置`
                              : j.running
                                ? `${j.name}运行中`
                                : `运行${j.name}`
                          }
                          onClick={() => void startJob(j.key, j.name)}
                        >
                          {j.running ? '运行中' : j.unconfigured ? '未配置' : '运行'}
                        </button>
                      </div>
                    ))}
                  </div>

                  <h2>内容</h2>
                  <div class="grp">
                    {contentRows.map((n) => (
                      <button
                        key={n.label}
                        type="button"
                        class="job"
                        onClick={() => navigate(n.route)}
                      >
                        <span class="grow">{n.label}</span>
                        <span class="v">{n.value}</span>
                        <ChevronRight
                          size={12}
                          strokeWidth={2}
                          aria-hidden="true"
                          style={{ color: 'var(--faint)' }}
                        />
                      </button>
                    ))}
                  </div>

                  <h2>识别与文件</h2>
                  <div class="grp">
                    <div class="job">
                      <span class="grow">图片文字</span>
                      <span class="v">
                        {ocrDone.toLocaleString('en-US')} / {ocrTotal.toLocaleString('en-US')}
                      </span>
                    </div>
                    <div class="job">
                      <span class="grow">语音转写</span>
                      <span class="v">
                        {voiceDone.toLocaleString('en-US')} / {voiceTotal.toLocaleString('en-US')}
                      </span>
                    </div>
                    <div class="job">
                      <span class="grow">缺失的文件</span>
                      <span class="v">{(status?.blobs_missing ?? 0).toLocaleString('en-US')}</span>
                    </div>
                    <div class="job">
                      <span class="grow">解码器</span>
                      <span class="v">
                        {status?.enrich?.ffmpeg_available || status?.enrich?.silk_decoder_available
                          ? '就绪'
                          : '未就绪'}
                      </span>
                    </div>
                    <div class="job">
                      <span class="grow">检索耗时</span>
                      <span class="v">
                        {status?.search_p50_ms != null
                          ? `${Math.max(1, Math.round(status.search_p50_ms))} 毫秒`
                          : '暂无'}
                      </span>
                    </div>
                  </div>
                </>
              )}

              {tab === 'stickers' && (
                <>
                  {stickerPacks.length > 1 && (
                    <div
                      class="dirs"
                      style={{
                        maxWidth: '100%',
                        overflowX: 'auto',
                        scrollbarWidth: 'none',
                        borderRadius: '9999px',
                      }}
                    >
                      <div style={{ width: 'max-content' }}>
                        <SegmentedControl
                          items={stickerPacks}
                          value={pack}
                          onChange={setPack}
                          ariaLabel="表情包"
                        />
                      </div>
                    </div>
                  )}
                  {stickersFeed.loading && stickersFeed.items.length === 0 ? (
                    <LoadingState text="载入表情…" />
                  ) : stickersFeed.items.length === 0 ? (
                    <p class="empty">暂无表情</p>
                  ) : (
                    <>
                      <div class="stk">
                        {stickersFeed.items.map((s) => (
                          <button
                            key={s.md5}
                            type="button"
                            aria-label={`复制表情 ${s.caption || ''}`}
                            onClick={() => void copySticker(s)}
                          >
                            {s.blob_sha256 ? (
                              <img
                                src={blobUrl(s.blob_sha256, { thumb: 240 })}
                                alt=""
                                loading="lazy"
                              />
                            ) : (
                              <span
                                class="micro"
                                style={{
                                  width: '100%',
                                  aspectRatio: '1',
                                  borderRadius: '10px',
                                  background: 'var(--fill-2)',
                                  display: 'flex',
                                  alignItems: 'center',
                                  justifyContent: 'center',
                                }}
                              >
                                缺失
                              </span>
                            )}
                          </button>
                        ))}
                      </div>
                      <InfiniteScrollFooter
                        hasMore={stickersFeed.hasMore}
                        loading={stickersFeed.loadingMore}
                        error={Boolean(stickersFeed.moreError)}
                        cursor={stickersFeed.nextCursor != null ? String(stickersFeed.nextCursor) : null}
                        onLoadMore={() => void stickersFeed.loadMore()}
                        compact
                      />
                    </>
                  )}
                </>
              )}

              {tab === 'requests' && (
                <>
                  <div class="dirs">
                    <SegmentedControl
                      items={[
                        { value: 'all', label: '全部' },
                        { value: 'in', label: '收到' },
                        { value: 'out', label: '我发出' },
                      ]}
                      value={dir}
                      onChange={setDir}
                      ariaLabel="方向"
                    />
                  </div>
                  {reqsLoading && !reqs ? (
                    <LoadingState text="载入好友验证…" />
                  ) : !reqs || reqs.length === 0 ? (
                    <p class="empty">暂无好友验证记录</p>
                  ) : (
                    <div class="grp">
                      {reqs.map((r) => {
                        const name = r.remark || r.display_name || r.username || '陌生人';
                        const src = sceneLabel(r.scene);
                        return (
                          <div key={r.id} class="job" style={{ minHeight: '66px' }}>
                            <Avatar
                              id={r.username || String(r.id)}
                              name={name}
                              sha256={r.avatar_sha256}
                              size={44}
                            />
                            <div class="grow" style={{ minWidth: 0 }}>
                              <p style={{ fontWeight: 500 }}>{name}</p>
                              <p class="meta truncate">{r.content || '请求添加好友'}</p>
                            </div>
                            <div style={{ textAlign: 'right', flex: 'none' }}>
                              <p class="meta mono">{fmtDate(r.ts)}</p>
                              {src && <p class="meta">{src}</p>}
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
                  <LoadingState text="载入群接龙…" />
                ) : !solitaires || solitaires.length === 0 ? (
                  <p class="empty">暂无群接龙</p>
                ) : (
                  solitaires.map((s) => {
                    const lines = parseSolitaireLines(s.content);
                    return (
                      <Fragment key={s.sid}>
                        <h2 class="row">
                          <span class="grow">
                            {s.room_title || s.room_id || '群聊'}，{fmtDate(s.active_ts)}
                          </span>
                          {s.room_id && (
                            <button
                              type="button"
                              class="lnk"
                              onClick={() =>
                                navigate(`/chat/${encodeURIComponent(s.room_id!)}`)
                              }
                            >
                              打开会话
                            </button>
                          )}
                        </h2>
                        <div class="grp">
                          <div class="job">
                            <b class="grow" style={{ fontWeight: 600 }}>
                              {s.title || s.header || '群接龙'}
                            </b>
                            <span class="v">{lines.length} 人</span>
                          </div>
                          {lines.map((line, idx) => (
                            <div key={idx} class="job" style={{ minHeight: '42px' }}>
                              <span class="v" style={{ minWidth: '16px', flex: 'none' }}>
                                {idx + 1}
                              </span>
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

          <div class="fh">
            <div class="cap gl">
              <SegmentedControl
                items={[
                  { value: 'status', label: '状态' },
                  { value: 'stickers', label: '表情' },
                  { value: 'requests', label: '好友验证' },
                  { value: 'solitaire', label: '群接龙' },
                ]}
                value={tab}
                onChange={(v) => {
                  setTab(v);
                  setDir('all');
                  navigate(v === 'status' ? '/archive' : `/archive?tab=${v}`, { replace: true });
                }}
                ariaLabel="档案分类"
              />
            </div>
          </div>
        </main>
      </div>
    </div>
  );
}
