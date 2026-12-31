import { Fragment, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Button, Page, Popup, Surface, Tabs, at, type At } from '../glass/ui';
import { useFit } from '../hooks/useFit';
import { glide } from '../hooks/useGlide';
import {
  apiJson,
  blobUrl,
  fmtFullDateTime,
  fmtMonthKey,
  fmtMonthLabel,
  getLocalTzOffsetMins,
  monthToUnixRange,
  navigate,
  parseJsonSafe,
  qs,
  safeHttpUrl,
} from '../lib/api';
import { getPageState, getSavedScroll, savePageState, saveScroll } from '../lib/pageMemory';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  ArchiveStatusResponse,
  ContactProfile,
  LightboxMedia,
  MomentNotificationPage,
  MomentNotificationRow,
  MomentStatsResponse,
  WebMomentMediaItem,
  WebMomentRow,
} from '../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../components/Common';
import { MonthBars, buildYearMonths, yearsGridCols } from '../components/MonthBars';
import { Person, type PersonAction } from '../components/Person';
import { Skeleton } from '../components/Skeleton';
import { Status } from '../components/Status';

interface MomentMediaItem extends WebMomentMediaItem {
  width?: number | null;
  height?: number | null;
}

export interface MomentsPageProps {
  aroundId: string | null;
  authorParam: string | null;
  onOpenViewer: (media: LightboxMedia) => void;
  onRetryLink: () => void;
  isOffline: boolean;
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
  onOpenViewer,
  onRetryLink,
  isOffline,
}: MomentsPageProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const mem = !aroundId && !authorParam ? getPageState<MomentsMemState>('moments:state') : undefined;

  const nowYear = new Date().getFullYear();
  const nowMonth = `${nowYear}-${String(new Date().getMonth() + 1).padStart(2, '0')}`;
  const parsedAround = aroundId && Number.isFinite(Number(aroundId)) ? Number(aroundId) : null;

  const [side, setSide] = useState<boolean>(
    mem?.side ?? (typeof window !== 'undefined' ? window.innerWidth > 1180 : true)
  );
  const [sideMoved, setSideMoved] = useState(false);

  const { nar, pageRef } = useFit((isNar) => {
    setSide(!isNar);
  });

  const [author, setAuthor] = useState<string | null>(authorParam ?? mem?.author ?? null);
  const [authorName, setAuthorName] = useState<string | null>(mem?.authorName ?? null);
  const [jumpBeforeTs, setJumpBeforeTs] = useState<number | null>(null);
  const [stab, setStab] = useState<'b' | 'n'>(mem?.stab ?? 'b');
  const [cy, setCy] = useState<number>(mem?.cy ?? nowYear);
  const [curMonth, setCurMonth] = useState<string>(mem?.curMonth ?? nowMonth);
  const [flashId, setFlashId] = useState<number | null>(parsedAround);
  const [jumpTargetId, setJumpTargetId] = useState<number | null>(parsedAround);
  const [mediaDims, setMediaDims] = useState<Record<string, [number, number]>>({});
  const [profilePop, setProfilePop] = useState<{
    handle: string;
    name: string;
    avatar: string | null;
    at: At;
  } | null>(null);
  const [loadedProfile, setLoadedProfile] = useState<ContactProfile | null>(null);

  const tz = useMemo(() => getLocalTzOffsetMins(), []);
  const flashTimerRef = useRef<number | null>(null);
  const pendingJumpYmRef = useRef<string | null>(null);
  const programmaticScrollUntilRef = useRef<number>(0);

  const clearFlash = useCallback(() => {
    if (flashTimerRef.current !== null) {
      window.clearTimeout(flashTimerRef.current);
      flashTimerRef.current = null;
    }
    setFlashId(null);
  }, []);

  const triggerFlash = useCallback((id: number) => {
    if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    setFlashId(id);
    flashTimerRef.current = window.setTimeout(() => {
      flashTimerRef.current = null;
      setFlashId(null);
    }, 2400);
  }, []);

  useEffect(() => {
    return () => {
      if (flashTimerRef.current !== null) window.clearTimeout(flashTimerRef.current);
    };
  }, []);

  useEffect(() => {
    if (!aroundId && !authorParam && mem?.author) {
      navigate(`/moments${qs({ author: mem.author })}`, { replace: true });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const authorRef = useRef(author);
  authorRef.current = author;
  const prevAuthorParamRef = useRef<string | null>(authorParam);
  useEffect(() => {
    if (prevAuthorParamRef.current === authorParam) return;
    prevAuthorParamRef.current = authorParam;
    if (authorParam !== authorRef.current) {
      clearFlash();
      pendingJumpYmRef.current = null;
      setAuthor(authorParam);
      setAuthorName(null);
      setJumpBeforeTs(null);
      setJumpTargetId(null);
    }
  }, [authorParam, clearFlash]);

  const settledTargetRef = useRef<number | null>(null);
  useEffect(() => {
    if (parsedAround != null) {
      settledTargetRef.current = null;
      setJumpTargetId(parsedAround);
      triggerFlash(parsedAround);
    }
  }, [parsedAround, triggerFlash]);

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

  const { data: notisData, loading: notisLoading } = useQuery<MomentNotificationPage>(
    stab === 'n' ? '/api/moment-notifications?limit=60' : null,
    (signal) => apiJson<MomentNotificationPage>('/api/moment-notifications?limit=60', { signal }),
    { staleTimeMs: 60_000 }
  );

  const ctxUrl =
    jumpTargetId != null
      ? `/api/moments${qs({ around: jumpTargetId, author: author || undefined, limit: 21 })}`
      : null;
  const { data: ctxMoments, error: ctxError } = useQuery<WebMomentRow[]>(
    ctxUrl,
    (signal) => apiJson<WebMomentRow[]>(ctxUrl!, { signal }),
    { staleTimeMs: 15_000 }
  );

  const feedKey =
    jumpTargetId != null
      ? null
      : `/api/moments${qs({
          author: author || undefined,
          before_ts: jumpBeforeTs ?? undefined,
          limit: 25,
        })}`;

  const feed = useInfiniteQuery<WebMomentRow[], WebMomentRow, string>({
    key: feedKey,
    enabled: Boolean(feedKey),
    keepPreviousData: true,
    fetchPage: (cursor, signal) => {
      const [tsStr, idStr] = cursor ? cursor.split('|') : ['', ''];
      return apiJson<WebMomentRow[]>(
        `/api/moments${qs({
          author: author || undefined,
          before_ts: tsStr ? Number(tsStr) : (jumpBeforeTs ?? undefined),
          before_id: idStr ? Number(idStr) : undefined,
          limit: 25,
        })}`,
        { signal }
      );
    },
    getItems: (p) => p || [],
    getNextCursor: (p) => {
      if (p.length < 25) return null;
      const last = p[p.length - 1];
      return `${last.posted_ts}|${last.id}`;
    },
    getItemKey: (m) => m.id,
  });

  const moments = jumpTargetId != null && ctxMoments ? ctxMoments : feed.items;

  const scrollToMomentEl = useCallback((el: HTMLElement, smooth = false) => {
    const sc = scrRef.current;
    if (!sc) return;
    const prev = el.previousElementSibling as HTMLElement | null;
    const anchor = prev && prev.classList.contains('yr') ? prev : el;
    const offset = anchor === prev ? 78 : 74;
    if (smooth) {
      glide(sc, () => anchor, offset);
    } else {
      const nextTop =
        sc.scrollTop + anchor.getBoundingClientRect().top - sc.getBoundingClientRect().top - offset;
      sc.scrollTop = Math.max(0, nextTop);
    }
  }, []);

  useLayoutEffect(() => {
    if (jumpTargetId == null || !ctxMoments || !scrRef.current) return;
    if (settledTargetRef.current === jumpTargetId) return;
    const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${jumpTargetId}"]`);
    if (el) {
      settledTargetRef.current = jumpTargetId;
      programmaticScrollUntilRef.current = Date.now() + 260;
      scrollToMomentEl(el, false);
    }
  }, [jumpTargetId, ctxMoments, scrollToMomentEl]);

  useLayoutEffect(() => {
    const targetYm = pendingJumpYmRef.current;
    if (!targetYm || jumpTargetId != null || feed.loading || !scrRef.current) return;
    const target = feed.items.find((m) => fmtMonthKey(m.posted_ts) <= targetYm);
    if (target) {
      const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${target.id}"]`);
      if (el) {
        pendingJumpYmRef.current = null;
        programmaticScrollUntilRef.current = Date.now() + 260;
        scrollToMomentEl(el, false);
      }
    } else if (feed.items.length > 0) {
      pendingJumpYmRef.current = null;
      programmaticScrollUntilRef.current = Date.now() + 200;
      scrRef.current.scrollTop = 0;
    }
  }, [feed.items, feed.loading, jumpTargetId, scrollToMomentEl]);

  const restoredRef = useRef(false);
  useLayoutEffect(() => {
    if (restoredRef.current || jumpTargetId != null || !scrRef.current) return;
    restoredRef.current = true;
    const y = getSavedScroll('moments:feed');
    if (y > 0) scrRef.current.scrollTop = y;
  }, [jumpTargetId]);

  const availableYears = useMemo(() => {
    const ys = allStats?.years || [];
    return ys.length > 0 ? ys : [nowYear];
  }, [allStats?.years, nowYear]);

  const activeYearsSet = useMemo(() => {
    const ys = stats?.years ?? allStats?.years ?? [];
    return new Set(ys);
  }, [stats?.years, allStats?.years]);

  const latestActiveYm = useMemo(() => {
    const keys = Object.entries(stats?.months || {})
      .filter(([, count]) => count > 0)
      .map(([k]) => k)
      .sort();
    return keys.length > 0 ? keys[keys.length - 1] : null;
  }, [stats?.months]);

  useEffect(() => {
    if (availableYears.length > 0 && !availableYears.includes(cy)) {
      setCy(availableYears[availableYears.length - 1]);
    }
  }, [availableYears, cy]);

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

  const selectAuthor = useCallback(
    (handle: string | null, name: string | null) => {
      clearFlash();
      pendingJumpYmRef.current = null;
      setAuthor(handle);
      setAuthorName(name);
      setJumpBeforeTs(null);
      setJumpTargetId(null);
      setProfilePop(null);
      navigate(handle ? `/moments${qs({ author: handle })}` : '/moments', { replace: true });
      if (nar) setSide(false);
      if (scrRef.current) scrRef.current.scrollTop = 0;
    },
    [clearFlash, nar]
  );

  const handlePickMonth = useCallback(
    (targetYm: string) => {
      clearFlash();
      setCurMonth(targetYm);
      const y = Number(targetYm.slice(0, 4));
      if (availableYears.includes(y)) setCy(y);
      if (nar) setSide(false);
      if (aroundId) {
        navigate(author ? `/moments${qs({ author })}` : '/moments', { replace: true });
      }

      const targetBefore = monthToUnixRange(targetYm).before;
      const isCovered =
        jumpTargetId == null &&
        !feed.loading &&
        feed.items.length > 0 &&
        (jumpBeforeTs == null || (targetBefore != null && targetBefore <= jumpBeforeTs)) &&
        feed.items.some((m) => fmtMonthKey(m.posted_ts) <= targetYm);

      if (isCovered && scrRef.current) {
        const target = feed.items.find((m) => fmtMonthKey(m.posted_ts) <= targetYm);
        if (target) {
          const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${target.id}"]`);
          if (el) {
            pendingJumpYmRef.current = null;
            programmaticScrollUntilRef.current = Date.now() + 600;
            scrollToMomentEl(el, true);
            return;
          }
        }
      }

      setJumpTargetId(null);
      pendingJumpYmRef.current = targetYm;
      setJumpBeforeTs(latestActiveYm && targetYm >= latestActiveYm ? null : targetBefore);
    },
    [
      aroundId,
      author,
      availableYears,
      clearFlash,
      feed.items,
      feed.loading,
      jumpBeforeTs,
      jumpTargetId,
      latestActiveYm,
      nar,
      scrollToMomentEl,
    ]
  );

  const handleScroll = () => {
    const sc = scrRef.current;
    if (!sc) return;
    saveScroll('moments:feed', sc.scrollTop);
    if (Date.now() >= programmaticScrollUntilRef.current) {
      const top = sc.getBoundingClientRect().top;
      let cur = curMonth;
      for (const el of sc.querySelectorAll<HTMLElement>('[data-ym]')) {
        if (el.getBoundingClientRect().top - top <= 160) cur = el.dataset.ym || cur;
        else break;
      }
      if (cur !== curMonth) {
        setCurMonth(cur);
        const y = Number(cur.slice(0, 4));
        if (availableYears.includes(y)) setCy(y);
      }
    }
  };

  const openMomentMedia = (
    m: WebMomentRow,
    items: MomentMediaItem[],
    idx: number,
    el: HTMLElement
  ) => {
    const valid = items.filter((it) => it.blob_sha256 || it.thumb_sha256);
    const gallery: LightboxMedia[] = valid.map((it) => {
      const s = (it.blob_sha256 || it.thumb_sha256)!;
      const vid = it.kind === 'video';
      const dims = mediaDims[s];
      return {
        sha256: s,
        thumbSha256: it.thumb_sha256,
        kind: vid ? 'video' : 'image',
        coverOnly: vid && !it.blob_sha256,
        width: it.width ?? dims?.[0] ?? null,
        height: it.height ?? dims?.[1] ?? null,
        senderName: m.author_name,
        senderAvatar: m.author_avatar,
        sentTs: m.posted_ts,
      };
    });
    const picked = gallery[idx];
    if (!picked) return;
    const imgEl = el.querySelector('img') || el;
    const box = scrRef.current;
    onOpenViewer({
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

  const yearMonths = useMemo(() => buildYearMonths(cy, stats?.months || {}), [cy, stats?.months]);

  const publishers = useMemo(() => {
    const list = allStats?.authors || [];
    return list.filter((p) => !p.is_self && p.handle !== statusData?.self_wxid);
  }, [allStats?.authors, statusData?.self_wxid]);

  const jumpToNotification = (n: MomentNotificationRow) => {
    if (n.moment_id == null) return;
    const targetId = n.moment_id;
    pendingJumpYmRef.current = null;
    if (nar) setSide(false);

    if (jumpTargetId == null && !author && feed.items.some((m) => m.id === targetId) && scrRef.current) {
      const el = scrRef.current.querySelector<HTMLElement>(`[data-id="${targetId}"]`);
      if (el) {
        const ym = el.dataset.ym;
        if (ym) {
          programmaticScrollUntilRef.current = Date.now() + 600;
          setCurMonth(ym);
          const y = Number(ym.slice(0, 4));
          if (availableYears.includes(y)) setCy(y);
        }
        scrollToMomentEl(el, true);
        triggerFlash(targetId);
        return;
      }
    }

    if (author) {
      setAuthor(null);
      setAuthorName(null);
      navigate('/moments', { replace: true });
    }
    setJumpBeforeTs(null);
    settledTargetRef.current = null;
    setJumpTargetId(targetId);
    triggerFlash(targetId);
  };

  const personActions: PersonAction[] = useMemo(() => {
    if (!profilePop) return [];
    const acts: PersonAction[] = [
      {
        n: '只看 TA',
        main: true,
        go: () => selectAuthor(profilePop.handle, profilePop.name),
      },
    ];
    if (loadedProfile?.dm_room_id) {
      const dm = loadedProfile.dm_room_id;
      acts.push({
        n: '打开会话',
        go: () => {
          setProfilePop(null);
          navigate(`/chat/${encodeURIComponent(dm)}`);
        },
      });
    }
    return acts;
  }, [profilePop, loadedProfile?.dm_room_id, selectAuthor]);

  const hasMissError = Boolean(
    (feed.error || ctxError) && moments.length === 0
  );

  return (
    <Page ref={pageRef} className="solo">
      <div className={`stage${sideMoved ? ' mv' : ''}`}>
        <main className={`main hasp${side ? '' : ' off'}`} aria-label="朋友圈">
          {hasMissError ? (
            <Status kind="miss" onRetry={onRetryLink} />
          ) : (
            <div
              ref={scrRef}
              className="scr flow"
              tabIndex={0}
              aria-label="朋友圈"
              onScroll={handleScroll}
            >
              <div className="feed">
                {feed.loading && moments.length === 0 ? (
                  <Skeleton kind="feed" />
                ) : moments.length === 0 ? (
                  <div className="empty">
                    <p>没有朋友圈动态</p>
                    {(author || jumpBeforeTs != null || jumpTargetId != null) && (
                      <Button
                        size="md"
                        text="显示全部"
                        onPress={() => selectAuthor(null, null)}
                      />
                    )}
                  </div>
                ) : (
                  moments.map((m, idx) => {
                    const prev = moments[idx - 1];
                    const yr = String(new Date(m.posted_ts * 1000).getFullYear());
                    const prevYr = prev ? String(new Date(prev.posted_ts * 1000).getFullYear()) : null;
                    const ym = fmtMonthKey(m.posted_ts);
                    const media = parseJsonSafe<MomentMediaItem[]>(m.media_json, []).filter(
                      (it) => it.blob_sha256 || it.thumb_sha256
                    );
                    const hasLink = Boolean(m.link_title || m.link_url);
                    const isLinkCoverOnly =
                      hasLink && media.length === 1 && media[0].kind !== 'video';
                    const displayMedia = isLinkCoverOnly ? [] : media;
                    const one = displayMedia.length === 1;
                    const gridCls = `n${Math.min(4, displayMedia.length)}`;
                    const likes = m.like_names || [];
                    const comments = m.comments_resolved || [];
                    const hasSoc = likes.length > 0 || comments.length > 0;
                    const safeLink = safeHttpUrl(m.link_url);

                    const openProf = (e: { currentTarget: EventTarget & Element }) => {
                      setLoadedProfile(null);
                      setProfilePop({
                        handle: m.author,
                        name: m.author_name,
                        avatar: m.author_avatar,
                        at: at(e),
                      });
                    };

                    return (
                      <Fragment key={m.id}>
                        {yr !== prevYr && <h2 className="yr">{yr}</h2>}
                        <article
                          className={`mo${flashId === m.id ? ' fl' : ''}`}
                          data-ym={ym}
                          data-id={m.id}
                        >
                          <button
                            type="button"
                            className="bare"
                            aria-label={`查看${m.author_name}的资料`}
                            onClick={openProf}
                          >
                            <Avatar
                              id={m.author}
                              name={m.author_name}
                              sha256={m.author_avatar}
                              size={44}
                            />
                          </button>

                          <div className="grow">
                            <button type="button" className="bare nm" onClick={openProf}>
                              {m.author_name}
                            </button>

                            {m.text && <p className="tx">{m.text}</p>}

                            {displayMedia.length > 0 && (
                              <div className={`ph ${gridCls}`}>
                                {displayMedia.map((it, j) => {
                                  const sha = (it.blob_sha256 || it.thumb_sha256)!;
                                  const isVid = it.kind === 'video';
                                  const rawW = it.width || mediaDims[sha]?.[0];
                                  const rawH = it.height || mediaDims[sha]?.[1];
                                  const hasDims = Boolean(rawW && rawH && rawW > 0 && rawH > 0);
                                  const isPortrait = hasDims && rawH! > rawW!;
                                  return (
                                    <button
                                      key={`${sha}-${j}`}
                                      type="button"
                                      className="pic"
                                      data-thumb-sha={sha}
                                      aria-label={isVid ? '播放视频' : '查看图片'}
                                      style={
                                        one
                                          ? {
                                              width: isPortrait ? '210px' : '300px',
                                              maxWidth: '100%',
                                              aspectRatio: hasDims
                                                ? String(Math.max(0.5, Math.min(2.2, rawW! / rawH!)))
                                                : '1.333',
                                            }
                                          : undefined
                                      }
                                      onClick={(e) =>
                                        openMomentMedia(m, displayMedia, j, e.currentTarget)
                                      }
                                    >
                                      <img
                                        src={blobUrl(it.thumb_sha256 || sha, {
                                          thumb: one ? 800 : 480,
                                        })}
                                        alt=""
                                        loading="lazy"
                                        onLoad={
                                          one && !hasDims
                                            ? (e) => {
                                                const nw = e.currentTarget.naturalWidth;
                                                const nh = e.currentTarget.naturalHeight;
                                                if (nw > 0 && nh > 0) {
                                                  setMediaDims((prev) =>
                                                    prev[sha] ? prev : { ...prev, [sha]: [nw, nh] }
                                                  );
                                                }
                                              }
                                            : undefined
                                        }
                                      />
                                      {isVid && (
                                        <Surface dark className="play">
                                          <svg
                                            viewBox="0 0 24 24"
                                            width="26"
                                            height="26"
                                            aria-hidden="true"
                                          >
                                            <path
                                              fill="currentColor"
                                              stroke="currentColor"
                                              strokeWidth="1.6"
                                              strokeLinejoin="round"
                                              d="M9.200 6.800v10.400l8-5.200Z"
                                            />
                                          </svg>
                                        </Surface>
                                      )}
                                    </button>
                                  );
                                })}
                              </div>
                            )}

                            {hasLink && (
                              <button
                                type="button"
                                className="lkc"
                                onClick={() => {
                                  if (safeLink) {
                                    window.open(safeLink, '_blank', 'noopener,noreferrer');
                                  }
                                }}
                              >
                                <span className="t2">{m.link_title || m.link_url}</span>
                              </button>
                            )}

                            <p className="tm">
                              {m.location ? `${m.location} · ` : ''}
                              {fmtFullDateTime(m.posted_ts, { compactThisYear: true })}
                            </p>

                            {hasSoc && (
                              <div className="soc">
                                {likes.length > 0 && (
                                  <p className="lk">
                                    <svg
                                      className="i s"
                                      viewBox="0 0 24 24"
                                      role="img"
                                      aria-label="赞"
                                    >
                                      <path d="M12 20s-7.500-4.600-7.500-10A4.300 4.300 0 0 1 12 7.500 4.300 4.300 0 0 1 19.500 10c0 5.400-7.500 10-7.500 10Z" />
                                    </svg>
                                    <span>{likes.join('，')}</span>
                                  </p>
                                )}
                                {comments.map((c, ci) => (
                                  <p key={ci}>
                                    <b>{c.name}</b>
                                    {c.reply_to_name ? (
                                      <>
                                        回复<b>{c.reply_to_name}</b>
                                      </>
                                    ) : null}
                                    ：{c.content}
                                  </p>
                                ))}
                              </div>
                            )}
                          </div>
                        </article>
                      </Fragment>
                    );
                  })
                )}

                {jumpTargetId == null && (
                  <InfiniteSentinel
                    hasMore={feed.hasMore}
                    loading={feed.loadingMore}
                    error={Boolean(feed.moreError)}
                    offline={isOffline}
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
                  <p className="sys">
                    <button
                      type="button"
                      className="lnk"
                      onClick={() => {
                        clearFlash();
                        setJumpTargetId(null);
                        if (aroundId) {
                          navigate(author ? `/moments${qs({ author })}` : '/moments', {
                            replace: true,
                          });
                        }
                      }}
                    >
                      返回完整时间线
                    </button>
                  </p>
                )}
              </div>
            </div>
          )}

          <span className="fade" aria-hidden="true" />
          <div className="fh">
            <Tabs
              items={[
                { v: 'all', n: '全部' },
                { v: 'me', n: '我发布的' },
              ]}
              value={isSelfFilter ? 'me' : 'all'}
              onPick={(v) => selectAuthor(v === 'me' ? 'self' : null, null)}
              label="范围"
            />
            {activeWhoLabel && (
              <Button
                text={`只看${activeWhoLabel}`}
                after="close"
                label="显示全部"
                onPress={() => selectAuthor(null, null)}
              />
            )}
          </div>
        </main>

        <aside className={`side${side ? '' : ' off'}`} aria-label="浏览、赞与评论">
          <Surface glass={nar} panel className="side-in">
            <div className="side-h one">
              <Tabs
                items={[
                  { v: 'b', n: '浏览' },
                  { v: 'n', n: '赞与评论' },
                ]}
                value={stab}
                onPick={(v) => setStab(v as 'b' | 'n')}
                label="类型"
                inline
                fill
              />
            </div>

            <div className="scr" tabIndex={0} aria-label="面板内容">
              {stab === 'b' ? (
                <>
                  <div
                    className="yrs"
                    style={{
                      gridTemplateColumns: `repeat(${yearsGridCols(availableYears.length)}, 1fr)`,
                    }}
                  >
                    {availableYears.map((y) => (
                      <button
                        key={y}
                        type="button"
                        className={`${y === cy ? 'on' : ''}${activeYearsSet.has(y) ? '' : ' nil'}`.trim() || undefined}
                        aria-pressed={y === cy}
                        onClick={() => setCy(y)}
                      >
                        {y}
                      </button>
                    ))}
                  </div>

                  <div className="mb">
                    <MonthBars
                      months={yearMonths}
                      active={curMonth}
                      onPick={handlePickMonth}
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
                        className="pr"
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
                        <span className="grow truncate">{p.display_name}</span>
                        <span className="mono meta">{p.count}</span>
                      </button>
                    );
                  })}
                </>
              ) : notisLoading && !notisData ? (
                <Skeleton kind="people" />
              ) : !notisData || notisData.items.length === 0 ? (
                <p className="empty">暂无赞与评论</p>
              ) : (
                notisData.items.map((n, i) => {
                  const actorName = n.from_nick || n.from_user || '好友';
                  const isLike = n.notif_type === 1;
                  return (
                    <button
                      key={`${n.id}-${i}`}
                      type="button"
                      className="pr tall"
                      onClick={() => jumpToNotification(n)}
                    >
                      <Avatar
                        id={n.from_user || String(n.id)}
                        name={actorName}
                        sha256={n.from_avatar}
                        size={36}
                      />
                      <span className="grow">
                        <span className="truncate nt">
                          <b>{actorName}</b> {isLike ? '赞了你' : n.content || '评论了你'}
                        </span>
                        <span className="micro">
                          {fmtFullDateTime(n.ts, { compactThisYear: true })}
                        </span>
                      </span>
                      {n.moment_thumb_sha256 && (
                        <img
                          src={blobUrl(n.moment_thumb_sha256, { thumb: 240 })}
                          alt=""
                          className="thumb"
                        />
                      )}
                    </button>
                  );
                })
              )}
            </div>
          </Surface>
        </aside>

        <div className="tools">
          <Button
            icon="panel"
            label="浏览、赞与评论"
            pressed={side}
            onPress={() => {
              setSide((v) => !v);
              setSideMoved(true);
            }}
          />
        </div>
      </div>

      <Popup
        at={profilePop ? profilePop.at : null}
        width={326}
        label={profilePop?.name || '资料'}
        onClose={() => setProfilePop(null)}
      >
        {profilePop && (
          <Person
            handle={profilePop.handle}
            fallbackName={profilePop.name}
            fallbackAvatar={profilePop.avatar}
            onOpenRoom={(rid) => {
              setProfilePop(null);
              navigate(`/chat/${encodeURIComponent(rid)}`);
            }}
            actions={personActions}
            onProfileLoaded={setLoadedProfile}
          />
        )}
      </Popup>
    </Page>
  );
}
