import { useEffect, useRef, useState } from 'preact/hooks';
import {
  BookOpen,
  ExternalLink,
  RefreshCw,
  ArrowLeft,
  Tag,
  MessageSquare,
} from 'lucide-preact';
import { apiFetch, apiJson, fmtFullDate, fmtFullDateTime, navigate, parseJsonSafe } from '../lib/api';
import { EmptyState, InfiniteScrollFooter, LoadingState, SegmentedControl } from '../components/Motion';
import { LiquidDropzone, ReadingTimeBar, TagAutocomplete } from '../components/Controls';

const STATE_LABELS = {
  complete: { label: '已离线', cls: 'jade' },
  pending: { label: '待抓取', cls: 'warn' },
  partial: { label: '部分保存', cls: 'warn' },
  blocked: { label: '被拦截', cls: 'danger' },
  failed: { label: '抓取失败', cls: 'danger' },
  deleted: { label: '已删除', cls: 'kind-recalled' },
};

const ARTICLE_PAGE_SIZE = 60;

export function ArticlesPage({ articleId, showToast }) {
  const [filter, setFilter] = useState('all'); // all | complete | todo
  const [list, setList] = useState([]);
  const [nextCursor, setNextCursor] = useState(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [moreError, setMoreError] = useState(false);
  const [stateCounts, setStateCounts] = useState({});
  const [loadingList, setLoadingList] = useState(true);
  const [detail, setDetail] = useState(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [queuedIds, setQueuedIds] = useState({});
  const [editOpen, setEditOpen] = useState(false);
  const [note, setNote] = useState('');
  const [tags, setTags] = useState([]);
  const fileRef = useRef(null);
  const readerRef = useRef(null);
  const listScrollRef = useRef(null);
  const listReqSeqRef = useRef(0);
  const loadingMoreRef = useRef(false);

  const loadList = async (st = filter) => {
    const reqSeq = ++listReqSeqRef.current;
    loadingMoreRef.current = false;
    setLoadingMore(false);
    setMoreError(false);
    setLoadingList(true);
    if (listScrollRef.current) listScrollRef.current.scrollTop = 0;
    try {
      const q = st === 'all' ? '' : `&state=${st}`;
      const res = await apiJson(`/api/articles/search?limit=${ARTICLE_PAGE_SIZE}${q}`);
      if (reqSeq !== listReqSeqRef.current) return;
      setList(res.hits || []);
      setNextCursor(res.next_cursor || null);
      setStateCounts(res.state_counts || {});
    } catch {
      if (reqSeq !== listReqSeqRef.current) return;
      setList([]);
      setNextCursor(null);
    } finally {
      if (reqSeq === listReqSeqRef.current) setLoadingList(false);
    }
  };

  const loadMore = async () => {
    if (!nextCursor || loadingMoreRef.current || loadingList) return;
    const reqSeq = listReqSeqRef.current;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    setMoreError(false);
    try {
      const q = filter === 'all' ? '' : `&state=${filter}`;
      const res = await apiJson(
        `/api/articles/search?limit=${ARTICLE_PAGE_SIZE}${q}&cursor=${encodeURIComponent(nextCursor)}`
      );
      if (reqSeq !== listReqSeqRef.current) return;
      setList((prev) => {
        const seen = new Set(prev.map((a) => a.id));
        const fresh = (res.hits || []).filter((a) => !seen.has(a.id));
        return [...prev, ...fresh];
      });
      setNextCursor(res.next_cursor || null);
    } catch {
      if (reqSeq === listReqSeqRef.current) setMoreError(true);
    } finally {
      if (reqSeq === listReqSeqRef.current) {
        loadingMoreRef.current = false;
        setLoadingMore(false);
      }
    }
  };

  useEffect(() => {
    loadList(filter);
  }, [filter]);

  useEffect(() => {
    if (!articleId) {
      setDetail(null);
      return;
    }
    let alive = true;
    setLoadingDetail(true);
    setEditOpen(false);
    apiJson(`/api/articles/${articleId}`)
      .then((d) => {
        if (!alive) return;
        setDetail(d);
        setNote(d.note || '');
        setTags(parseJsonSafe(d.tags_json, []));
      })
      .catch(() => alive && setDetail(null))
      .finally(() => alive && setLoadingDetail(false));
    return () => {
      alive = false;
    };
  }, [articleId]);

  const handleImportMhtml = async (file) => {
    if (!file) return false;
    try {
      const buf = await file.arrayBuffer();
      const resp = await apiFetch('/api/articles/import-mhtml', {
        method: 'POST',
        headers: { 'Content-Type': 'application/octet-stream' },
        body: buf,
      });
      const res = await resp.json();
      showToast('已导入 .mhtml 文章');
      await loadList(filter);
      if (res.article_id) navigate(`/articles/${res.article_id}`);
      return true;
    } catch (e) {
      showToast(`导入失败：${e.message}`);
      return false;
    }
  };

  const handleRefetch = async (id) => {
    try {
      await apiJson(`/api/articles/${id}/refetch`, { method: 'POST' });
      setQueuedIds((prev) => ({ ...prev, [id]: true }));
      showToast('已加入待抓取队列');
      loadList(filter);
    } catch (e) {
      showToast(`操作失败：${e.message}`);
    }
  };

  const handleSaveNote = async () => {
    if (!detail) return;
    await apiJson('/api/annotate', {
      method: 'POST',
      body: {
        kind: 'article',
        id: detail.id,
        note: note.trim() ? note.trim() : null,
        tags,
      },
    });
    setDetail({ ...detail, note: note.trim() || null, tags_json: JSON.stringify(tags) });
    setEditOpen(false);
    showToast('已保存文章备注与标签');
  };

  const totalCount = Object.values(stateCounts).reduce((a, b) => a + b, 0);
  const completeCount = stateCounts.complete || 0;
  const todoCount =
    (stateCounts.pending || 0) +
    (stateCounts.partial || 0) +
    (stateCounts.blocked || 0) +
    (stateCounts.failed || 0);

  return (
    <div class={`articles-layout ${articleId ? 'has-article' : ''}`}>
      <aside class="articles-list">
        <div class="chat-list-top">
          <div style={{ display: 'flex', alignItems: 'baseline', justifyContent: 'space-between' }}>
            <h1 class="pane-title">文章</h1>
            <span class="mono subtle" style={{ fontSize: 'var(--fs-meta)' }}>
              {totalCount.toLocaleString('en-US')}
            </span>
          </div>
          <SegmentedControl
            ariaLabel="文章状态筛选"
            value={filter}
            onChange={setFilter}
            items={[
              { value: 'all', label: '全部', count: totalCount },
              { value: 'complete', label: '已离线', count: completeCount },
              { value: 'todo', label: '待处理', count: todoCount },
            ]}
          />
        </div>

        <div ref={listScrollRef} class="chat-list-scroll">
          {loadingList ? (
            <LoadingState />
          ) : list.length === 0 ? (
            <EmptyState icon={BookOpen} text="暂无文章" />
          ) : (
            <>
              {list.map((a) => {
                const st = STATE_LABELS[a.capture_state] || { label: a.capture_state, cls: '' };
                const active = String(a.id) === String(articleId);
                return (
                  <button
                    key={a.id}
                    type="button"
                    class={`room-item ${active ? 'active' : ''}`}
                    style={{ flexDirection: 'column', alignItems: 'stretch', gap: '6px' }}
                    onClick={() => navigate(`/articles/${a.id}`)}
                  >
                    <div
                      class="serif"
                      style={{
                        fontSize: 'var(--fs-body)',
                        fontWeight: 600,
                        color: 'var(--ink)',
                        lineHeight: 1.4,
                      }}
                    >
                      {a.title || a.canonical_key}
                    </div>
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: '8px' }}>
                      <span class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                        {a.publisher_name || a.publisher_id}
                      </span>
                      <div style={{ display: 'flex', alignItems: 'center', gap: '6px', flexShrink: 0 }}>
                        <span class={`chip ${st.cls}`}>{st.label}</span>
                        <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                          {fmtFullDate(a.published_ts)}
                        </span>
                      </div>
                    </div>
                  </button>
                );
              })}
              <InfiniteScrollFooter
                compact
                hasMore={Boolean(nextCursor)}
                loading={loadingMore}
                error={moreError}
                cursor={nextCursor}
                onLoadMore={loadMore}
                endText={`已加载全部 ${list.length.toLocaleString('en-US')} 篇`}
              />
            </>
          )}
        </div>

        <LiquidDropzone
          inputRef={fileRef}
          accept=".mhtml,.mht"
          label="导入 .mhtml"
          hint="拖放文件到此，或点击选取"
          onFile={handleImportMhtml}
        />
      </aside>

      <main ref={readerRef} class="articles-reader">
        {!articleId ? (
          <EmptyState icon={BookOpen} text="选择一篇文章开始阅读" />
        ) : loadingDetail ? (
          <LoadingState />
        ) : !detail ? (
          <EmptyState icon={BookOpen} text="文章不存在" />
        ) : (
          <>
            <ReadingTimeBar
              scrollRef={readerRef}
              title={detail.title || detail.canonical_key}
              publisher={detail.publisher_name || detail.publisher_id}
              html={detail.safe_html || ''}
            />
            <article class="article-prose">
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '12px',
                marginBottom: '16px',
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: '8px', minWidth: 0 }}>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="返回列表"
                  onClick={() => navigate('/articles')}
                >
                  <ArrowLeft size={16} aria-hidden="true" />
                </button>
                <span class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                  文章 / {detail.publisher_name || detail.publisher_id}
                </span>
              </div>
              <div style={{ display: 'flex', gap: '6px', flexShrink: 0 }}>
                {detail.canonical_url && (
                  <a
                    href={detail.canonical_url}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="btn btn-secondary btn-sm"
                  >
                    <ExternalLink size={13} aria-hidden="true" />
                    打开原文
                  </a>
                )}
                <button
                  type="button"
                  class="btn btn-secondary btn-sm press"
                  onClick={() => setEditOpen((v) => !v)}
                >
                  <Tag size={13} aria-hidden="true" />
                  备注与标签
                </button>
              </div>
            </div>

            {detail.capture_state === 'blocked' && (
              <div
                class="card"
                style={{
                  padding: '12px 16px',
                  marginBottom: '18px',
                  background: 'var(--danger-soft)',
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: '12px',
                }}
              >
                <span style={{ color: 'var(--danger-ink)', fontWeight: 500 }}>
                  正文被拦截，可导入 .mhtml 补全
                </span>
                <button
                  type="button"
                  class="btn btn-primary btn-sm press"
                  onClick={() => fileRef.current?.click()}
                >
                  导入 .mhtml
                </button>
              </div>
            )}

            {['pending', 'partial', 'failed'].includes(detail.capture_state) && (
              <div
                class="card"
                style={{
                  padding: '12px 16px',
                  marginBottom: '18px',
                  background: 'var(--warn-soft)',
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: '12px',
                }}
              >
                <span style={{ color: 'var(--warn-ink)', fontWeight: 500 }}>
                  {detail.capture_state === 'partial'
                    ? `${detail.missing_images || '部分'} 张图片未能保存`
                    : detail.capture_state === 'failed'
                    ? '抓取失败，可重新加入队列'
                    : '等待抓取'}
                </span>
                <button
                  type="button"
                  class="btn btn-secondary btn-sm press"
                  disabled={Boolean(queuedIds[detail.id])}
                  onClick={() => handleRefetch(detail.id)}
                >
                  <RefreshCw size={13} aria-hidden="true" />
                  {queuedIds[detail.id] ? '已加入队列' : '重新抓取'}
                </button>
              </div>
            )}

            {detail.capture_state === 'deleted' && (
              <div
                class="card"
                style={{
                  padding: '12px 16px',
                  marginBottom: '18px',
                  background: 'var(--sunken)',
                  color: 'var(--muted)',
                }}
              >
                原文已被发布者删除
              </div>
            )}

            {editOpen && (
              <div class="card pop-in" style={{ padding: '14px 16px', marginBottom: '18px', display: 'flex', flexDirection: 'column', gap: '10px' }}>
                <textarea
                  rows={2}
                  value={note}
                  onInput={(e) => setNote(e.currentTarget.value)}
                  placeholder="文章备注…"
                  style={{ padding: '8px 10px', borderRadius: '10px', border: 0, background: 'var(--paper)', boxShadow: 'var(--ring)' }}
                />
                <TagAutocomplete
                  tags={tags}
                  onChange={setTags}
                  placeholder="输入文章标签，回车或逗号确认…"
                />
                <div style={{ display: 'flex', justifyContent: 'flex-end', gap: '8px' }}>
                  <button type="button" class="btn btn-ghost btn-sm" onClick={() => setEditOpen(false)}>
                    取消
                  </button>
                  <button type="button" class="btn btn-primary btn-sm press" onClick={handleSaveNote}>
                    保存
                  </button>
                </div>
              </div>
            )}

            <h1>{detail.title || detail.canonical_key}</h1>
            <div
              style={{
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                gap: '10px',
                marginBottom: '24px',
                fontSize: 'var(--fs-meta)',
                color: 'var(--subtle)',
              }}
            >
              <span>{detail.publisher_name || detail.publisher_id}</span>
              {detail.author && <span>· {detail.author}</span>}
              {detail.published_ts && <span class="mono">· {fmtFullDateTime(detail.published_ts)}</span>}
              <span class={`chip ${(STATE_LABELS[detail.capture_state] || {}).cls || ''}`}>
                {(STATE_LABELS[detail.capture_state] || { label: detail.capture_state }).label}
              </span>
            </div>

            {detail.note && (
              <div class="ocr-box" style={{ marginBottom: '16px' }}>
                备注：{detail.note}
              </div>
            )}

            <div class="article-html" dangerouslySetInnerHTML={{ __html: detail.safe_html || '' }} />

            {detail.refs && detail.refs.length > 0 && (
              <div style={{ marginTop: '36px', paddingTop: '20px', borderTop: '1px solid var(--line)' }}>
                <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginBottom: '10px' }}>
                  在聊天中被分享（{detail.refs.length}）
                </div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: '6px' }}>
                  {detail.refs.map((r) => (
                    <button
                      key={`${r.room_id}-${r.message_id}`}
                      type="button"
                      class="btn btn-secondary btn-sm press"
                      style={{ justifyContent: 'space-between', height: '38px' }}
                      onClick={() =>
                        navigate(`/chat/${encodeURIComponent(r.room_id)}?around=${r.message_id}`)
                      }
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                        <MessageSquare size={14} aria-hidden="true" />
                        <span>{r.room_title}</span>
                        <span class="subtle">· {r.sender_name}</span>
                      </span>
                      <span class="mono subtle">{fmtShortDate(r.sent_ts)}</span>
                    </button>
                  ))}
                </div>
              </div>
            )}
          </article>
          </>
        )}
      </main>
    </div>
  );
}
