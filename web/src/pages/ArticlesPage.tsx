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
  qs,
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
  TagCountRow,
} from '../lib/ui-types';
import {
  ARTICLE_STATE_CHIP,
  Avatar,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../components/Motion';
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

const DEFAULT_TAGS = ['旅行', '凭证', '待办', '菜谱', '城市'];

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
  const listRef = useRef<HTMLDivElement>(null);
  const scrRef = useRef<HTMLDivElement>(null);
  const ringRef = useRef<SVGCircleElement>(null);
  const minsRef = useRef<HTMLSpanElement>(null);
  const tagBtnRef = useRef<HTMLButtonElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);

  const mem =
    !articleId && !stateParam ? getPageState<ArticlesMemState>('articles:state') : undefined;

  const initialFilter: ArticleFilter =
    stateParam === 'complete'
      ? 'ok'
      : stateParam === 'deleted'
        ? 'del'
        : stateParam && stateParam !== 'all'
          ? 'todo'
          : mem?.filter ?? 'all';

  const [filter, setFilter] = useState<ArticleFilter>(initialFilter);
  const [selectedId, setSelectedId] = useState<number | null>(
    articleId ?? mem?.selectedId ?? null
  );
  const [mobileReading, setMobileReading] = useState<boolean>(Boolean(articleId));
  const [past, setPast] = useState(false);

  const [annRect, setAnnRect] = useState<AnchorRect | null>(null);
  const [noteDraft, setNoteDraft] = useState('');
  const [tagsDraft, setTagsDraft] = useState<string[]>([]);
  const [tagInput, setTagInput] = useState('');
  const [sessionTags, setSessionTags] = useState<string[]>([]);
  const saveTimerRef = useRef<number | null>(null);

  const [queuedMap, setQueuedMap] = useState<Record<number, boolean>>({});
  const [impOpen, setImpOpen] = useState(false);
  const [impBusy, setImpBusy] = useState(false);
  const [impFileName, setImpFileName] = useState<string>('');
  const [impPct, setImpPct] = useState<number>(0);

  useEffect(() => {
    if (articleId != null) {
      setSelectedId(articleId);
      setMobileReading(true);
    }
  }, [articleId]);

  useEffect(() => {
    savePageState<ArticlesMemState>('articles:state', { filter, selectedId });
  }, [filter, selectedId]);

  // Article list via `/api/articles/search` (supports `state=complete|todo|deleted`)
  const stateQuery =
    filter === 'ok'
      ? 'complete'
      : filter === 'del'
        ? 'deleted'
        : filter === 'todo'
          ? 'todo'
          : undefined;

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
    if (articlesFeed.loading || !articles.length) return;
    if (selectedId == null || !articles.some((a) => a.id === selectedId)) {
      setSelectedId(articles[0].id);
    }
  }, [articlesFeed.loading, articles, selectedId]);

  const detailUrl = selectedId != null ? `/api/articles/${selectedId}` : null;
  const { data: detail, loading: detailLoading } = useQuery<ArticleDetailResponse>(
    detailUrl,
    (signal) => apiJson<ArticleDetailResponse>(detailUrl!, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const { data: allTagsData } = useQuery<TagCountRow[]>(
    annRect ? '/api/tags' : null,
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }),
    { staleTimeMs: 30_000 }
  );

  // Sync draft note & tags from article detail
  useEffect(() => {
    if (detail) {
      setNoteDraft(detail.note || '');
      setTagsDraft(parseJsonSafe<string[]>(detail.tags_json, []));
    } else {
      setNoteDraft('');
      setTagsDraft([]);
    }
  }, [detail?.id, detail?.note, detail?.tags_json]);

  const persistAnn = useCallback(
    (nextNote: string, nextTags: string[]) => {
      if (selectedId == null) return;
      void apiPost('/api/annotate', {
        kind: 'article',
        id: selectedId,
        note: nextNote.trim() ? nextNote : null,
        tags: nextTags,
      })
        .then(() => {
          queryClient.invalidate(`/api/articles/${selectedId}`);
          queryClient.invalidate('/api/tags');
        })
        .catch(() => {});
    },
    [selectedId]
  );

  const handleNoteChange = (val: string) => {
    setNoteDraft(val);
    if (saveTimerRef.current) window.clearTimeout(saveTimerRef.current);
    saveTimerRef.current = window.setTimeout(() => persistAnn(val, tagsDraft), 400);
  };

  const toggleTag = (t: string) => {
    const next = tagsDraft.includes(t)
      ? tagsDraft.filter((x) => x !== t)
      : [...tagsDraft, t];
    setTagsDraft(next);
    persistAnn(noteDraft, next);
  };

  const addCustomTag = () => {
    const v = tagInput.trim().replace(/^#/, '');
    if (!v) return;
    if (!tagsDraft.includes(v)) {
      const next = [...tagsDraft, v];
      setTagsDraft(next);
      persistAnn(noteDraft, next);
    }
    if (!sessionTags.includes(v)) setSessionTags((prev) => [...prev, v]);
    setTagInput('');
  };

  const allTagOptions = useMemo(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    const push = (t: string) => {
      if (t && !seen.has(t)) {
        seen.add(t);
        out.push(t);
      }
    };
    DEFAULT_TAGS.forEach(push);
    (allTagsData || []).forEach((r) => push(r.tag));
    tagsDraft.forEach(push);
    sessionTags.forEach(push);
    return out;
  }, [allTagsData, tagsDraft, sessionTags]);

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
    setSelectedId(id);
    setAnnRect(null);
    setTagInput('');
    if (enterMobile) setMobileReading(true);
    navigate(`/articles/${id}`, { replace: true });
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
      if (imported.article_id) setSelectedId(imported.article_id);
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
      return {
        text: '原文已被发布者删除，这里是离线副本',
        canRetry: false,
        canImport: false,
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
  const activeCover = articles.find((a) => a.id === detail?.id)?.cover_sha256 || null;

  return (
    <div
      class={`wx ${mobileReading ? 'in' : ''}`}
      onKeyDown={(e) => {
        if (e.key === 'Escape') {
          setImpOpen(false);
          setAnnRect(null);
        } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          navigate('/search');
        }
      }}
      onDragOver={(e) => {
        e.preventDefault();
        if (!impOpen) setImpOpen(true);
      }}
      onDrop={(e) => {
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
                        class={`aitem ${isCur ? 'on' : ''}`}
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
                        {a.cover_sha256 ? (
                          <img
                            src={blobUrl(a.cover_sha256, { thumb: 240 })}
                            alt=""
                            loading="lazy"
                          />
                        ) : (
                          <span class="aitem-ph" aria-hidden="true" />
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
                  setFilter(v);
                  if (listRef.current) listRef.current.scrollTop = 0;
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
                <article class="read">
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
                    class={`an ${noteDraft || tagsDraft.length ? '' : 'nil'}`}
                    aria-label="编辑备注与标签"
                    onClick={(e) => {
                      const r =
                        tagBtnRef.current?.getBoundingClientRect() ||
                        e.currentTarget.getBoundingClientRect();
                      setAnnRect((prev) => (prev ? null : r));
                    }}
                  >
                    <span class="truncate">
                      {noteDraft || (tagsDraft.length ? '' : '添加备注与标签')}
                    </span>
                    {tagsDraft.map((t) => (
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

                  {hasBody && detail.safe_html ? (
                    <div
                      class="article-html"
                      dangerouslySetInnerHTML={{ __html: detail.safe_html }}
                    />
                  ) : hasBody && activeCover ? (
                    <img class="hero" src={blobUrl(activeCover)} alt="" />
                  ) : null}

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
                setAnnRect(null);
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
                  maxWidth: 'min(260px, 34vw)',
                  cursor: 'pointer',
                }}
                onClick={() => scrRef.current?.scrollTo({ top: 0, behavior: 'smooth' })}
              >
                <b class="truncate" style={{ fontSize: '15px', fontWeight: 600, color: 'var(--ink)' }}>
                  {detail.title || '未命名文章'}
                </b>
              </button>
            )}

            <span class="grow" />

            {detail && (
              <div class="cap gl">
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
                {detail.canonical_url && (
                  <button
                    type="button"
                    class="btn btn-ghost"
                    onClick={() =>
                      window.open(detail.canonical_url!, '_blank', 'noopener,noreferrer')
                    }
                  >
                    原文
                  </button>
                )}
                <button
                  ref={tagBtnRef}
                  type="button"
                  class={`icon-btn ${annRect ? 'active' : ''}`}
                  aria-expanded={Boolean(annRect)}
                  aria-label="备注与标签"
                  title="备注与标签"
                  onClick={(e) => {
                    const r = e.currentTarget.getBoundingClientRect();
                    setAnnRect((prev) => (prev ? null : r));
                  }}
                >
                  <Tag size={17} strokeWidth={1.7} aria-hidden="true" />
                </button>
              </div>
            )}
          </div>
        </main>
      </div>

      {annRect && detail && (
        <Popover
          anchorRect={annRect}
          onClose={() => setAnnRect(null)}
          placement="below"
          width={320}
          ariaLabel="备注与标签"
        >
          <label style={{ display: 'block' }}>
            <span class="micro" style={{ display: 'block', marginBottom: '5px' }}>
              备注
            </span>
            <textarea
              class="fld"
              rows={3}
              value={noteDraft}
              onInput={(e) => handleNoteChange(e.currentTarget.value)}
            />
          </label>
          <label style={{ display: 'block', marginTop: '11px' }}>
            <span class="micro" style={{ display: 'block', marginBottom: '5px' }}>
              标签
            </span>
            <input
              class="fld"
              type="text"
              placeholder="回车添加"
              value={tagInput}
              onInput={(e) => setTagInput(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault();
                  addCustomTag();
                }
              }}
            />
          </label>
          <div class="row" style={{ flexWrap: 'wrap', gap: '6px', marginTop: '9px' }}>
            {allTagOptions.map((t) => {
              const on = tagsDraft.includes(t);
              return (
                <button
                  key={t}
                  type="button"
                  class={`chip ${on ? 'active' : ''}`}
                  aria-pressed={on}
                  onClick={() => toggleTag(t)}
                >
                  #{t}
                </button>
              );
            })}
          </div>
        </Popover>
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
            <span>
              <b class="ldz-title" style={{ display: 'block', fontSize: '16px' }}>
                {impBusy ? '正在提取正文与图片' : '拖放文件，或点击选取'}
              </b>
              <span class="meta">{impBusy ? impFileName : '.mhtml / .mht'}</span>
            </span>
            {impBusy && (
              <span class="meter" style={{ width: '220px' }}>
                <i style={{ width: `${impPct}%` }} />
              </span>
            )}
          </button>
        </Popover>
      )}
    </div>
  );
}
