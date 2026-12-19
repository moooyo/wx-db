import type { JSX } from 'preact';
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import {
  Bell,
  ArrowUp,
  MapPin,
  Link2,
  Heart,
  MessageCircle,
  Aperture,
  Play,
  RotateCcw,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtFullDateTime,
  fmtShortDate,
  navigate,
  parseJsonSafe,
  safeHttpUrl,
} from '../lib/api';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  LightboxMedia,
  MomentNotificationPage,
  WebMomentMediaItem,
  WebMomentRow,
} from '../lib/ui-types';
import {
  Avatar,
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  SheenCard,
} from '../components/Motion';
import { Drawer } from '../components/Overlays';

const MOMENTS_PAGE_SIZE = 30;
const MOMENTS_CONTEXT_HALF = Math.max(1, Math.floor(MOMENTS_PAGE_SIZE / 2));

function scrollMomentToCenter(scroller: HTMLElement, target: HTMLElement): number {
  const scrollerRect = scroller.getBoundingClientRect();
  const targetRect = target.getBoundingClientRect();
  const targetTopInScroller = targetRect.top - scrollerRect.top + scroller.scrollTop;
  const desiredTop = targetTopInScroller - (scroller.clientHeight - targetRect.height) / 2;
  const maxTop = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
  scroller.scrollTop = Math.max(0, Math.min(maxTop, desiredTop));
  return scroller.scrollTop;
}

