import type { JSX } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import {
  Bell,
  ArrowUp,
  MapPin,
  Link2,
  Heart,
  MessageCircle,
  Aperture,
  Play,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtFullDateTime,
  fmtShortDate,
  parseJsonSafe,
  safeHttpUrl,
} from '../lib/api';
import { useQuery } from '../lib/query';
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

export function MomentsPage({
  onOpenLightbox,
}: {
  onOpenLightbox: (media: LightboxMedia) => void;
}) {
  const [items, setItems] = useState<WebMomentRow[]>([]);
  const [loadingMore, setLoadingMore] = useState(false);
  const [moreError, setMoreError] = useState(false);
  const [hasMore, setHasMore] = useState(true);
  const [notifOpen, setNotifOpen] = useState(false);
  const [pagedNotifs, setPagedNotifs] = useState<{
    first: MomentNotificationPage;
    page: MomentNotificationPage;
  }>();
  const [loadingMoreNotifs, setLoadingMoreNotifs] = useState(false);
  const [notifError, setNotifError] = useState(false);
  const [showTop, setShowTop] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const loadingMoreRef = useRef(false);
  const loadingMoreNotifsRef = useRef(false);

  const momentsQuery = useQuery<WebMomentRow[]>(
    '/api/moments?limit=30',
    (signal) => apiJson<WebMomentRow[]>('/api/moments?limit=30', { signal }).catch(() => []),
    { staleTimeMs: 30_000 }
  );

  const notifCountUrl = '/api/moment-notifications?limit=0';
  const notifCountQuery = useQuery<Pick<MomentNotificationPage, 'total'>>(
    notifCountUrl,
    (signal) => apiJson(notifCountUrl, { signal }),
    { staleTimeMs: 30_000 }
  );
  const notifListUrl = '/api/moment-notifications?limit=30';
  const notifsQuery = useQuery<MomentNotificationPage>(
    notifListUrl,
    (signal) => apiJson(notifListUrl, { signal }),
    { enabled: notifOpen, keepPreviousData: true, staleTimeMs: 30_000 }
  );
  const firstNotifPage = notifsQuery.data;
  // Keep appended pages across reopen, but not after the first page is refreshed.
  const notifPage =
    pagedNotifs && pagedNotifs.first === firstNotifPage ? pagedNotifs.page : firstNotifPage;
  const notifTotal = firstNotifPage?.total ?? notifCountQuery.data?.total ?? 0;
  const notifs = notifPage?.items ?? [];
  const notifCursor = notifPage?.next_cursor ?? null;

  useEffect(() => {
    const m = momentsQuery.data;
    if (!m) return;
    setItems(m);
    setHasMore(m.length >= 30);
  }, [momentsQuery.data]);

  useEffect(() => {
    setNotifError(false);
  }, [firstNotifPage]);

  const loadMore = async () => {
    if (loadingMoreRef.current || !hasMore || items.length === 0) return;
    const lastTs = items[items.length - 1].posted_ts;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    setMoreError(false);
    try {
      const next = await apiJson<WebMomentRow[]>(`/api/moments?before_ts=${lastTs}&limit=30`);
      if (!next || next.length === 0) {
        setHasMore(false);
      } else {
        setItems((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const fresh = next.filter((m) => !seen.has(m.id));
          return [...prev, ...fresh];
        });
        if (next.length < 30) setHasMore(false);
      }
    } catch {
      setMoreError(true);
    } finally {
      loadingMoreRef.current = false;
      setLoadingMore(false);
    }
  };

  const loadMoreNotifs = async () => {
    if (!notifOpen || !firstNotifPage || !notifCursor || loadingMoreNotifsRef.current) return;
    loadingMoreNotifsRef.current = true;
    setLoadingMoreNotifs(true);
    setNotifError(false);
    try {
      const res = await apiJson<MomentNotificationPage>(
        `/api/moment-notifications?cursor=${encodeURIComponent(notifCursor)}&limit=50`
      );
      const seen = new Set(notifs.map((n) => n.id));
      setPagedNotifs({
        first: firstNotifPage,
        page: { ...res, items: [...notifs, ...res.items.filter((n) => !seen.has(n.id))] },
      });
    } catch {
      setNotifError(true);
    } finally {
      loadingMoreNotifsRef.current = false;
      setLoadingMoreNotifs(false);
    }
  };

  const handleScroll = (e: JSX.TargetedUIEvent<HTMLDivElement>) => {
    setShowTop(e.currentTarget.scrollTop > 480);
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

  const loading = momentsQuery.loading && items.length === 0;

  return (
    <div ref={scrollRef} class="page-scroll" onScroll={handleScroll}>
      <div class="page-inner reading">
        <div class="page-head">
          <h1 class="page-title">朋友圈</h1>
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

        {loading ? (
          <LoadingState />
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
                return (
                  <article
                    key={m.id}
                    class={`card moment-card ${idx < 10 ? 'rise' : ''}`}
                    style={idx < 10 ? { animationDelay: `${idx * 30}ms` } : undefined}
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

                    {media.length > 0 && (
                      <div class={`moment-grid ${gridClass}`}>
                        {media.slice(0, 9).map((it, mi) => {
                          const isVideo = it.kind === 'video';
                          return (
                            <SheenCard
                              key={mi}
                              className="moment-img"
                              onClick={() =>
                                onOpenLightbox({
                                  sha256: it.blob_sha256,
                                  kind: isVideo ? 'video' : 'image',
                                  alt: m.author_name,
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
                                    <video
                                      src={`${blobUrl(it.blob_sha256)}#t=0.001`}
                                      muted
                                      playsInline
                                      preload="metadata"
                                    />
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
                    )}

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
            hasMore={hasMore}
            loading={loadingMore}
            error={moreError}
            cursor={items[items.length - 1]?.id}
            onLoadMore={() => void loadMore()}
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
          {!firstNotifPage ? (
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
              {notifs.map((n) => (
                <div
                  key={n.id}
                  style={{
                    padding: '10px 12px',
                    borderRadius: '12px',
                    background: 'var(--paper)',
                    fontSize: 'var(--fs-small)',
                  }}
                >
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      marginBottom: '4px',
                    }}
                  >
                    <strong>{n.from_nick || n.from_user || '联系人'}</strong>
                    <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                      {fmtShortDate(n.ts)}
                    </span>
                  </div>
                  <div class="muted">
                    {n.content || (n.notif_type === 1 ? '赞了你的朋友圈' : '评论了朋友圈')}
                  </div>
                </div>
              ))}
              <InfiniteScrollFooter
                compact
                hasMore={Boolean(notifCursor)}
                loading={loadingMoreNotifs}
                error={notifError}
                cursor={notifCursor}
                onLoadMore={() => void loadMoreNotifs()}
                endText={`已加载全部 ${notifs.length.toLocaleString('en-US')} 条`}
              />
            </div>
          )}
        </Drawer>
      )}
    </div>
  );
}
