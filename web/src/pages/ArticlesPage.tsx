import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Action,
  Button,
  Dialog,
  Page,
  Popup,
  Tabs,
  Toolbar,
  at,
  fail,
  say,
  type At,
  type Tool,
} from '../glass/ui';
import {
  ApiError,
  apiJson,
  apiPost,
  blobUrl,
  fmtDate,
  fmtMonthKey,
  fmtMonthLabel,
  navigate,
  parseJsonSafe,
  prefersReducedMotion,
  qs,
  safeHttpUrl,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { queryClient, useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  ArticleDetailResponse,
  ArticleHit,
  ArticleImportResponse,
  ArticleSearchResponse,
} from '../lib/ui-types';
import { ARTICLE_STATE_CHIP, Avatar, InfiniteSentinel } from '../components/Common';
import { Note } from '../components/Note';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';

export interface ArticlesPageProps {
  articleId: number | null;
  stateParam: string | null;
  onRetryLink: () => void;
  isOffline: boolean;
}

type ArticleFilter = 'all' | 'ok' | 'todo' | 'del';

interface ArticlesMemState {
  filter: ArticleFilter;
  selectedId: number | null;
}

function parseStateParam(raw: string | null): ArticleFilter | null {
  if (!raw) return null;
  if (raw === 'all') return 'all';
  if (raw === 'complete' || raw === 'ok') return 'ok';
  if (raw === 'deleted' || raw === 'del') return 'del';
  return 'todo';
}

function filterToStateParam(f: ArticleFilter): string | undefined {
  if (f === 'ok') return 'complete';
  if (f === 'del') return 'deleted';
  if (f === 'todo') return 'todo';
  return undefined;
}

function buildArticlesUrl(id: number | null, f: ArticleFilter): string {
  const path = id != null ? `/articles/${id}` : '/articles';
  return `${path}${qs({ state: filterToStateParam(f) })}`;
}

function estimateReadMinutes(html: string | null | undefined): number {
  if (!html) return 2;
  const text = html.replace(/<[^>]+>/g, '');
  return Math.max(1, Math.round(text.length / 320));
}

export function ArticlesPage({
  articleId,
  stateParam,
  onRetryLink,
  isOffline,
}: ArticlesPageProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const scrRef = useRef<HTMLDivElement>(null);
  const ringRef = useRef<SVGCircleElement>(null);
  const minsRef = useRef<HTMLSpanElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const xhrRef = useRef<XMLHttpRequest | null>(null);

  const [initialMem] = useState<ArticlesMemState | undefined>(() =>
    getPageState<ArticlesMemState>('articles:state')
  );
  const mem = !articleId && !stateParam ? initialMem : undefined;

  const [filter, setFilter] = useState<ArticleFilter>(
    parseStateParam(stateParam) ?? mem?.filter ?? 'all'
  );
  const [selectedId, setSelectedId] = useState<number | null>(
    articleId ?? mem?.selectedId ?? null
  );
  const [mobileReading, setMobileReading] = useState<boolean>(Boolean(articleId));
  const [past, setPast] = useState(false);

  const [notePop, setNotePop] = useState<{ at: At; align: 'start' | 'end' } | null>(null);

  const [queuedMap, setQueuedMap] = useState<Record<number, boolean>>({});
  const [justQueuedId, setJustQueuedId] = useState<number | null>(null);
  const [impOpen, setImpOpen] = useState(false);
  const [impBusy, setImpBusy] = useState(false);
  const [impFileName, setImpFileName] = useState('');
  const [impPct, setImpPct] = useState(0);
  const [impErr, setImpErr] = useState('');

  const isPhone = useCallback(() => {
    const w =
      rootRef.current?.offsetWidth || (typeof window !== 'undefined' ? window.innerWidth : 1200);
    return w <= 760;
  }, []);

  const explicitUrlIdRef = useRef<number | null>(articleId);
  const selfNavRef = useRef<number | null>(null);
  const filterRef = useRef(filter);
  filterRef.current = filter;

  useEffect(() => {
    if (!articleId && !stateParam && mem?.filter && mem.filter !== 'all') {
      navigate(buildArticlesUrl(null, mem.filter), { replace: true });
    }
    if (articleId != null && initialMem?.selectedId !== articleId) {
      saveScroll('articles:read', 0);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    return () => {
      xhrRef.current?.abort();
    };
  }, []);

  const prevStateParamRef = useRef<string | null>(stateParam);
  useEffect(() => {
    if (prevStateParamRef.current === stateParam) return;
    prevStateParamRef.current = stateParam;
    const next = parseStateParam(stateParam) ?? 'all';
    if (next !== filterRef.current) {
      explicitUrlIdRef.current = null;
      setFilter(next);
    }
  }, [stateParam]);

  const prevArticleIdRef = useRef<number | null>(articleId);
  useEffect(() => {
    if (prevArticleIdRef.current === articleId) return;
    prevArticleIdRef.current = articleId;
    if (articleId != null) {
      setSelectedId(articleId);
      if (selfNavRef.current === articleId) {
        selfNavRef.current = null;
      } else {
        explicitUrlIdRef.current = articleId;
        setMobileReading(true);
      }
    } else {
      explicitUrlIdRef.current = null;
      setMobileReading(false);
    }
  }, [articleId]);

  useEffect(() => {
    savePageState<ArticlesMemState>('articles:state', { filter, selectedId });
  }, [filter, selectedId]);

  const openArticle = useCallback(
    (
      id: number,
      {
        enterMobile = true,
        replace = false,
        explicit = true,
      }: { enterMobile?: boolean; replace?: boolean; explicit?: boolean } = {}
    ) => {
      if (explicit) explicitUrlIdRef.current = id;
      setSelectedId(id);
      setNotePop(null);
      setJustQueuedId(null);
      if (enterMobile) setMobileReading(true);
      selfNavRef.current = enterMobile ? null : id;
      navigate(buildArticlesUrl(id, filter), { replace });
    },
    [filter]
  );

  const stateQuery = filterToStateParam(filter);
  const listKey = `/api/articles/search${qs({ state: stateQuery, limit: 60 })}`;
  const articlesFeed = useInfiniteQuery<ArticleSearchResponse, ArticleHit, string>({
    key: listKey,
    keepPreviousData: true,
    fetchPage: (cursor, signal) =>
      apiJson<ArticleSearchResponse>(
        `/api/articles/search${qs({
          state: stateQuery,
          cursor: cursor ?? undefined,
          limit: 60,
          count: cursor ? 'false' : 'true',
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (a) => a.id,
  });

  const articles = articlesFeed.items;
  const refetchArticles = articlesFeed.refetch;
  const listMiss = Boolean(articlesFeed.error && articles.length === 0);

  useEffect(() => {
    if (articlesFeed.loading || articlesFeed.error) return;
    const phone = isPhone();

    if (articles.length === 0) {
      const keepExplicit = selectedId != null && explicitUrlIdRef.current === selectedId;
      if (!keepExplicit) {
        if (selectedId != null) {
          setSelectedId(null);
        }
        if (!phone || !mobileReading) {
          navigate(buildArticlesUrl(null, filter), { replace: true });
        }
      }
      return;
    }

    const inList = selectedId != null && articles.some((a) => a.id === selectedId);
    const keepExplicit = selectedId != null && explicitUrlIdRef.current === selectedId;

    if (selectedId == null || (!inList && !keepExplicit)) {
      const nextId = articles[0].id;
      if (!phone || mobileReading) {
        openArticle(nextId, { enterMobile: mobileReading, replace: true, explicit: false });
      } else {
        setSelectedId(nextId);
      }
    } else if (!phone && articleId == null) {
      selfNavRef.current = selectedId;
      navigate(buildArticlesUrl(selectedId, filter), { replace: true });
    }
  }, [
    articlesFeed.loading,
    articlesFeed.error,
    articles,
    selectedId,
    filter,
    mobileReading,
    articleId,
    isPhone,
    openArticle,
  ]);

  const detailUrl = selectedId != null ? `/api/articles/${selectedId}` : null;
  const {
    data: rawDetail,
    loading: detailLoading,
    error: detailError,
    refetch: refetchDetail,
  } = useQuery<ArticleDetailResponse>(
    detailUrl,
    (signal) => apiJson<ArticleDetailResponse>(detailUrl!, { signal }),
    { staleTimeMs: 30_000 }
  );
  // Suppress stale error/empty states on the transition render before useQuery's effect runs for a new URL.
  const [settledDetailUrl, setSettledDetailUrl] = useState<string | null>(detailUrl);
  useEffect(() => {
    setSettledDetailUrl(detailUrl);
  }, [detailUrl]);

  const isDetailSwitching = settledDetailUrl !== detailUrl;
  const detail = selectedId != null && rawDetail?.id === selectedId ? rawDetail : undefined;
  const activeDetailError = isDetailSwitching ? null : detailError;
  const showReaderSkeleton =
    !detail &&
    !activeDetailError &&
    (detailLoading ||
      isDetailSwitching ||
      selectedId != null ||
      articlesFeed.loading ||
      articles.length > 0);

  const handleRetryList = useCallback(() => {
    onRetryLink();
    void refetchArticles();
  }, [onRetryLink, refetchArticles]);

  const handleRetryDetail = useCallback(() => {
    onRetryLink();
    void refetchDetail();
  }, [onRetryLink, refetchDetail]);

  const noteText = detail?.note || '';
  const tagList = useMemo(
    () => parseJsonSafe<string[]>(detail?.tags_json, []),
    [detail?.tags_json]
  );

  const detailId = detail?.id ?? null;
  const handleNoteSaved = useCallback(
    (note: string | null, tags: string[]) => {
      if (detailId == null) return;
      const tagsJson = tags.length ? JSON.stringify(tags) : null;
      const key = `/api/articles/${detailId}`;
      const cached = queryClient.getEntry<ArticleDetailResponse>(key);
      if (cached) {
        queryClient.set<ArticleDetailResponse>(key, {
          ...cached.data,
          note,
          tags_json: tagsJson,
        });
      } else {
        queryClient.invalidate(key);
      }
    },
    [detailId]
  );

  const groups = useMemo(() => {
    const out: Array<{ label: string; items: ArticleHit[] }> = [];
    for (const a of articles) {
      const label = a.published_ts ? fmtMonthLabel(fmtMonthKey(a.published_ts)) : '未注明日期';
      const last = out[out.length - 1];
      if (!last || last.label !== label) out.push({ label, items: [a] });
      else last.items.push(a);
    }
    return out;
  }, [articles]);

  // Per spec/04-articles.md: body presence depends solely on safe_html, not capture_state.
  const hasBody = Boolean(detail?.safe_html?.trim());
  const totalMins = useMemo(() => estimateReadMinutes(detail?.safe_html), [detail?.safe_html]);

  const syncReadProgress = useCallback(
    (s: HTMLDivElement) => {
      const isPast = s.scrollTop > 64;
      setPast((prev) => (prev === isPast ? prev : isPast));
      if (!ringRef.current) return;
      const f = Math.min(1, s.scrollTop / Math.max(1, s.scrollHeight - s.clientHeight));
      ringRef.current.style.strokeDashoffset = String(56.5 * (1 - f));
      if (minsRef.current) {
        minsRef.current.textContent =
          f > 0.985 ? '读完' : `剩 ${Math.max(1, Math.ceil(totalMins * (1 - f)))} 分钟`;
      }
    },
    [totalMins]
  );

  const restoredListRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredListRef.current || articlesFeed.loading || !listRef.current) return;
    restoredListRef.current = true;
    if (articles.length > 0) {
      const ly = getSavedScroll('articles:list');
      if (ly > 0) listRef.current.scrollTop = ly;
    }
  }, [articlesFeed.loading, articles.length]);

  const restoredReadRef = useRef(
    Boolean(stateParam != null || (articleId != null && initialMem?.selectedId !== articleId))
  );
  useLayoutEffect(() => {
    if (restoredReadRef.current || !detail || !scrRef.current) return;
    restoredReadRef.current = true;
    if (initialMem?.selectedId != null && detail.id !== initialMem.selectedId) {
      saveScroll('articles:read', 0);
      return;
    }
    const ry = getSavedScroll('articles:read');
    if (ry > 0) {
      scrRef.current.scrollTop = ry;
      syncReadProgress(scrRef.current);
    }
  }, [detail, initialMem?.selectedId, syncReadProgress]);

  useEffect(() => {
    return () => {
      if (restoredListRef.current && listRef.current) {
        saveScroll('articles:list', listRef.current.scrollTop);
      }
      if (restoredReadRef.current && scrRef.current) {
        saveScroll('articles:read', scrRef.current.scrollTop);
      }
    };
  }, []);

  const prevSelectedIdRef = useRef<number | null>(selectedId);
  useEffect(() => {
    const switched =
      prevSelectedIdRef.current !== null && prevSelectedIdRef.current !== selectedId;
    prevSelectedIdRef.current = selectedId;
    if (switched) {
      restoredReadRef.current = true;
      saveScroll('articles:read', 0);
      setPast(false);
      setNotePop(null);
      setJustQueuedId(null);
      if (scrRef.current) scrRef.current.scrollTop = 0;
      if (ringRef.current) ringRef.current.style.strokeDashoffset = '56.5';
    }
    if (minsRef.current && (!scrRef.current || scrRef.current.scrollTop === 0)) {
      minsRef.current.textContent = `剩 ${totalMins} 分钟`;
    }
  }, [selectedId, totalMins]);

  const handleReadScroll = () => {
    const s = scrRef.current;
    if (!s) return;
    saveScroll('articles:read', s.scrollTop);
    syncReadProgress(s);
  };

  // Per spec/04-articles.md: partial uses fetch-articles?partial_id={id}&async=1, blocked/failed uses /refetch
  const handleRefetch = useCallback(
    (fromToast = false): Promise<void> => {
      if (!detail) return Promise.resolve();
      const id = detail.id;
      const isPartial = detail.capture_state === 'partial';

      const run = async (viaToast: boolean): Promise<void> => {
        const retryFromToast = () => {
          void run(true).catch(() => {});
        };
        if (isPartial) {
          try {
            await apiPost(`/api/admin/maintenance/fetch-articles?partial_id=${id}&async=1`);
            setQueuedMap((prev) => ({ ...prev, [id]: true }));
            if (viaToast) {
              setJustQueuedId((prev) => (prev === id ? null : prev));
            } else {
              setJustQueuedId(id);
            }
          } catch (err) {
            if (err instanceof ApiError && err.status === 409) {
              fail('正在补其他文章的图', retryFromToast);
            } else {
              fail('没有加入队列', retryFromToast);
            }
            throw err;
          }
          return;
        }
        try {
          await apiPost(`/api/articles/${id}/refetch`);
          setQueuedMap((prev) => ({ ...prev, [id]: true }));
          if (viaToast) {
            setJustQueuedId((prev) => (prev === id ? null : prev));
          } else {
            setJustQueuedId(id);
          }
        } catch (err) {
          fail('没有加入队列', retryFromToast);
          throw err;
        }
      };

      return run(fromToast);
    },
    [detail]
  );

  // Real upload progress via XMLHttpRequest per spec/04-articles.md
  const uploadMhtmlFile = useCallback(
    (file: File) => {
      if (impBusy) return;
      setImpBusy(true);
      setImpErr('');
      setImpFileName(file.name);
      setImpPct(4);

      const xhr = new XMLHttpRequest();
      xhrRef.current = xhr;
      xhr.open('POST', '/api/articles/import-mhtml', true);
      xhr.withCredentials = true;
      xhr.setRequestHeader('Content-Type', 'message/rfc822');

      xhr.upload.onprogress = (ev) => {
        if (ev.lengthComputable && ev.total > 0) {
          setImpPct(Math.max(4, Math.min(95, Math.round((ev.loaded / ev.total) * 95))));
        }
      };

      xhr.onload = () => {
        xhrRef.current = null;
        if (xhr.status >= 200 && xhr.status < 300) {
          try {
            const imported = JSON.parse(xhr.responseText) as ArticleImportResponse;
            setImpPct(100);
            setImpBusy(false);
            setImpOpen(false);
            queryClient.invalidate('/api/articles');
            if (detail?.id) queryClient.invalidate(`/api/articles/${detail.id}`);
            if (imported.article_id) openArticle(imported.article_id);
            say('已导入');
          } catch {
            setImpBusy(false);
            setImpPct(0);
            setImpErr('返回内容格式异常，请重试');
          }
        } else {
          setImpBusy(false);
          setImpPct(0);
          setImpErr((xhr.responseText || '').trim() || `导入失败（HTTP ${xhr.status}）`);
        }
      };

      xhr.onerror = () => {
        xhrRef.current = null;
        setImpBusy(false);
        setImpPct(0);
        setImpErr('连不上服务器，请稍后重试');
      };

      xhr.onabort = () => {
        xhrRef.current = null;
        setImpBusy(false);
        setImpPct(0);
      };

      xhr.send(file);
    },
    [impBusy, detail?.id, openArticle]
  );

  // Per spec/04-articles.md exact status banner copy & actions
  const notice = useMemo(() => {
    if (!detail) return null;
    const s = detail.capture_state;
    const queued = Boolean(queuedMap[detail.id]) && justQueuedId !== detail.id;
    const missing = detail.missing_images || 0;
    if (s === 'blocked') {
      return {
        text: '触发微信验证，需从浏览器保存后导入',
        canRetry: true,
        canImport: true,
        queued,
      };
    }
    if (s === 'failed') {
      return {
        text: detail.failure_reason || '未能抓取正文',
        canRetry: true,
        canImport: true,
        queued,
      };
    }
    if (s === 'pending') {
      return {
        text: '已在抓取队列，稍后自动保存',
        canRetry: false,
        canImport: false,
        queued: false,
      };
    }
    if (s === 'partial') {
      return {
        text: missing > 0 ? `${missing} 张配图未保存` : '部分配图未保存',
        canRetry: true,
        canImport: false,
        queued,
      };
    }
    if (s === 'deleted') {
      return {
        text: hasBody
          ? '原文已被发布者删除，这里是保存下来的副本'
          : '原文已被发布者删除，没有保存下来',
        canRetry: false,
        canImport: !hasBody,
        queued: false,
      };
    }
    return null;
  }, [detail, queuedMap, justQueuedId, hasBody]);

  const pubRoomRef = detail?.refs?.find((r) => r.room_id === detail.publisher_id);
  const shareRefs = (detail?.refs || []).filter((r) => r.room_id !== detail?.publisher_id);
  const safeCanonicalUrl = safeHttpUrl(detail?.canonical_url);

  const tools: Tool[] = useMemo(() => {
    const out: Tool[] = [];
    if (safeCanonicalUrl) {
      out.push({
        text: '原文',
        label: '查看原文',
        onPress: () => window.open(safeCanonicalUrl, '_blank', 'noopener,noreferrer'),
      });
    }
    out.push({
      icon: 'tag',
      label: '备注与标签',
      onPress: (e) => setNotePop({ at: at(e), align: 'end' }),
    });
    return out;
  }, [safeCanonicalUrl]);

  const openImportDialog = () => {
    setNotePop(null);
    setImpErr('');
    setImpOpen(true);
  };

  return (
    <Page
      ref={rootRef}
      className={mobileReading ? 'in' : undefined}
      onDragOver={(e) => {
        if (!e.dataTransfer?.types?.includes('Files')) return;
        e.preventDefault();
        if (!impOpen) openImportDialog();
      }}
      onDrop={(e) => {
        if (!e.dataTransfer?.types?.includes('Files')) return;
        e.preventDefault();
        const file = e.dataTransfer?.files?.[0];
        if (file) {
          setImpOpen(true);
          uploadMhtmlFile(file);
        }
      }}
    >
      <div className="stage">
        <aside className="list w" aria-label="文章列表">
          {listMiss ? (
            <Status kind="miss" onRetry={handleRetryList} />
          ) : (
            <div
              ref={listRef}
              className="scr lscr"
              tabIndex={0}
              aria-label="文章列表"
              onScroll={(e) => saveScroll('articles:list', e.currentTarget.scrollTop)}
            >
              {articlesFeed.loading && articles.length === 0 ? (
                <Skeleton kind="items" />
              ) : groups.length === 0 ? (
                <p className="empty">没有符合条件的文章</p>
              ) : (
                groups.map((g) => (
                  <div key={g.label}>
                    <p className="micro gh">{g.label}</p>
                    {g.items.map((a) => {
                      const chip = ARTICLE_STATE_CHIP[a.capture_state];
                      const isCur = a.id === selectedId;
                      return (
                        <button
                          key={a.id}
                          type="button"
                          className={`aitem${isCur ? ' on' : ''}${a.cover_sha256 ? '' : ' nocover'}`}
                          aria-current={isCur ? 'true' : undefined}
                          onClick={() => openArticle(a.id)}
                        >
                          <span className="grow">
                            <b className="t2">{a.title || '未命名文章'}</b>
                            <span className="row micro">
                              <span className="truncate">{a.publisher_name || a.publisher_id}</span>
                              {chip && <span className={chip.cls}>{chip.label}</span>}
                            </span>
                          </span>
                          {a.cover_sha256 && (
                            <img
                              src={blobUrl(a.cover_sha256, { thumb: 240 })}
                              alt=""
                              loading="lazy"
                            />
                          )}
                        </button>
                      );
                    })}
                  </div>
                ))
              )}
              <InfiniteSentinel
                hasMore={articlesFeed.hasMore}
                loading={articlesFeed.loadingMore}
                error={Boolean(articlesFeed.moreError)}
                offline={isOffline}
                cursor={articlesFeed.nextCursor}
                onLoadMore={() => void articlesFeed.loadMore()}
              />
            </div>
          )}

          <span className="fade" aria-hidden="true" />
          <div className="dock">
            <div className="grow">
              <Tabs
                items={[
                  { v: 'all', n: '全部' },
                  { v: 'ok', n: '已保存' },
                  { v: 'todo', n: '待处理' },
                  { v: 'del', n: '已删除' },
                ]}
                value={filter}
                onPick={(v) => {
                  const next = v as ArticleFilter;
                  explicitUrlIdRef.current = null;
                  setNotePop(null);
                  setFilter(next);
                  restoredListRef.current = true;
                  saveScroll('articles:list', 0);
                  if (listRef.current) listRef.current.scrollTop = 0;
                  const nextId = isPhone() && !mobileReading ? null : selectedId;
                  if (nextId != null) selfNavRef.current = nextId;
                  navigate(buildArticlesUrl(nextId, next), { replace: true });
                }}
                label="状态"
                fill
                className="grow"
              />
            </div>
            <Button icon="import" label="导入 .mhtml" onPress={openImportDialog} />
          </div>
        </aside>

        <main className="main" aria-label="阅读">
          {activeDetailError && !detail ? (
            <Status kind="miss" onRetry={handleRetryDetail} />
          ) : showReaderSkeleton ? (
            <div className="flow paper">
              <Skeleton kind="paper" />
            </div>
          ) : (
            <div
              ref={scrRef}
              className="scr flow paper"
              tabIndex={0}
              aria-label="正文"
              onScroll={handleReadScroll}
            >
              {!detail ? (
                listMiss ? null : (
                  <p className="empty">选择一篇文章开始阅读</p>
                )
              ) : (
                <article key={detail.id} className="read">
                  <h1>{detail.title || '未命名文章'}</h1>
                  <p className="by">
                    <button
                      type="button"
                      className="bare"
                      title="打开会话"
                      onClick={() => {
                        if (pubRoomRef) {
                          navigate(
                            `/chat/${encodeURIComponent(pubRoomRef.room_id)}?around=${pubRoomRef.message_id}`
                          );
                        } else if (detail.publisher_id) {
                          navigate(`/chat/${encodeURIComponent(detail.publisher_id)}`);
                        }
                      }}
                    >
                      {detail.publisher_name || detail.publisher_id}
                    </button>
                    {detail.published_ts ? ` ${fmtDate(detail.published_ts)}` : ''}
                  </p>

                  <button
                    type="button"
                    className={`an${noteText || tagList.length ? '' : ' nil'}`}
                    aria-label="编辑备注与标签"
                    onClick={(e) => setNotePop({ at: at(e), align: 'start' })}
                  >
                    {(noteText || tagList.length === 0) && (
                      <span className="truncate">{noteText || '添加备注与标签'}</span>
                    )}
                    {tagList.map((t) => (
                      <em key={t}>#{t}</em>
                    ))}
                  </button>

                  {notice && (
                    <div className="notice">
                      <span className="grow">{notice.text}</span>
                      {notice.canRetry &&
                        (notice.queued ? (
                          <span className="meta">已加入队列</span>
                        ) : (
                          <Action
                            text="重新抓取"
                            pending="正在加入队列"
                            done="已加入队列"
                            onAct={() => handleRefetch(false)}
                            resetKey={String(detail.id)}
                          />
                        ))}
                      {notice.canImport && (
                        <Button
                          size="md"
                          text="导入 .mhtml"
                          main
                          onPress={openImportDialog}
                        />
                      )}
                    </div>
                  )}

                  {hasBody && detail.safe_html && (
                    <div
                      className="read-html"
                      dangerouslySetInnerHTML={{ __html: detail.safe_html }}
                    />
                  )}

                  {shareRefs.length > 0 && (
                    <section className="refs">
                      <h3>分享过这篇的会话</h3>
                      {shareRefs.map((r) => (
                        <button
                          key={`${r.room_id}-${r.message_id}`}
                          type="button"
                          className="pr"
                          onClick={() =>
                            navigate(
                              `/chat/${encodeURIComponent(r.room_id)}?around=${r.message_id}`
                            )
                          }
                        >
                          <Avatar
                            id={r.room_id}
                            name={r.room_title || r.room_id}
                            sha256={r.room_avatar}
                            size={36}
                          />
                          <span className="grow truncate">{r.room_title || r.room_id}</span>
                          <span className="meta">{fmtDate(r.sent_ts)}</span>
                        </button>
                      ))}
                    </section>
                  )}
                </article>
              )}
            </div>
          )}

          <span className="fade" aria-hidden="true" />
          <div className="fh">
            <div className="sm">
              <Button
                icon="back"
                label="返回列表"
                onPress={() => {
                  setMobileReading(false);
                  setNotePop(null);
                  navigate(buildArticlesUrl(null, filter));
                }}
              />
            </div>

            {past && detail && (
              <Button
                text={detail.title || '未命名文章'}
                label="回到开头"
                onPress={() =>
                  scrRef.current?.scrollTo({
                    top: 0,
                    behavior: prefersReducedMotion() ? 'auto' : 'smooth',
                  })
                }
              />
            )}

            <span className="grow" />

            {detail && (
              <Toolbar
                items={tools}
                label="阅读工具"
                lead={
                  hasBody ? (
                    <span className="prog">
                      <svg className="dial" viewBox="0 0 22 22" aria-hidden="true">
                        <circle
                          cx="11"
                          cy="11"
                          r="9"
                          fill="none"
                          stroke="currentColor"
                          strokeWidth="3"
                          strokeOpacity=".2"
                        />
                        <circle
                          ref={ringRef}
                          cx="11"
                          cy="11"
                          r="9"
                          fill="none"
                          stroke="currentColor"
                          strokeWidth="3"
                          strokeLinecap="round"
                          strokeDasharray="56.5"
                          strokeDashoffset="56.5"
                        />
                      </svg>
                      <span ref={minsRef} className="hm mins">
                        剩 {totalMins} 分钟
                      </span>
                    </span>
                  ) : undefined
                }
              />
            )}
          </div>
        </main>
      </div>

      <Popup
        at={notePop ? notePop.at : null}
        side="bottom"
        align={notePop?.align || 'start'}
        label="备注与标签"
        onClose={() => setNotePop(null)}
      >
        {detail && (
          <Note
            kind="article"
            id={detail.id}
            note={detail.note}
            tags={tagList}
            onSaved={handleNoteSaved}
          />
        )}
      </Popup>

      <Dialog
        open={impOpen}
        title="导入 .mhtml"
        onClose={() => {
          if (impBusy) xhrRef.current?.abort();
          setImpOpen(false);
          setImpErr('');
        }}
      >
        <input
          ref={fileInputRef}
          type="file"
          accept=".mhtml,.mht"
          hidden
          onChange={(e) => {
            const file = e.currentTarget.files?.[0];
            if (file) uploadMhtmlFile(file);
            e.currentTarget.value = '';
          }}
        />
        <button
          type="button"
          className="drop"
          onClick={() => {
            if (!impBusy) fileInputRef.current?.click();
          }}
        >
          <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 4v11M7.5 10.5 12 15l4.5-4.5M5 14.5V18a1.5 1.5 0 0 0 1.5 1.5h11A1.5 1.5 0 0 0 19 18v-3.5" />
          </svg>
          <span>
            <b>{impBusy ? '正在提取正文与图片' : '选取或拖入文件'}</b>
            {impBusy ? (
              <span className="meta">{impFileName}</span>
            ) : impErr ? (
              <span className="meta" style={{ color: 'var(--danger)' }}>
                {impErr}
              </span>
            ) : null}
          </span>
          {impBusy && (
            <span className="meter">
              <i style={{ width: `${impPct}%` }} />
            </span>
          )}
        </button>
      </Dialog>
    </Page>
  );
}