export function MomentsPage({
  aroundId = null,
  onOpenLightbox,
}: {
  aroundId?: string | null;
  onOpenLightbox: (media: LightboxMedia) => void;
}) {
  const parsedAround = aroundId ? Number(aroundId) : null;
  const anchorId = parsedAround != null && Number.isFinite(parsedAround) ? parsedAround : null;
  const isContextMode = anchorId != null;

  const [notifOpen, setNotifOpen] = useState(false);
  const [showTop, setShowTop] = useState(false);
  const [ctxItems, setCtxItems] = useState<WebMomentRow[]>([]);
  const [ctxLoading, setCtxLoading] = useState(isContextMode);
  const [ctxError, setCtxError] = useState(false);
  const [hasNewer, setHasNewer] = useState(false);
  const [hasOlder, setHasOlder] = useState(false);
  const [loadingNewer, setLoadingNewer] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [olderError, setOlderError] = useState(false);
  const [flashId, setFlashId] = useState<number | null>(null);

  const scrollRef = useRef<HTMLDivElement>(null);
  const innerRef = useRef<HTMLDivElement>(null);
  const ctxGenRef = useRef(0);
  const newerAbortRef = useRef<AbortController | null>(null);
  const olderAbortRef = useRef<AbortController | null>(null);
  const loadingNewerRef = useRef(false);
  const loadingOlderRef = useRef(false);
  const pendingAroundRef = useRef<number | null>(null);
  const pinTargetRef = useRef<number | null>(null);
  const lastPinScrollRef = useRef(0);
  const prependAnchorRef = useRef<{ anchorId: number; anchorOffsetTop: number } | null>(null);

  const momentsQuery = useInfiniteQuery<WebMomentRow[], WebMomentRow, { ts: number; id: number }>({
    key: `/api/moments?limit=${MOMENTS_PAGE_SIZE}`,
    enabled: !isContextMode,
    fetchPage: (cursor, signal) =>
      apiJson<WebMomentRow[]>(
        cursor == null
          ? `/api/moments?limit=${MOMENTS_PAGE_SIZE}`
          : `/api/moments?before_ts=${cursor.ts}&before_id=${cursor.id}&limit=${MOMENTS_PAGE_SIZE}`,
        { signal }
      ),
    getItems: (page) => page || [],
    getNextCursor: (page) => {
      if (!page || page.length < MOMENTS_PAGE_SIZE) return null;
      const last = page[page.length - 1];
      return { ts: last.posted_ts, id: last.id };
    },
    getItemKey: (m) => m.id,
    staleTimeMs: 30_000,
  });

  // Load context window whenever `?around=<id>` changes.
  useEffect(() => {
    const gen = ++ctxGenRef.current;
    newerAbortRef.current?.abort();
    newerAbortRef.current = null;
    olderAbortRef.current?.abort();
    olderAbortRef.current = null;
    loadingNewerRef.current = false;
    loadingOlderRef.current = false;
    prependAnchorRef.current = null;
    setLoadingNewer(false);
    setLoadingOlder(false);
    setOlderError(false);

    if (anchorId == null) {
      pendingAroundRef.current = null;
      pinTargetRef.current = null;
      setCtxItems([]);
      setCtxLoading(false);
      setCtxError(false);
      setHasNewer(false);
      setHasOlder(false);
      setFlashId(null);
      if (scrollRef.current) scrollRef.current.scrollTop = 0;
      return;
    }

    pendingAroundRef.current = anchorId;
    pinTargetRef.current = anchorId;
    const ctrl = new AbortController();
    setCtxLoading(true);
    setCtxError(false);
    setCtxItems([]);
    setHasNewer(false);
    setHasOlder(false);

    apiJson<WebMomentRow[]>(`/api/moments?around=${anchorId}&limit=${MOMENTS_PAGE_SIZE}`, {
      signal: ctrl.signal,
    })
      .then((rows) => {
        if (ctrl.signal.aborted || gen !== ctxGenRef.current) return;
        const list = rows || [];
        const anchorIdx = list.findIndex((m) => m.id === anchorId);
        setFlashId(anchorId);
        setCtxItems(list);
        if (anchorIdx >= 0) {
          setHasNewer(anchorIdx >= MOMENTS_CONTEXT_HALF);
          setHasOlder(list.length - 1 - anchorIdx >= MOMENTS_CONTEXT_HALF);
        } else {
          setHasNewer(list.length >= MOMENTS_CONTEXT_HALF);
          setHasOlder(list.length >= MOMENTS_CONTEXT_HALF);
        }
        setCtxLoading(false);
      })
      .catch(() => {
        if (ctrl.signal.aborted || gen !== ctxGenRef.current) return;
        pendingAroundRef.current = null;
        pinTargetRef.current = null;
        setCtxItems([]);
        setCtxError(true);
        setCtxLoading(false);
      });

    return () => {
      ctrl.abort();
      newerAbortRef.current?.abort();
      newerAbortRef.current = null;
      olderAbortRef.current?.abort();
      olderAbortRef.current = null;
    };
  }, [anchorId]);

  // Center the target moment synchronously before paint, or preserve scroll anchor after prepending newer items.
  useLayoutEffect(() => {
    const scroller = scrollRef.current;
    if (!scroller || !isContextMode || ctxLoading) return;

    if (prependAnchorRef.current) {
      const snap = prependAnchorRef.current;
      prependAnchorRef.current = null;
      const anchorEl = document.getElementById(`moment-${snap.anchorId}`);
      if (anchorEl) {
        const nextTop = anchorEl.getBoundingClientRect().top - scroller.getBoundingClientRect().top;
        scroller.scrollTop += nextTop - snap.anchorOffsetTop;
      }
      return;
    }

    if (pendingAroundRef.current != null && ctxItems.length > 0) {
      const targetId = pendingAroundRef.current;
      pendingAroundRef.current = null;
      const targetEl = document.getElementById(`moment-${targetId}`);
      if (targetEl) {
        lastPinScrollRef.current = scrollMomentToCenter(scroller, targetEl);
      } else {
        pinTargetRef.current = null;
      }
    }
  }, [ctxItems, ctxLoading, isContextMode]);

  // Keep target moment centered while lazy images settle; release immediately on user scroll.
  useEffect(() => {
    if (!isContextMode || ctxLoading || ctxItems.length === 0) return;
    const scroller = scrollRef.current;
    const inner = innerRef.current;
    if (!scroller || !inner) return;

    const keepTargetCentered = () => {
      const targetId = pinTargetRef.current;
      if (targetId == null) return;
      const targetEl = document.getElementById(`moment-${targetId}`);
      if (!targetEl) return;
      lastPinScrollRef.current = scrollMomentToCenter(scroller, targetEl);
    };
    const releasePin = () => {
      pinTargetRef.current = null;
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (
        e.key === 'ArrowUp' ||
        e.key === 'ArrowDown' ||
        e.key === 'PageUp' ||
        e.key === 'PageDown' ||
        e.key === 'Home' ||
        e.key === 'End' ||
        e.key === ' '
      ) {
        releasePin();
      }
    };

    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(keepTargetCentered);
      ro.observe(inner);
      ro.observe(scroller);
    }
    scroller.addEventListener('load', keepTargetCentered, true);
    scroller.addEventListener('wheel', releasePin, { passive: true });
    scroller.addEventListener('touchstart', releasePin, { passive: true });
    window.addEventListener('keydown', onKeyDown);

    const settleTimer = setTimeout(releasePin, 3000);
    return () => {
      clearTimeout(settleTimer);
      ro?.disconnect();
      scroller.removeEventListener('load', keepTargetCentered, true);
      scroller.removeEventListener('wheel', releasePin);
      scroller.removeEventListener('touchstart', releasePin);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [isContextMode, anchorId, ctxLoading, ctxItems.length]);

  const loadNewerCtx = async () => {
    if (!isContextMode || loadingNewerRef.current || !hasNewer || ctxItems.length === 0) return;
    pinTargetRef.current = null;
    const gen = ctxGenRef.current;
    const first = ctxItems[0];
    newerAbortRef.current?.abort();
    const ctrl = new AbortController();
    newerAbortRef.current = ctrl;
    loadingNewerRef.current = true;
    setLoadingNewer(true);
    try {
      const newer = await apiJson<WebMomentRow[]>(
        `/api/moments?after_ts=${first.posted_ts}&after_id=${first.id}&limit=${MOMENTS_PAGE_SIZE}`,
        { signal: ctrl.signal }
      );
      if (ctrl.signal.aborted || gen !== ctxGenRef.current) return;
      if (!newer || newer.length === 0) {
        setHasNewer(false);
      } else {
        const scroller = scrollRef.current;
        const anchorEl = document.getElementById(`moment-${first.id}`);
        if (scroller && anchorEl) {
          prependAnchorRef.current = {
            anchorId: first.id,
            anchorOffsetTop:
              anchorEl.getBoundingClientRect().top - scroller.getBoundingClientRect().top,
          };
        }
        setCtxItems((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const fresh = newer.filter((m) => !seen.has(m.id));
          return fresh.length ? [...fresh, ...prev] : prev;
        });
        if (newer.length < MOMENTS_PAGE_SIZE) setHasNewer(false);
      }
    } catch {
      // ignore aborted or transient error; user can retry via button
    } finally {
      if (newerAbortRef.current === ctrl) newerAbortRef.current = null;
      if (gen === ctxGenRef.current) {
        loadingNewerRef.current = false;
        setLoadingNewer(false);
      }
    }
  };

  const loadOlderCtx = async () => {
    if (
      !isContextMode ||
      pinTargetRef.current != null ||
      loadingOlderRef.current ||
      !hasOlder ||
      ctxItems.length === 0
    ) {
      return;
    }
    const gen = ctxGenRef.current;
    const last = ctxItems[ctxItems.length - 1];
    olderAbortRef.current?.abort();
    const ctrl = new AbortController();
    olderAbortRef.current = ctrl;
    loadingOlderRef.current = true;
    setLoadingOlder(true);
    setOlderError(false);
    try {
      const older = await apiJson<WebMomentRow[]>(
        `/api/moments?before_ts=${last.posted_ts}&before_id=${last.id}&limit=${MOMENTS_PAGE_SIZE}`,
        { signal: ctrl.signal }
      );
      if (ctrl.signal.aborted || gen !== ctxGenRef.current) return;
      if (!older || older.length === 0) {
        setHasOlder(false);
      } else {
        setCtxItems((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const fresh = older.filter((m) => !seen.has(m.id));
          return fresh.length ? [...prev, ...fresh] : prev;
        });
        if (older.length < MOMENTS_PAGE_SIZE) setHasOlder(false);
      }
    } catch {
      if (!ctrl.signal.aborted && gen === ctxGenRef.current) setOlderError(true);
    } finally {
      if (olderAbortRef.current === ctrl) olderAbortRef.current = null;
      if (gen === ctxGenRef.current) {
        loadingOlderRef.current = false;
        setLoadingOlder(false);
      }
    }
  };

  const notifCountUrl = '/api/moment-notifications?limit=0';
  const notifCountQuery = useQuery<Pick<MomentNotificationPage, 'total'>>(
    notifCountUrl,
    (signal) => apiJson(notifCountUrl, { signal }),
    { staleTimeMs: 30_000 }
  );

  const notifsQuery = useInfiniteQuery<
    MomentNotificationPage,
    MomentNotificationPage['items'][number]
  >({
    key: '/api/moment-notifications?limit=30',
    enabled: notifOpen,
    fetchPage: (cursor, signal) =>
      apiJson<MomentNotificationPage>(
        cursor == null
          ? '/api/moment-notifications?limit=30'
          : `/api/moment-notifications?cursor=${encodeURIComponent(cursor)}&limit=50`,
        { signal }
      ),
    getItems: (page) => page.items || [],
    getNextCursor: (page) => page.next_cursor || null,
    getItemKey: (n) => n.id,
    staleTimeMs: 30_000,
  });

  const items = isContextMode ? ctxItems : momentsQuery.items;
  const loading = isContextMode ? ctxLoading : momentsQuery.loading && items.length === 0;
  const notifTotal = notifsQuery.firstPage?.total ?? notifCountQuery.data?.total ?? 0;
  const notifs = notifsQuery.items;

  const handleScroll = (e: JSX.TargetedUIEvent<HTMLDivElement>) => {
    const el = e.currentTarget;
    if (pinTargetRef.current != null) {
      if (Math.abs(el.scrollTop - lastPinScrollRef.current) > 8) {
        pinTargetRef.current = null;
      } else {
        lastPinScrollRef.current = el.scrollTop;
      }
    }
    setShowTop(el.scrollTop > 480);
  };

  const grouped: Array<{ year: number | string; list: WebMomentRow[] }> = [];
  let curYear: number | string | null = null;
  items.forEach((m) => {
    const y: number | string = m.posted_ts ? new Date(m.posted_ts * 1000).getFullYear() : '未知';
    if (y !== curYear) {
      curYear = y;
      grouped.push({ year: y, list: [] });
    }
    grouped[grouped.length - 1].list.push(m);
  });

  return (
    <div
      ref={scrollRef}
      class="page-scroll"
      style={isContextMode ? { overflowAnchor: 'none' } : undefined}
      onScroll={handleScroll}
    >
      <div ref={innerRef} class="page-inner reading">
        <div class="page-head">
          <h1 class="page-title">朋友圈</h1>
          <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
            {isContextMode && (
              <button
                type="button"
                class="btn btn-secondary press"
                onClick={() => navigate('/moments')}
              >
                <RotateCcw size={14} aria-hidden="true" />
                <span>回到最新</span>
              </button>
            )}
            <button
              type="button"
              class="btn btn-secondary press"
              onClick={() => setNotifOpen(true)}
            >
              <Bell size={15} aria-hidden="true" />
              <span>赞与评论</span>
              <span class="mono subtle">{notifTotal}</span>
            </button>
          </div>
        </div>

        {isContextMode && !loading && hasNewer && (
          <div style={{ textAlign: 'center', marginBottom: '16px' }}>
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              disabled={loadingNewer}
              onClick={() => void loadNewerCtx()}
            >
              {loadingNewer ? '正在载入更新的朋友圈…' : '载入更新的朋友圈'}
            </button>
          </div>
        )}

        {loading ? (
          <LoadingState />
        ) : ctxError ? (
          <EmptyState
            icon={Aperture}
            text="未找到对应的朋友圈动态"
            action={
              <button
                type="button"
                class="btn btn-secondary btn-sm press"
                onClick={() => navigate('/moments')}
              >
                查看最新朋友圈
              </button>
            }
          />
        ) : items.length === 0 ? (
          <EmptyState icon={Aperture} text="暂无朋友圈记录" />
        ) : (
          grouped.map((g) => (
            <section key={String(g.year)} style={{ marginBottom: '28px' }}>
              <div
                class="mono subtle"
                style={{
                  fontSize: 'var(--fs-meta)',
                  letterSpacing: '0.08em',
                  marginBottom: '12px',
                  paddingLeft: '4px',
                }}
              >
                {g.year}
              </div>
              {g.list.map((m, idx) => {
                const media = parseJsonSafe<WebMomentMediaItem[]>(m.media_json, []).filter(
                  (x): x is WebMomentMediaItem & { blob_sha256: string } =>
                    Boolean(x && x.blob_sha256)
                );
                const gridClass =
                  media.length === 1
                    ? 'single'
                    : media.length === 2 || media.length === 4
                      ? 'two'
                      : '';
                const useRise = !isContextMode && idx < 10;
                const isFlashing = flashId === m.id;
                return (
                  <article
                    key={m.id}
                    id={`moment-${m.id}`}
                    class={`card moment-card ${useRise ? 'rise' : ''} ${isFlashing ? 'flash' : ''}`}
                    style={useRise ? { animationDelay: `${idx * 30}ms` } : undefined}
                  >
                    <div
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        gap: '12px',
                        marginBottom: '10px',
                      }}
                    >
                      <Avatar
                        id={m.author}
                        name={m.author_name}
                        sha256={m.author_avatar}
                        size={40}
                      />
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div style={{ fontWeight: 600, color: 'var(--ink)' }}>{m.author_name}</div>
                        <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                          {fmtFullDateTime(m.posted_ts)}
                        </div>
                      </div>
                    </div>

                    {m.text && (
                      <div class="msg-text" style={{ marginBottom: media.length ? '10px' : '0' }}>
                        {m.text}
                      </div>
                    )}

                    {media.length > 0 && (() => {
                      const visibleMedia = media.slice(0, 9);
                      const galleryItems: LightboxMedia[] = visibleMedia.map((item, idx) => ({
                        sha256: item.blob_sha256,
                        kind: item.kind === 'video' ? 'video' : 'image',
                        alt: `${m.author_name} 的动态媒体 ${idx + 1}`,
                      }));
                      return (
                        <div class={`moment-grid ${gridClass}`}>
                          {visibleMedia.map((it, mi) => {
                            const isVideo = it.kind === 'video';
                            return (
                              <SheenCard
                                key={mi}
                                className="moment-img"
                                ariaLabel={
                                  isVideo
                                    ? `播放 ${m.author_name} 的视频`
                                    : `预览 ${m.author_name} 的第 ${mi + 1} 张图片`
                                }
                                onClick={() =>
                                  onOpenLightbox({
                                    ...galleryItems[mi],
                                    items: galleryItems.length > 1 ? galleryItems : undefined,
                                    index: mi,
                                  })
                                }
                              >
                                {isVideo ? (
                                  <>
                                    {it.thumb_sha256 ? (
                                      <img
                                        src={blobUrl(it.thumb_sha256, { thumb: 480 })}
                                        alt="视频封面"
                                        loading="lazy"
                                      />
                                    ) : (
                                      <video muted playsInline preload="none" aria-hidden="true" />
                                    )}
                                    <span class="moment-play" aria-hidden="true">
                                      <Play size={18} fill="currentColor" />
                                    </span>
                                  </>
                                ) : (
                                  <img
                                    src={blobUrl(it.blob_sha256, { thumb: 480 })}
                                    alt=""
                                    loading="lazy"
                                  />
                                )}
                              </SheenCard>
                            );
                          })}
                        </div>
                      );
                    })()}

                    {(m.link_title || m.link_url) &&
                      (() => {
                        const safeLinkUrl = safeHttpUrl(m.link_url);
                        const label = m.link_title || m.link_url;
                        return safeLinkUrl ? (
                          <a
                            href={safeLinkUrl}
                            target="_blank"
                            rel="noopener noreferrer"
                            class="rich-card row sheen"
                            style={{ maxWidth: '100%', marginTop: '10px' }}
                          >
                            <Link2 size={16} aria-hidden="true" />
                            <span class="truncate" style={{ color: 'var(--ink)' }}>
                              {label}
                            </span>
                          </a>
                        ) : (
                          <div
                            class="rich-card row"
                            style={{ maxWidth: '100%', marginTop: '10px', cursor: 'default' }}
                          >
                            <Link2 size={16} aria-hidden="true" />
                            <span class="truncate" style={{ color: 'var(--ink)' }}>
                              {label}
                            </span>
                          </div>
                        );
                      })()}

                    {m.location && (
                      <div
                        class="subtle"
                        style={{
                          display: 'flex',
                          alignItems: 'center',
                          gap: '5px',
                          fontSize: 'var(--fs-meta)',
                          marginTop: '10px',
                        }}
                      >
                        <MapPin size={13} aria-hidden="true" />
                        <span>{m.location}</span>
                      </div>
                    )}

                    {((m.like_names && m.like_names.length > 0) ||
                      (m.comments_resolved && m.comments_resolved.length > 0)) && (
                      <div class="moment-social">
                        {m.like_names && m.like_names.length > 0 && (
                          <div
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              gap: '6px',
                              color: 'var(--jade-ink)',
                            }}
                          >
                            <Heart size={13} aria-hidden="true" />
                            <span>{m.like_names.join('、')}</span>
                          </div>
                        )}
                        {(m.comments_resolved || []).map((c, ci) => (
                          <div key={ci} style={{ display: 'flex', gap: '6px', lineHeight: 1.5 }}>
                            <MessageCircle
                              size={12}
                              style={{ marginTop: '4px', flexShrink: 0, color: 'var(--subtle)' }}
                              aria-hidden="true"
                            />
                            <div>
                              <strong style={{ color: 'var(--ink)' }}>{c.name}</strong>
                              {c.reply_to_name && (
                                <span class="subtle"> 回复 {c.reply_to_name}</span>
                              )}
                              <span>：{c.content}</span>
                            </div>
                          </div>
                        ))}
                      </div>
                    )}
                  </article>
                );
              })}
            </section>
          ))
        )}

        {!loading && items.length > 0 && (
          <InfiniteScrollFooter
            hasMore={isContextMode ? hasOlder : momentsQuery.hasMore}
            loading={isContextMode ? loadingOlder : momentsQuery.loadingMore}
            error={isContextMode ? olderError : Boolean(momentsQuery.moreError)}
            cursor={items[items.length - 1]?.id}
            onLoadMore={() => void (isContextMode ? loadOlderCtx() : momentsQuery.loadMore())}
            loadingText="载入更早的朋友圈…"
            endText="— 已到底部 —"
          />
        )}
      </div>

      {showTop && (
        <button
          type="button"
          class="btn btn-primary press"
          aria-label="回到顶部"
          onClick={() => scrollRef.current?.scrollTo({ top: 0, behavior: 'smooth' })}
          style={{
            position: 'fixed',
            right: '28px',
            bottom: '28px',
            width: '44px',
            height: '44px',
            padding: 0,
            borderRadius: '22px',
            boxShadow: 'var(--float)',
          }}
        >
          <ArrowUp size={18} aria-hidden="true" />
        </button>
      )}

      {notifOpen && (
        <Drawer
          title="赞与评论"
          subtitle={`共 ${notifTotal} 条互动`}
          onClose={() => setNotifOpen(false)}
        >
          {!notifsQuery.firstPage ? (
            notifsQuery.error ? (
              <EmptyState
                text="互动通知加载失败"
                action={
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm press"
                    onClick={() => void notifsQuery.refetch()}
                  >
                    重试
                  </button>
                }
              />
            ) : (
              <LoadingState text="正在载入互动通知…" />
            )
          ) : notifs.length === 0 ? (
            <EmptyState text="暂无互动通知" />
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '10px' }}>
              {notifs.map((n) => {
                const matchedLocal =
                  n.moment_id != null
                    ? items.find((m) => m.id === n.moment_id)
                    : n.feed_id
                      ? items.find((m) => m.tid === n.feed_id)
                      : undefined;
                const targetId = n.moment_id ?? matchedLocal?.id ?? null;
                const localMedia = matchedLocal
                  ? parseJsonSafe<WebMomentMediaItem[]>(matchedLocal.media_json, [])
                  : [];
                const previewThumb =
                  n.moment_thumb_sha256 ||
                  localMedia[0]?.thumb_sha256 ||
                  localMedia[0]?.blob_sha256 ||
                  null;
                const previewText = (n.moment_text || matchedLocal?.text || '').trim();
                const senderName = n.from_nick || n.from_user || '联系人';

                const jumpToMoment = () => {
                  if (targetId == null) return;
                  setNotifOpen(false);
                  const targetEl = document.getElementById(`moment-${targetId}`);
                  if (targetEl && scrollRef.current) {
                    scrollMomentToCenter(scrollRef.current, targetEl);
                    setFlashId(targetId);
                    setTimeout(() => setFlashId((cur) => (cur === targetId ? null : cur)), 2200);
                  } else {
                    navigate(`/moments?around=${targetId}`);
                  }
                };

                return (
                  <button
                    key={n.id}
                    type="button"
                    disabled={targetId == null}
                    onClick={jumpToMoment}
                    class={`moment-notif-item ${targetId != null ? 'press' : ''}`}
                    style={{
                      display: 'flex',
                      alignItems: 'flex-start',
                      gap: '10px',
                      width: '100%',
                      textAlign: 'left',
                      border: 0,
                      padding: '10px 12px',
                      borderRadius: '12px',
                      background: 'var(--card-inset)',
                      fontSize: 'var(--fs-small)',
                      cursor: targetId != null ? 'pointer' : 'default',
                    }}
                  >
                    <Avatar
                      id={n.from_user || n.id}
                      name={senderName}
                      sha256={n.from_avatar}
                      size={32}
                    />
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div
                        style={{
                          display: 'flex',
                          justifyContent: 'space-between',
                          alignItems: 'center',
                          gap: '8px',
                          marginBottom: '3px',
                        }}
                      >
                        <strong class="truncate" style={{ color: 'var(--ink)' }}>
                          {senderName}
                        </strong>
                        <span
                          class="mono subtle"
                          style={{ fontSize: 'var(--fs-micro)', flexShrink: 0 }}
                        >
                          {fmtShortDate(n.ts)}
                        </span>
                      </div>
                      <div class="muted" style={{ lineHeight: 1.45 }}>
                        {n.content || (n.notif_type === 1 ? '赞了你的朋友圈' : '评论了朋友圈')}
                      </div>
                      {previewText && !previewThumb && (
                        <div
                          class="subtle truncate"
                          style={{
                            fontSize: 'var(--fs-micro)',
                            marginTop: '4px',
                            paddingLeft: '8px',
                            borderLeft: '2px solid var(--line)',
                          }}
                        >
                          {previewText}
                        </div>
                      )}
                    </div>
                    {previewThumb ? (
                      <img
                        src={blobUrl(previewThumb, { thumb: 240 })}
                        alt=""
                        loading="lazy"
                        style={{
                          width: '44px',
                          height: '44px',
                          borderRadius: '8px',
                          objectFit: 'cover',
                          flexShrink: 0,
                          background: 'var(--sunken)',
                        }}
                      />
                    ) : previewText ? null : targetId != null ? (
                      <span class="chip" style={{ flexShrink: 0 }}>
                        查看
                      </span>
                    ) : null}
                  </button>
                );
              })}
              <InfiniteScrollFooter
                compact
                hasMore={notifsQuery.hasMore}
                loading={notifsQuery.loadingMore}
                error={Boolean(notifsQuery.moreError)}
                cursor={notifsQuery.nextCursor}
                onLoadMore={() => void notifsQuery.loadMore()}
                endText={`已加载全部 ${notifs.length.toLocaleString('en-US')} 条`}
              />
            </div>
          )}
        </Drawer>
      )}
    </div>
  );
}
