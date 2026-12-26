import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { ChevronLeft, Download, Tag } from 'lucide-preact';
import {
  apiFetch,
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
  AnchorRect,
  ArticleDetailResponse,
  ArticleHit,
  ArticleImportResponse,
  ArticleSearchResponse,
  ShowToastFn,
} from '../lib/ui-types';
import {
  ARTICLE_STATE_CHIP,
  Avatar,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../components/Motion';
import { MessageDetailPopover } from '../components/overlays/MessageDetailPopover';
import { Popover } from '../components/overlays/Primitives';

export interface ArticlesPageProps {
  articleId: number | null;
  stateParam: string | null;
  showToast: ShowToastFn;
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
  showToast,
}: ArticlesPageProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const scrRef = useRef<HTMLDivElement>(null);
  const ringRef = useRef<SVGCircleElement>(null);
  const minsRef = useRef<HTMLSpanElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const mem =
    !articleId && !stateParam ? getPageState<ArticlesMemState>('articles:state') : undefined;

  const initialFilter: ArticleFilter = parseStateParam(stateParam) ?? mem?.filter ?? 'all';

  const [filter, setFilter] = useState<ArticleFilter>(initialFilter);
  const [selectedId, setSelectedId] = useState<number | null>(
    articleId ?? mem?.selectedId ?? null
  );
  const [mobileReading, setMobileReading] = useState<boolean>(Boolean(articleId));
  const [past, setPast] = useState(false);

  const [annAnchor, setAnnAnchor] = useState<AnchorRect | null>(null);

  const [queuedMap, setQueuedMap] = useState<Record<number, boolean>>({});
  const [impOpen, setImpOpen] = useState(false);
  const [impBusy, setImpBusy] = useState(false);
  const [impFileName, setImpFileName] = useState<string>('');
  const [impPct, setImpPct] = useState<number>(0);

  const isPhone = useCallback(() => {
    const w =
      rootRef.current?.offsetWidth || (typeof window !== 'undefined' ? window.innerWidth : 1200);
    return w <= 760;
  }, []);

  const explicitUrlIdRef = useRef<number | null>(articleId);
  const selfNavRef = useRef<number | null>(null);
  const filterRef = useRef(filter);
  filterRef.current = filter;

  // Sync restored pageMemory filter to URL on mount if needed.
  useEffect(() => {
    if (!articleId && !stateParam && mem?.filter && mem.filter !== 'all') {
      navigate(buildArticlesUrl(null, mem.filter), { replace: true });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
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

  // Article list via `/api/articles/search` (supports `state=complete|todo|deleted`)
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
          count: cursor ? false : true,
        })}`,
        { signal }
      ),
    getItems: (p) => p.hits || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (a) => a.id,
  });

  const articles = articlesFeed.items;

  useEffect(() => {
    if (articlesFeed.loading) return;
    const phone = isPhone();

    if (articles.length === 0) {
      if (selectedId != null && explicitUrlIdRef.current !== selectedId) {
        setSelectedId(null);
      }
      if (!phone || !mobileReading) {
        navigate(buildArticlesUrl(null, filter), { replace: true });
      }
      return;
    }

    const inList = selectedId != null && articles.some((a) => a.id === selectedId);
    const keepExplicit = selectedId != null && explicitUrlIdRef.current === selectedId;

    if (selectedId == null || (!inList && !keepExplicit)) {
      const nextId = articles[0].id;
      setSelectedId(nextId);
      if (!phone || mobileReading) {
        selfNavRef.current = nextId;
        navigate(buildArticlesUrl(nextId, filter), { replace: true });
      }
    } else if (!phone && articleId == null) {
      // Desktop restored selectedId while URL is `/articles` — keep URL in sync.
      selfNavRef.current = selectedId;
      navigate(buildArticlesUrl(selectedId, filter), { replace: true });
    }
  }, [articlesFeed.loading, articles, selectedId, filter, mobileReading, articleId, isPhone]);

  const detailUrl = selectedId != null ? `/api/articles/${selectedId}` : null;
  const { data: rawDetail, loading: detailLoading } = useQuery<ArticleDetailResponse>(
    detailUrl,
    (signal) => apiJson<ArticleDetailResponse>(detailUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );
  const detail = selectedId != null ? rawDetail : undefined;

  const noteText = detail?.note || '';
  const tagList = useMemo(
    () => parseJsonSafe<string[]>(detail?.tags_json, []),
    [detail?.tags_json]
  );

  const closeAnn = useCallback(() => setAnnAnchor(null), []);

  const detailId = detail?.id ?? null;
  const handleAnnSaved = useCallback(
    ({ note, tags }: { note: string | null; tags: string[] }) => {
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
      if (!last || last.label !== label) {
        out.push({ label, items: [a] });
      } else {
        last.items.push(a);
      }
    }
    return out;
  }, [articles]);

  const restoredRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredRef.current) return;
    restoredRef.current = true;
    const ly = getSavedScroll('articles:list');
    if (ly > 0 && listRef.current) listRef.current.scrollTop = ly;
    const ry = getSavedScroll('articles:read');
    if (ry > 0 && scrRef.current) scrRef.current.scrollTop = ry;
  }, []);

  const totalMins = useMemo(
    () => estimateReadMinutes(detail?.safe_html),
    [detail?.safe_html]
  );

  const prevSelectedIdRef = useRef<number | null>(selectedId);
  useEffect(() => {
    const switched =
      prevSelectedIdRef.current !== null && prevSelectedIdRef.current !== selectedId;
    prevSelectedIdRef.current = selectedId;
    if (switched) {
      setPast(false);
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
    const isPast = s.scrollTop > 64;
    if (isPast !== past) setPast(isPast);
    if (!ringRef.current) return;
    const f = Math.min(1, s.scrollTop / Math.max(1, s.scrollHeight - s.clientHeight));
    ringRef.current.style.strokeDashoffset = String(56.5 * (1 - f));
    if (minsRef.current) {
      minsRef.current.textContent =
        f > 0.985 ? '读完' : `剩 ${Math.max(1, Math.ceil(totalMins * (1 - f)))} 分钟`;
    }
  };

  const openArticle = (id: number, enterMobile = true) => {
    explicitUrlIdRef.current = id;
    setSelectedId(id);
    setAnnAnchor(null);
    if (enterMobile) setMobileReading(true);
    selfNavRef.current = enterMobile ? null : id;
    navigate(buildArticlesUrl(id, filter), { replace: true });
  };

  const handleRetry = async () => {
    if (!detail) return;
    try {
      await apiPost(`/api/articles/${detail.id}/refetch`);
      setQueuedMap((prev) => ({ ...prev, [detail.id]: true }));
      showToast('已加入抓取队列');
    } catch {
      showToast('重试失败', 'error');
    }
  };

  const uploadMhtmlFile = async (file: File) => {
    if (impBusy) return;
    setImpBusy(true);
    setImpFileName(file.name);
    setImpPct(20);
    const tick = window.setInterval(() => {
      setImpPct((p) => (p < 88 ? p + 12 : p));
    }, 180);
    try {
      const res = await apiFetch('/api/articles/import-mhtml', {
        method: 'POST',
        headers: { 'Content-Type': 'message/rfc822' },
        body: file,
      });
      if (!res.ok) throw new Error(await res.text());
      const imported = (await res.json()) as ArticleImportResponse;
      setImpPct(100);
      queryClient.invalidate('/api/articles');
      if (detail?.id) queryClient.invalidate(`/api/articles/${detail.id}`);
      if (imported.article_id) openArticle(imported.article_id, true);
      setImpOpen(false);
      showToast('已导入');
    } catch {
      showToast('导入失败', 'error');
    } finally {
      window.clearInterval(tick);
      setImpBusy(false);
      setImpPct(0);
    }
  };

  const notice = useMemo(() => {
    if (!detail) return null;
    const s = detail.capture_state;
    const queued = Boolean(queuedMap[detail.id]);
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
        text: detail.failure_reason || '未能抓取正文，可重试或导入离线网页',
        canRetry: true,
        canImport: true,
        queued,
      };
    }
    if (s === 'pending') {
      return { text: '等待抓取', canRetry: true, canImport: false, queued };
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
      const hasOfflineCopy = Boolean(detail.safe_html?.trim());
      return {
        text: hasOfflineCopy
          ? '原文已被发布者删除，这里是离线副本'
          : '原文已被发布者删除，未保存离线副本',
        canRetry: false,
        canImport: !hasOfflineCopy,
        queued: false,
      };
    }
    return null;
  }, [detail, queuedMap]);

  const hasBody = Boolean(
    detail &&
      !['pending', 'blocked', 'failed'].includes(detail.capture_state) &&
      detail.safe_html?.trim()
  );
  const pubRoomRef = detail?.refs?.find((r) => r.room_id === detail.publisher_id);
  const shareRefs = (detail?.refs || []).filter((r) => r.room_id !== detail?.publisher_id);
  const safeCanonicalUrl = safeHttpUrl(detail?.canonical_url);

  return (
    <div
      ref={rootRef}
      class={`wx ${mobileReading ? 'in' : ''}`}
      onKeyDown={(e) => {
        if (e.key === 'Escape') {
          setImpOpen(false);
          setAnnAnchor(null);
        } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          navigate('/search');
        }
      }}
      onDragOver={(e) => {
        if (!e.dataTransfer?.types?.includes('Files')) return;
        e.preventDefault();
        if (!impOpen) setImpOpen(true);
      }}
      onDrop={(e) => {
        if (!e.dataTransfer?.types?.includes('Files')) return;
        e.preventDefault();
        const file = e.dataTransfer?.files?.[0];
        if (file) void uploadMhtmlFile(file);
      }}
    >
      <div class="stage">
        <aside class="sheet list w" aria-label="文章列表">
          <div
            ref={listRef}
            class="scr lscr"
            onScroll={(e) => saveScroll('articles:list', e.currentTarget.scrollTop)}
          >
            {articlesFeed.loading && articles.length === 0 ? (
              <LoadingState text="载入文章…" />
            ) : groups.length === 0 ? (
              <p class="empty">没有符合条件的文章</p>
            ) : (
              groups.map((g) => (
                <div key={g.label}>
                  <p class="micro" style={{ padding: '12px 12px 6px' }}>
                    {g.label}
                  </p>
                  {g.items.map((a) => {
                    const chip = ARTICLE_STATE_CHIP[a.capture_state];
                    const isCur = a.id === selectedId;
                    return (
                      <button
                        key={a.id}
                        type="button"
                        class={`aitem ${isCur ? 'on' : ''} ${a.cover_sha256 ? '' : 'nocover'}`}
                        aria-current={isCur ? 'true' : undefined}
                        onClick={() => openArticle(a.id, true)}
                      >
                        <span style={{ minWidth: 0 }}>
                          <b
                            class="t2"
                            style={{ fontWeight: 500, lineHeight: 1.45, fontSize: '14.5px' }}
                          >
                            {a.title || '未命名文章'}
                          </b>
                          <span class="row micro" style={{ marginTop: '5px' }}>
                            <span class="truncate">{a.publisher_name || a.publisher_id}</span>
                            {chip && (
                              <span class={chip.cls} style={{ fontSize: '12px', flex: 'none' }}>
                                {chip.label}
                              </span>
                            )}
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
            <InfiniteScrollFooter
              hasMore={articlesFeed.hasMore}
              loading={articlesFeed.loadingMore}
              error={Boolean(articlesFeed.moreError)}
              cursor={articlesFeed.nextCursor}
              onLoadMore={() => void articlesFeed.loadMore()}
              compact
            />
          </div>

          <div class="dock">
            <div class="segw">
              <SegmentedControl
                items={[
                  { value: 'all', label: '全部' },
                  { value: 'ok', label: '已离线' },
                  { value: 'todo', label: '待处理' },
                  { value: 'del', label: '已删除' },
                ]}
                value={filter}
                onChange={(v) => {
                  explicitUrlIdRef.current = null;
                  setAnnAnchor(null);
                  setFilter(v);
                  if (listRef.current) listRef.current.scrollTop = 0;
                  const nextId = isPhone() && !mobileReading ? null : selectedId;
                  if (nextId != null) selfNavRef.current = nextId;
                  navigate(buildArticlesUrl(nextId, v), { replace: true });
                }}
                ariaLabel="状态"
              />
            </div>
            <button
              type="button"
              class="round gl press"
              aria-label="导入 .mhtml"
              title="导入 .mhtml"
              onClick={() => setImpOpen(true)}
            >
              <Download size={19} strokeWidth={1.7} aria-hidden="true" />
            </button>
          </div>
        </aside>

        <main class="main" aria-label="阅读">
          <div class="paper">
            <div
              ref={scrRef}
              class="scr"
              tabIndex={0}
              aria-label="正文"
              onScroll={handleReadScroll}
            >
              {detailLoading && !detail ? (
                <LoadingState text="载入文章…" />
              ) : !detail ? (
                <p class="empty">选择一篇文章开始阅读</p>
              ) : (
                <article key={detail.id} class="read">
                  <h1>{detail.title || '未命名文章'}</h1>
                  <p class="by">
                    <button
                      type="button"
                      class="bare"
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
                    class={`an ${noteText || tagList.length ? '' : 'nil'}`}
                    aria-label="编辑备注与标签"
                    onClick={(e) => {
                      const r = e.currentTarget.getBoundingClientRect();
                      setAnnAnchor((prev) => (prev ? null : r));
                    }}
                  >
                    {(noteText || tagList.length === 0) && (
                      <span class="truncate">{noteText || '添加备注与标签'}</span>
                    )}
                    {tagList.map((t) => (
                      <em key={t}>#{t}</em>
                    ))}
                  </button>

                  {notice && (
                    <div class="notice">
                      <span class="grow" style={{ minWidth: '180px' }}>
                        {notice.text}
                      </span>
                      {notice.canRetry && (
                        <button
                          type="button"
                          class="btn btn-secondary press"
                          style={{ minWidth: '106px' }}
                          onClick={() => void handleRetry()}
                        >
                          {notice.queued ? '已加入队列' : '重新抓取'}
                        </button>
                      )}
                      {notice.canImport && (
                        <button
                          type="button"
                          class="btn btn-primary press"
                          onClick={() => setImpOpen(true)}
                        >
                          导入 .mhtml
                        </button>
                      )}
                    </div>
                  )}

                  {hasBody && detail.safe_html && (
                    <div
                      class="article-html"
                      dangerouslySetInnerHTML={{ __html: detail.safe_html }}
                    />
                  )}

                  {shareRefs.length > 0 && (
                    <section class="refs">
                      <h3>分享过这篇的会话</h3>
                      {shareRefs.map((r) => (
                        <button
                          key={`${r.room_id}-${r.message_id}`}
                          type="button"
                          class="pr"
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
                          <span class="grow truncate" style={{ color: 'var(--ink)' }}>
                            {r.room_title || r.room_id}
                          </span>
                          <span class="meta">{fmtDate(r.sent_ts)}</span>
                        </button>
                      ))}
                    </section>
                  )}
                </article>
              )}
            </div>
          </div>

          <div class="fh">
            <button
              type="button"
              class="cap gl icon-btn sm"
              aria-label="返回列表"
              style={{ width: '46px', justifyContent: 'center', border: 0 }}
              onClick={() => {
                setMobileReading(false);
                setAnnAnchor(null);
                navigate(buildArticlesUrl(null, filter), { replace: true });
              }}
            >
              <ChevronLeft size={20} aria-hidden="true" />
            </button>

            {past && detail && (
              <button
                type="button"
                class="cap gl pop-in"
                title="回到开头"
                style={{
                  border: 0,
                  padding: '0 20px',
                  minWidth: 0,
                  cursor: 'pointer',
                }}
                onClick={() =>
                  scrRef.current?.scrollTo({
                    top: 0,
                    behavior: prefersReducedMotion() ? 'auto' : 'smooth',
                  })
                }
              >
                <b class="truncate" style={{ fontSize: '15px', fontWeight: 600, color: 'var(--ink)' }}>
                  {detail.title || '未命名文章'}
                </b>
              </button>
            )}

            <span class="grow" />

            {detail && (
              <div class="cap gl" style={{ flex: 'none' }}>
                {hasBody && (
                  <span class="row micro" style={{ padding: '0 8px 0 9px', color: 'var(--ink-2)' }}>
                    <svg class="ring" viewBox="0 0 22 22" aria-hidden="true">
                      <circle cx="11" cy="11" r="9" />
                      <circle ref={ringRef} cx="11" cy="11" r="9" />
                    </svg>
                    <span ref={minsRef} class="hm mins">
                      剩 {totalMins} 分钟
                    </span>
                  </span>
                )}
                {safeCanonicalUrl && (
                  <button
                    type="button"
                    class="btn btn-ghost"
                    onClick={() =>
                      window.open(safeCanonicalUrl, '_blank', 'noopener,noreferrer')
                    }
                  >
                    原文
                  </button>
                )}
                <button
                  type="button"
                  class={`icon-btn ${annAnchor ? 'active' : ''}`}
                  aria-expanded={Boolean(annAnchor)}
                  aria-label="备注与标签"
                  title="备注与标签"
                  onClick={(e) => {
                    const r =
                      e.currentTarget.closest('.cap')?.getBoundingClientRect() ??
                      e.currentTarget.getBoundingClientRect();
                    setAnnAnchor((prev) => (prev ? null : r));
                  }}
                >
                  <Tag size={17} strokeWidth={1.7} aria-hidden="true" />
                </button>
              </div>
            )}
          </div>
        </main>
      </div>

      {annAnchor && detail && (
        <MessageDetailPopover
          article={{
            id: detail.id,
            note: detail.note ?? null,
            tags_json: detail.tags_json ?? null,
          }}
          anchorRect={annAnchor}
          placement="below"
          onClose={closeAnn}
          onSaved={handleAnnSaved}
        />
      )}

      {impOpen && (
        <Popover
          anchorRect={null}
          onClose={() => {
            if (!impBusy) setImpOpen(false);
          }}
          placement="center"
          dimBackdrop
          width={420}
          className="imp-pop"
          ariaLabel="导入 .mhtml"
        >
          <input
            ref={fileInputRef}
            type="file"
            accept=".mhtml,.mht"
            hidden
            onChange={(e) => {
              const file = e.currentTarget.files?.[0];
              if (file) void uploadMhtmlFile(file);
              e.currentTarget.value = '';
            }}
          />
          <button
            type="button"
            class={`ldz-zone ${impBusy ? 'phase-busy' : ''}`}
            style={{
              width: '100%',
              minHeight: '180px',
              margin: 0,
              flexDirection: 'column',
              justifyContent: 'center',
              textAlign: 'center',
              borderRadius: '14px',
            }}
            onClick={() => fileInputRef.current?.click()}
          >
            <span class="ldz-ico" style={{ width: '40px', height: '40px' }}>
              <Download size={24} strokeWidth={1.6} aria-hidden="true" />
            </span>
            <span style={{ maxWidth: '100%' }}>
              <b class="ldz-title" style={{ display: 'block', fontSize: '16px' }}>
                {impBusy ? '正在提取正文与图片' : '拖放文件，或点击选取'}
              </b>
              <span class="meta truncate" style={{ display: 'block' }}>
                {impBusy ? impFileName : '.mhtml / .mht'}
              </span>
            </span>
            <span
              class="meter"
              aria-hidden={!impBusy}
              style={{
                width: '220px',
                marginTop: '4px',
                visibility: impBusy ? 'visible' : 'hidden',
              }}
            >
              <i style={{ width: `${impPct}%` }} />
            </span>
          </button>
        </Popover>
      )}
    </div>
  );
}
