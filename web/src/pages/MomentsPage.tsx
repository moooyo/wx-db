import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Heart, PanelRight, Play, X } from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtDate,
  fmtFullDateTime,
  fmtMonthKey,
  fmtMonthLabel,
  getLocalTzOffsetMins,
  monthToUnixRange,
  navigate,
  parseJsonSafe,
  qs,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  AnchorRect,
  ArchiveStatusResponse,
  ContactProfile,
  LightboxMedia,
  MomentNotificationPage,
  MomentNotificationRow,
  MomentSearchResponse,
  MomentStatsResponse,
  WebMomentMediaItem,
  WebMomentRow,
} from '../lib/ui-types';
import {
  Avatar,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
} from '../components/Motion';
import { MonthBars, buildYearMonths, yearsGridCols } from '../components/MonthBars';
import { Popover } from '../components/overlays/Primitives';

export interface MomentsPageProps {
  aroundId: string | null;
  authorParam: string | null;
  onOpenLightbox: (media: LightboxMedia) => void;
}

interface MomentsMemState {
  author: string | null;
  authorName: string | null;
  side: boolean;
  stab: 'b' | 'n';
  cy: number;
  curMonth: string;
}

export function MomentsPage({
  aroundId,
  authorParam,
  onOpenLightbox,
}: MomentsPageProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const scrRef = useRef<HTMLDivElement>(null);
  const mem = !aroundId && !authorParam ? getPageState<MomentsMemState>('moments:state') : undefined;

  const nowYear = new Date().getFullYear();
  const nowMonth = `${nowYear}-${String(new Date().getMonth() + 1).padStart(2, '0')}`;
  const parsedAround = aroundId && Number.isFinite(Number(aroundId)) ? Number(aroundId) : null;

  const [author, setAuthor] = useState<string | null>(authorParam ?? mem?.author ?? null);
  const [authorName, setAuthorName] = useState<string | null>(mem?.authorName ?? null);
  const [monthFilter, setMonthFilter] = useState<string | null>(null);
  const [side, setSide] = useState<boolean>(
    mem?.side ?? (typeof window !== 'undefined' ? window.innerWidth >= 1180 : true)
  );
  const [sideMoved, setSideMoved] = useState(false);
  const [stab, setStab] = useState<'b' | 'n'>(mem?.stab ?? 'b');
  const [cy, setCy] = useState<number>(mem?.cy ?? nowYear);
  const [curMonth, setCurMonth] = useState<string>(mem?.curMonth ?? nowMonth);
  const [flashId, setFlashId] = useState<number | null>(parsedAround);
  const [jumpTargetId, setJumpTargetId] = useState<number | null>(parsedAround);
  const [profilePop, setProfilePop] = useState<{
    handle: string;
    name: string;
    avatar: string | null;
    rect: AnchorRect;
  } | null>(null);

  const tz = useMemo(() => getLocalTzOffsetMins(), []);

  useEffect(() => {
    if (authorParam !== null) {
      setAuthor(authorParam);
      setMonthFilter(null);
    }
  }, [authorParam]);

  useEffect(() => {
    if (parsedAround != null) {
      setJumpTargetId(parsedAround);
      setFlashId(parsedAround);
      const t = window.setTimeout(() => setFlashId(null), 2400);
      return () => window.clearTimeout(t);
    }
  }, [parsedAround]);

  // Responsive side panel auto-collapse at <1180px
  const narrowInitRef = useRef<boolean | undefined>(undefined);
  useEffect(() => {
    const el = rootRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      const n = el.offsetWidth < 1180;
      const first = narrowInitRef.current === undefined;
      if (n === narrowInitRef.current) return;
      narrowInitRef.current = n;
      if (n || !first) setSide(!n);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  useEffect(() => {
    savePageState<MomentsMemState>('moments:state', {
      author,
      authorName,
      side,
      stab,
      cy,
      curMonth,
    });
  }, [author, authorName, side, stab, cy, curMonth]);

  const { data: statusData } = useQuery<ArchiveStatusResponse>(
    '/api/status',
    (signal) => apiJson<ArchiveStatusResponse>('/api/status', { signal }),
    { staleTimeMs: 60_000 }
  );

  const statsUrl = `/api/moments/stats${qs({ author: author || undefined, tz })}`;
  const { data: stats } = useQuery<MomentStatsResponse>(
    statsUrl,
    (signal) => apiJson<MomentStatsResponse>(statsUrl, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );

  const allStatsUrl = `/api/moments/stats${qs({ tz })}`;
  const { data: allStats } = useQuery<MomentStatsResponse>(
    allStatsUrl,
    (signal) => apiJson<MomentStatsResponse>(allStatsUrl, { signal }),
    { staleTimeMs: 60_000 }
  );

  const { data: notisData } = useQuery<MomentNotificationPage>(
    stab === 'n' ? '/api/moment-notifications?limit=60' : null,
    (signal) => apiJson<MomentNotificationPage>('/api/moment-notifications?limit=60', { signal }),
    { staleTimeMs: 60_000 }
  );

  // Context query when jumping to a specific moment ID
  const ctxUrl =
    jumpTargetId != null
      ? `/api/moments${qs({
          around: jumpTargetId,
          author: author || undefined,
          limit: 21,
        })}`
      : null;
  const { data: ctxMoments } = useQuery<WebMomentRow[]>(
    ctxUrl,
    (signal) => apiJson<WebMomentRow[]>(ctxUrl!, { signal }),
    { staleTimeMs: 15_000 }
  );

  const monthBounds = useMemo(
    () => (monthFilter ? monthToUnixRange(monthFilter) : { after: null, before: null }),
    [monthFilter]
  );

  const feedKey =
    jumpTargetId != null
      ? null
      : monthFilter
        ? `/api/moments/search${qs({
            author: author || undefined,
            after: monthBounds.after ?? undefined,
            before: monthBounds.before ?? undefined,
            limit: 30,
          })}`
        : `/api/moments${qs({ author: author || undefined, limit: 25 })}`;

  const feed = useInfiniteQuery<WebMomentRow[] | MomentSearchResponse, WebMomentRow, string>({
    key: feedKey,
    enabled: Boolean(feedKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) => {
      if (monthFilter) {
        return apiJson<MomentSearchResponse>(
          `/api/moments/search${qs({
            author: author || undefined,
            after: monthBounds.after ?? undefined,
            before: monthBounds.before ?? undefined,
            cursor: cursor ?? undefined,
            limit: 30,
          })}`,
          { signal }
        );
      }
      const [tsStr, idStr] = cursor ? cursor.split('|') : ['', ''];
      return apiJson<WebMomentRow[]>(
        `/api/moments${qs({
          author: author || undefined,
          before_ts: tsStr ? Number(tsStr) : undefined,
          before_id: idStr ? Number(idStr) : undefined,
          limit: 25,
        })}`,
        { signal }
      );
    },
    getItems: (p) => (Array.isArray(p) ? p : p.hits || []),
    getNextCursor: (p) => {
      if (Array.isArray(p)) {
        if (p.length < 25) return null;
        const last = p[p.length - 1];
        return `${last.posted_ts}|${last.id}`;
      }
      return p.next_cursor;
    },
    getItemKey: (m) => m.id,
  });

  const moments = jumpTargetId != null && ctxMoments ? ctxMoments : feed.items;

  const settledTargetRef = useRef<number | null>(null);
  useLayoutEffect(() => {
    if (jumpTargetId == null || !ctxMoments || !scrRef.current) return;
    if (settledTargetRef.current === jumpTargetId) return;
    const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${jumpTargetId}"]`);
    if (el) {
      settledTargetRef.current = jumpTargetId;
      const sc = scrRef.current;
      sc.scrollTop += el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 74;
    }
  }, [jumpTargetId, ctxMoments]);

  const restoredRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredRef.current || jumpTargetId != null || !scrRef.current) return;
    restoredRef.current = true;
    const y = getSavedScroll('moments:feed');
    if (y > 0) scrRef.current.scrollTop = y;
  }, [jumpTargetId]);

  const availableYears = useMemo(() => {
    const ys = stats?.years?.length ? stats.years : allStats?.years || [];
    if (ys.length > 0) return ys;
    return [nowYear];
  }, [stats?.years, allStats?.years, nowYear]);

  useEffect(() => {
    if (availableYears.length > 0 && !availableYears.includes(cy)) {
      setCy(availableYears[availableYears.length - 1]);
    }
  }, [availableYears, cy]);

  const { data: popProfile } = useQuery<ContactProfile>(
    profilePop ? `/api/contacts/${encodeURIComponent(profilePop.handle)}/profile` : null,
    (signal) =>
      apiJson<ContactProfile>(
        `/api/contacts/${encodeURIComponent(profilePop!.handle)}/profile`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const activeWhoLabel = useMemo(() => {
    if (!author || author === 'self' || author === 'me') return null;
    if (statusData?.self_wxid && author === statusData.self_wxid) return null;
    if (authorName) return authorName;
    const found = allStats?.authors?.find((a) => a.handle === author);
    if (found) return found.display_name;
    const m = moments.find((x) => x.author === author);
    return m?.author_name || author;
  }, [author, authorName, statusData?.self_wxid, allStats?.authors, moments]);

  const isSelfFilter =
    author === 'self' ||
    author === 'me' ||
    Boolean(statusData?.self_wxid && author === statusData.self_wxid);

  const selectAuthor = useCallback((handle: string | null, name: string | null) => {
    setAuthor(handle);
    setAuthorName(name);
    setMonthFilter(null);
    setJumpTargetId(null);
    setProfilePop(null);
    if (rootRef.current && rootRef.current.offsetWidth < 1180) {
      setSide(false);
    }
    if (scrRef.current) scrRef.current.scrollTop = 0;
  }, []);

  const handleScroll = () => {
    const sc = scrRef.current;
    if (!sc) return;
    saveScroll('moments:feed', sc.scrollTop);
    const top = sc.getBoundingClientRect().top;
    let cur = curMonth;
    for (const el of sc.querySelectorAll<HTMLElement>('[data-ym]')) {
      if (el.getBoundingClientRect().top - top <= 160) {
        cur = el.dataset.ym || cur;
      } else {
        break;
      }
    }
    if (cur !== curMonth) {
      setCurMonth(cur);
      const y = Number(cur.slice(0, 4));
      if (availableYears.includes(y)) setCy(y);
    }
    if (
      jumpTargetId == null &&
      feed.hasMore &&
      !feed.loadingMore &&
      sc.scrollHeight - sc.scrollTop - sc.clientHeight < 500
    ) {
      void feed.loadMore();
    }
  };

  const openMomentMedia = (
    m: WebMomentRow,
    items: WebMomentMediaItem[],
    idx: number,
    el: HTMLElement
  ) => {
    const valid = items.filter((it) => it.blob_sha256 || it.thumb_sha256);
    const gallery: LightboxMedia[] = valid.map((it) => {
      const s = it.blob_sha256 || it.thumb_sha256!;
      const vid = it.kind === 'video';
      return {
        sha256: s,
        thumbSha256: it.thumb_sha256,
        kind: vid ? 'video' : 'image',
        coverOnly: vid && !it.blob_sha256,
        senderName: m.author_name,
        senderAvatar: m.author_avatar,
        sentTs: m.posted_ts,
      };
    });
    const picked = gallery[idx];
    if (!picked) return;
    const imgEl = el.querySelector('img') || el;
    const box = scrRef.current;
    onOpenLightbox({
      ...picked,
      originRect: imgEl.getBoundingClientRect(),
      items: gallery,
      index: idx,
      getThumbRect: (item) => {
        if (!box) return null;
        const found = box.querySelector<HTMLElement>(
          `[data-id="${m.id}"] [data-thumb-sha="${CSS.escape(item.sha256)}"]`
        );
        if (!found) return null;
        const r = found.getBoundingClientRect();
        const b = box.getBoundingClientRect();
        if (r.bottom < b.top || r.top > b.bottom) return null;
        return r;
      },
    });
  };

  const yearMonths = useMemo(
    () => buildYearMonths(cy, stats?.months || {}),
    [cy, stats?.months]
  );

  const publishers = useMemo(() => {
    const list = allStats?.authors || [];
    return list.filter((p) => !p.is_self && p.handle !== statusData?.self_wxid);
  }, [allStats?.authors, statusData?.self_wxid]);

  const jumpToNotification = (n: MomentNotificationRow) => {
    if (n.moment_id == null) return;
    setAuthor(null);
    setAuthorName(null);
    setMonthFilter(null);
    settledTargetRef.current = null;
    setJumpTargetId(n.moment_id);
    setFlashId(n.moment_id);
    if (rootRef.current && rootRef.current.offsetWidth < 1180) {
      setSide(false);
    }
    window.setTimeout(() => setFlashId(null), 2400);
  };

  return (
    <div
      ref={rootRef}
      class="wx solo"
      onKeyDown={(e) => {
        if (e.key === 'Escape') setProfilePop(null);
        else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
          e.preventDefault();
          navigate('/search');
        }
      }}
    >
      <div class={`stage ${sideMoved ? 'mv' : ''}`}>
        <main class={`main hasp ${side ? '' : 'off'}`} aria-label="朋友圈">
          <div
            ref={scrRef}
            class="scr flow"
            tabIndex={0}
            aria-label="朋友圈"
            onScroll={handleScroll}
          >
            <div class="feed">
              {feed.loading && moments.length === 0 ? (
                <LoadingState text="载入朋友圈…" />
              ) : moments.length === 0 ? (
                <div class="empty">
                  <p>没有朋友圈动态</p>
                  {(author || monthFilter || jumpTargetId != null) && (
                    <button
                      type="button"
                      class="btn btn-secondary"
                      onClick={() => {
                        setAuthor(null);
                        setAuthorName(null);
                        setMonthFilter(null);
                        setJumpTargetId(null);
                      }}
                    >
                      显示全部
                    </button>
                  )}
                </div>
              ) : (
                moments.map((m, idx) => {
                  const prev = moments[idx - 1];
                  const yr = String(new Date(m.posted_ts * 1000).getFullYear());
                  const prevYr = prev ? String(new Date(prev.posted_ts * 1000).getFullYear()) : null;
                  const ym = fmtMonthKey(m.posted_ts);
                  const media = parseJsonSafe<WebMomentMediaItem[]>(m.media_json, []).filter(
                    (it) => it.blob_sha256 || it.thumb_sha256
                  );
                  const one = media.length === 1;
                  const likes = m.like_names || [];
                  const comments = m.comments_resolved || [];
                  const hasSoc = likes.length > 0 || comments.length > 0;
                  const hasLink = Boolean(m.link_title || m.link_url);

                  return (
                    <div key={m.id}>
                      {yr !== prevYr && <h2 class="yr">{yr}</h2>}
                      <article
                        class={`mo ${flashId === m.id ? 'fl' : ''}`}
                        data-ym={ym}
                        data-id={m.id}
                      >
                        <button
                          type="button"
                          class="bare"
                          style={{ alignSelf: 'start' }}
                          aria-label={`查看 ${m.author_name} 的资料`}
                          onClick={(e) =>
                            setProfilePop({
                              handle: m.author,
                              name: m.author_name,
                              avatar: m.author_avatar,
                              rect: e.currentTarget.getBoundingClientRect(),
                            })
                          }
                        >
                          <Avatar
                            id={m.author}
                            name={m.author_name}
                            sha256={m.author_avatar}
                            size={40}
                          />
                        </button>

                        <div style={{ minWidth: 0 }}>
                          <button
                            type="button"
                            class="bare nm"
                            onClick={(e) =>
                              setProfilePop({
                                handle: m.author,
                                name: m.author_name,
                                avatar: m.author_avatar,
                                rect: e.currentTarget.getBoundingClientRect(),
                              })
                            }
                          >
                            {m.author_name}
                          </button>

                          {m.text && <p class="tx">{m.text}</p>}

                          {media.length > 0 && (
                            <div class={`ph n${Math.min(4, media.length)}`}>
                              {media.map((it, j) => {
                                const sha = it.blob_sha256 || it.thumb_sha256!;
                                const isVid = it.kind === 'video';
                                return (
                                  <button
                                    key={`${sha}-${j}`}
                                    type="button"
                                    class="pic"
                                    data-thumb-sha={sha}
                                    aria-label={isVid ? '播放视频' : '查看图片'}
                                    style={
                                      one
                                        ? {
                                            width: '280px',
                                            maxWidth: '100%',
                                            aspectRatio: '1.33',
                                          }
                                        : undefined
                                    }
                                    onClick={(e) => openMomentMedia(m, media, j, e.currentTarget)}
                                  >
                                    <img
                                      src={blobUrl(it.thumb_sha256 || sha, { thumb: one ? 800 : 480 })}
                                      alt=""
                                      loading="lazy"
                                    />
                                    {isVid && (
                                      <span class="play-badge" aria-hidden="true">
                                        <Play size={18} fill="currentColor" stroke="none" />
                                      </span>
                                    )}
                                  </button>
                                );
                              })}
                            </div>
                          )}

                          {hasLink && (
                            <button
                              type="button"
                              class="lkc"
                              onClick={() => {
                                if (m.link_url) {
                                  window.open(m.link_url, '_blank', 'noopener,noreferrer');
                                }
                              }}
                            >
                              {media[0]?.thumb_sha256 || media[0]?.blob_sha256 ? (
                                <img
                                  src={blobUrl(media[0].thumb_sha256 || media[0].blob_sha256!, {
                                    thumb: 160,
                                  })}
                                  alt=""
                                />
                              ) : null}
                              <span class="t2">{m.link_title || m.link_url}</span>
                            </button>
                          )}

                          <p class="tm">
                            {m.location ? `${m.location} · ` : ''}
                            {fmtFullDateTime(m.posted_ts, { compactThisYear: true })}
                          </p>

                          {hasSoc && (
                            <div class="soc">
                              {likes.length > 0 && (
                                <p class="lk">
                                  <Heart size={14} aria-label="赞" />
                                  <span>{likes.join('，')}</span>
                                </p>
                              )}
                              {comments.map((c, ci) => (
                                <p key={ci}>
                                  <b>{c.name}</b>
                                  {c.reply_to_name ? (
                                    <>
                                      <span style={{ margin: '0 3px' }}>回复</span>
                                      <b>{c.reply_to_name}</b>
                                    </>
                                  ) : null}
                                  ：{c.content}
                                </p>
                              ))}
                            </div>
                          )}
                        </div>
                      </article>
                    </div>
                  );
                })
              )}

              {jumpTargetId == null && (
                <InfiniteScrollFooter
                  hasMore={feed.hasMore}
                  loading={feed.loadingMore}
                  error={Boolean(feed.moreError)}
                  cursor={feed.nextCursor}
                  onLoadMore={() => void feed.loadMore()}
                  endText={
                    moments.length > 0
                      ? `${fmtMonthLabel(fmtMonthKey(moments[moments.length - 1].posted_ts))}，最早的一条`
                      : ''
                  }
                />
              )}
              {jumpTargetId != null && (
                <div style={{ textAlign: 'center', padding: '16px 0' }}>
                  <button
                    type="button"
                    class="btn btn-secondary"
                    onClick={() => setJumpTargetId(null)}
                  >
                    返回完整时间线
                  </button>
                </div>
              )}
            </div>
          </div>

          <div class="fh">
            <div class="cap gl">
              <SegmentedControl
                items={[
                  { value: 'all', label: '全部' },
                  { value: 'me', label: '我发布的' },
                ]}
                value={isSelfFilter ? 'me' : 'all'}
                onChange={(v) => selectAuthor(v === 'me' ? 'self' : null, null)}
                ariaLabel="范围"
              />
            </div>

            {activeWhoLabel && (
              <div
                class="cap gl pop-in"
                style={{ fontSize: '14px', color: 'var(--ink)', paddingLeft: '16px' }}
              >
                只看 {activeWhoLabel}
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="显示全部"
                  onClick={() => selectAuthor(null, null)}
                >
                  <X size={15} aria-hidden="true" />
                </button>
              </div>
            )}

            {monthFilter && (
              <div
                class="cap gl pop-in"
                style={{ fontSize: '14px', color: 'var(--ink)', paddingLeft: '16px' }}
              >
                {fmtMonthLabel(monthFilter)}
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="清除月份筛选"
                  onClick={() => setMonthFilter(null)}
                >
                  <X size={15} aria-hidden="true" />
                </button>
              </div>
            )}
            <span class="grow" />
          </div>
        </main>

        <aside class={`side ${side ? '' : 'off'}`} aria-label="浏览与提醒">
          <div class="side-h row one">
            <div class="cap gl">
              <div class="segw">
                <SegmentedControl
                  items={[
                    { value: 'b', label: '浏览' },
                    { value: 'n', label: '赞与评论' },
                  ]}
                  value={stab}
                  onChange={setStab}
                  ariaLabel="面板"
                />
              </div>
            </div>
          </div>

          <div class="scr">
            {stab === 'b' ? (
              <>
                <div
                  class="yrs"
                  style={{
                    gridTemplateColumns: `repeat(${yearsGridCols(availableYears.length)}, 1fr)`,
                  }}
                >
                  {availableYears.map((y) => (
                    <button
                      key={y}
                      type="button"
                      class={`chip yr1 ${y === cy ? 'active' : ''}`}
                      onClick={() => setCy(y)}
                    >
                      {y}
                    </button>
                  ))}
                </div>

                <div style={{ padding: '0 8px' }}>
                  <MonthBars
                    months={yearMonths}
                    active={monthFilter || curMonth}
                    onPick={(ym) => {
                      setJumpTargetId(null);
                      setMonthFilter((prev) => (prev === ym ? null : ym));
                      setCurMonth(ym);
                      if (rootRef.current && rootRef.current.offsetWidth < 1180) {
                        setSide(false);
                      }
                      if (scrRef.current) scrRef.current.scrollTop = 0;
                    }}
                    unit="条"
                  />
                </div>

                <h3>发布人</h3>
                {publishers.map((p) => {
                  const on = author === p.handle;
                  return (
                    <button
                      key={p.handle}
                      type="button"
                      class="pr"
                      aria-pressed={on}
                      onClick={() =>
                        selectAuthor(on ? null : p.handle, on ? null : p.display_name)
                      }
                    >
                      <Avatar
                        id={p.handle}
                        name={p.display_name}
                        sha256={p.avatar_sha256}
                        size={36}
                      />
                      <span class="grow truncate" style={{ color: 'var(--ink)' }}>
                        {p.display_name}
                      </span>
                      <span class="mono meta">{p.count}</span>
                    </button>
                  );
                })}
              </>
            ) : (
              <>
                {!notisData ? (
                  <LoadingState text="载入提醒…" />
                ) : notisData.items.length === 0 ? (
                  <p class="empty">暂无赞与评论</p>
                ) : (
                  notisData.items.map((n, i) => {
                    const actorName = n.from_nick || n.from_user || '好友';
                    const isLike = n.notif_type === 1;
                    return (
                      <button
                        key={`${n.id}-${i}`}
                        type="button"
                        class="pr"
                        style={{ minHeight: '62px' }}
                        onClick={() => jumpToNotification(n)}
                      >
                        <Avatar
                          id={n.from_user || String(n.id)}
                          name={actorName}
                          sha256={n.from_avatar}
                          size={36}
                        />
                        <span class="grow" style={{ lineHeight: 1.45, minWidth: 0 }}>
                          <span class="truncate" style={{ display: 'block', color: 'var(--ink-3)' }}>
                            <b style={{ fontWeight: 500, color: 'var(--ink)' }}>{actorName}</b>{' '}
                            {isLike ? '赞了你' : n.content || '评论了你'}
                          </span>
                          <span class="micro">
                            {fmtFullDateTime(n.ts, { compactThisYear: true })}
                          </span>
                        </span>
                        {n.moment_thumb_sha256 && (
                          <img
                            src={blobUrl(n.moment_thumb_sha256, { thumb: 240 })}
                            alt=""
                            style={{
                              width: '40px',
                              height: '40px',
                              borderRadius: '4px',
                              objectFit: 'cover',
                              flex: 'none',
                            }}
                          />
                        )}
                      </button>
                    );
                  })
                )}
              </>
            )}
          </div>
        </aside>

        <button
          type="button"
          class={`icon-btn ptog gl ${side ? 'active' : ''}`}
          aria-pressed={side}
          aria-label="浏览与提醒"
          title="浏览与提醒"
          onClick={() => {
            setSide((v) => !v);
            setSideMoved(true);
          }}
        >
          <PanelRight size={20} strokeWidth={1.7} aria-hidden="true" />
        </button>
      </div>

      {profilePop && (
        <Popover
          anchorRect={profilePop.rect}
          onClose={() => setProfilePop(null)}
          placement="below"
          width={300}
          ariaLabel={profilePop.name || '资料'}
        >
          <div class="row" style={{ gap: '14px' }}>
            <Avatar
              id={profilePop.handle}
              name={profilePop.name}
              sha256={profilePop.avatar || popProfile?.avatar_sha256}
              size={60}
            />
            <div class="grow" style={{ minWidth: 0 }}>
              <b style={{ fontSize: '17px', fontWeight: 600, color: 'var(--ink)' }}>
                {popProfile?.remark || popProfile?.nickname || profilePop.name}
              </b>
              {popProfile?.region && <p class="meta">{popProfile.region}</p>}
            </div>
          </div>
          <div class="row" style={{ marginTop: '16px' }}>
            <button
              type="button"
              class="btn btn-primary press"
              style={{ flex: 1 }}
              onClick={() => selectAuthor(profilePop.handle, profilePop.name)}
            >
              只看 TA
            </button>
            {popProfile?.dm_room_id && (
              <button
                type="button"
                class="btn btn-secondary press"
                style={{ flex: 1 }}
                onClick={() => {
                  const dm = popProfile.dm_room_id!;
                  setProfilePop(null);
                  navigate(`/chat/${encodeURIComponent(dm)}`);
                }}
              >
                聊天记录
              </button>
            )}
          </div>
        </Popover>
      )}
    </div>
  );
}
