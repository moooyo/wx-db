import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  ArrowUpRight,
  BookOpen,
  FileText,
  MessageSquare,
  Play,
  Search,
  X,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  extractUrlHost,
  fmtBytes,
  fmtMonthKey,
  fmtShortDate,
  isPlayableVideo,
  navigate,
  safeHttpUrl,
  stripLinkCardPrefix,
} from '../../lib/api';
import { useQuery } from '../../lib/query';
import type {
  AnchorRect,
  LightboxMedia,
  MediaSenderFilterValue,
  RoomMediaItem,
  RoomMediaPage,
  RoomMediaSendersPage,
  RoomMemberRow,
  RoomSummary,
} from '../../lib/ui-types';
import {
  Avatar,
  EmptyState,
  HighlightText,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  SheenCard,
  type SegmentedItem,
} from '../../components/Motion';
import { Drawer } from '../../components/Overlays';
import { MediaSenderFilter } from './MediaSenderFilter';

export type InfoTabValue = 'members' | 'image' | 'video' | 'file' | 'link';

export const INFO_TABSETS: Record<string, SegmentedItem<InfoTabValue>[]> = {
  group: [
    { value: 'members', label: '成员' },
    { value: 'image', label: '图片' },
    { value: 'video', label: '视频' },
    { value: 'file', label: '文件' },
  ],
  person: [
    { value: 'image', label: '图片' },
    { value: 'video', label: '视频' },
    { value: 'file', label: '文件' },
    { value: 'link', label: '链接' },
  ],
  biz: [
    { value: 'link', label: '文章' },
    { value: 'image', label: '图片' },
  ],
  service: [
    { value: 'file', label: '文件' },
    { value: 'image', label: '图片' },
    { value: 'video', label: '视频' },
  ],
};

const MEDIA_PAGE_SIZE = 36;

export interface RoomMediaDrawerProps {
  roomId: string;
  activeRoom: RoomSummary | null;
  activeKind: string;
  loadingRooms: boolean;
  infoOpen: boolean;
  infoDrawerOpen: boolean;
  infoTab: InfoTabValue;
  onChangeTab: (tab: InfoTabValue) => void;
  onCloseDrawer: () => void;
  onOpenRoomAt: (roomId: string, msgId: number) => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
}

export function RoomMediaDrawer({
  roomId,
  activeRoom,
  activeKind,
  loadingRooms,
  infoOpen,
  infoDrawerOpen,
  infoTab,
  onChangeTab,
  onCloseDrawer,
  onOpenRoomAt,
  onOpenProfile,
  onOpenLightbox,
}: RoomMediaDrawerProps) {
  const [isCompactViewport, setIsCompactViewport] = useState(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 1180px)').matches
      : false
  );

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const mq = window.matchMedia('(max-width: 1180px)');
    const onChange = (e: MediaQueryListEvent) => setIsCompactViewport(e.matches);
    setIsCompactViewport(mq.matches);
    mq.addEventListener('change', onChange);
    return () => mq.removeEventListener('change', onChange);
  }, []);

  const infoTabs = INFO_TABSETS[activeKind] || INFO_TABSETS.person;
  const showMobileDrawer = infoDrawerOpen;
  const showDesktopPane = !isCompactViewport && infoOpen && !infoDrawerOpen;
  const visible = showDesktopPane || showMobileDrawer;
  const roomMetaReady = !(loadingRooms && !activeRoom);
  const tabValid = infoTabs.some((t) => t.value === infoTab);

  const [memberQ, setMemberQ] = useState('');
  const [requestedSendersKey, setRequestedSendersKey] = useState<string | null>(null);
  const [mediaSender, setMediaSender] = useState<MediaSenderFilterValue>({
    mode: 'all',
    handle: null,
    name: null,
    avatar: null,
  });
  const [mediaPage, setMediaPage] = useState<RoomMediaPage & { key: string | null }>({
    key: null,
    total: null,
    items: [],
    next_cursor: null,
  });
  const [loadingMoreMedia, setLoadingMoreMedia] = useState(false);
  const [moreMediaError, setMoreMediaError] = useState(false);

  const infoBodyRef = useRef<HTMLDivElement>(null);
  const mediaReqSeqRef = useRef(0);
  const loadingMoreMediaRef = useRef(false);

  // Reset per-room state when switching rooms.
  useEffect(() => {
    setMemberQ('');
    setMediaSender({ mode: 'all', handle: null, name: null, avatar: null });
    setMediaPage({ key: null, total: null, items: [], next_cursor: null });
    setMoreMediaError(false);
    loadingMoreMediaRef.current = false;
    setLoadingMoreMedia(false);
  }, [roomId]);

  const mediaSenderParam =
    mediaSender.mode === 'self'
      ? 'self'
      : mediaSender.mode === 'other'
        ? 'other'
        : mediaSender.mode === 'handle' && mediaSender.handle
          ? mediaSender.handle
          : null;

  const membersKey =
    visible && roomMetaReady && tabValid && infoTab === 'members'
      ? `/api/rooms/${encodeURIComponent(roomId)}/members`
      : null;
  const membersQuery = useQuery<RoomMemberRow[]>(
    membersKey,
    (signal) => apiJson<RoomMemberRow[]>(membersKey!, { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: Boolean(membersKey) }
  );
  const members = membersQuery.data ?? [];

  const sendersKey =
    visible && roomMetaReady && tabValid && infoTab !== 'members'
      ? `/api/rooms/${encodeURIComponent(roomId)}/media/senders?kind=${infoTab}`
      : null;
  const loadSenders = sendersKey !== null && sendersKey === requestedSendersKey;
  useEffect(() => {
    setRequestedSendersKey(null);
  }, [sendersKey]);

  const sendersQuery = useQuery<RoomMediaSendersPage>(
    loadSenders ? sendersKey : null,
    (signal) => apiJson<RoomMediaSendersPage>(sendersKey!, { signal }),
    { staleTimeMs: 60_000 }
  );
  const mediaSenders = loadSenders ? (sendersQuery.data?.senders ?? []) : [];

  const firstMediaKey = useMemo(() => {
    if (!visible || !roomMetaReady || !tabValid || infoTab === 'members') return null;
    const p = new URLSearchParams({
      kind: infoTab,
      limit: String(MEDIA_PAGE_SIZE),
      count: '0',
    });
    if (mediaSenderParam) p.set('sender', mediaSenderParam);
    return `/api/rooms/${encodeURIComponent(roomId)}/media?${p.toString()}`;
  }, [visible, roomMetaReady, tabValid, infoTab, roomId, mediaSenderParam]);

  const firstMediaQuery = useQuery<{ key: string; page: RoomMediaPage }>(
    firstMediaKey,
    async (signal) => ({
      key: firstMediaKey!,
      page: await apiJson<RoomMediaPage>(firstMediaKey!, { signal }),
    }),
    { staleTimeMs: 30_000, enabled: Boolean(firstMediaKey) }
  );

  // Clear stale media items immediately when tab, sender filter, or room changes.
  useEffect(() => {
    mediaReqSeqRef.current += 1;
    loadingMoreMediaRef.current = false;
    setLoadingMoreMedia(false);
    setMoreMediaError(false);
    setMediaPage({ key: null, total: null, items: [], next_cursor: null });
    if (firstMediaKey && infoBodyRef.current) infoBodyRef.current.scrollTop = 0;
  }, [firstMediaKey]);

  useEffect(() => {
    const res = firstMediaQuery.data;
    if (!res || res.key !== firstMediaKey) return;
    mediaReqSeqRef.current += 1;
    loadingMoreMediaRef.current = false;
    setLoadingMoreMedia(false);
    setMoreMediaError(false);
    setMediaPage({
      key: res.key,
      total: typeof res.page.total === 'number' ? res.page.total : null,
      items: res.page.items || [],
      next_cursor: res.page.next_cursor || null,
    });
  }, [firstMediaQuery.data, firstMediaKey]);

  const activeMediaPage: RoomMediaPage =
    mediaPage.key === firstMediaKey
      ? mediaPage
      : { total: null, items: [], next_cursor: null };
  const mediaPending =
    firstMediaQuery.loading ||
    (Boolean(firstMediaKey) && mediaPage.key !== firstMediaKey && !firstMediaQuery.error);

  const loadMoreMedia = async () => {
    if (
      !roomId ||
      infoTab === 'members' ||
      !activeMediaPage.next_cursor ||
      mediaPending ||
      loadingMoreMediaRef.current
    ) {
      return;
    }
    const reqSeq = mediaReqSeqRef.current;
    loadingMoreMediaRef.current = true;
    setLoadingMoreMedia(true);
    setMoreMediaError(false);
    try {
      const p = new URLSearchParams({
        kind: infoTab,
        cursor: activeMediaPage.next_cursor,
        limit: String(MEDIA_PAGE_SIZE),
        count: '0',
      });
      if (mediaSenderParam) p.set('sender', mediaSenderParam);
      const more = await apiJson<RoomMediaPage>(
        `/api/rooms/${encodeURIComponent(roomId)}/media?${p.toString()}`
      );
      if (reqSeq !== mediaReqSeqRef.current) return;
      setMediaPage((prev) => {
        if (prev.key !== firstMediaKey) return prev;
        const keyOf = (x: RoomMediaItem) =>
          `${x.message_id}:${x.blob_sha256 || x.thumb_sha256 || x.filename || x.link_title || ''}`;
        const seen = new Set(prev.items.map(keyOf));
        const fresh = (more?.items || []).filter((x) => {
          const k = keyOf(x);
          if (seen.has(k)) return false;
          seen.add(k);
          return true;
        });
        return {
          key: prev.key,
          total: typeof more?.total === 'number' ? more.total : prev.total,
          items: [...prev.items, ...fresh],
          next_cursor: more?.next_cursor || null,
        };
      });
    } catch {
      if (reqSeq === mediaReqSeqRef.current) setMoreMediaError(true);
    } finally {
      if (reqSeq === mediaReqSeqRef.current) {
        loadingMoreMediaRef.current = false;
        setLoadingMoreMedia(false);
      }
    }
  };

  const filteredMembers = useMemo(() => {
    const q = memberQ.trim().toLowerCase();
    if (!q) return members;
    return members.filter(
      (m) =>
        String(m.display_name || '').toLowerCase().includes(q) ||
        String(m.room_nickname || '').toLowerCase().includes(q) ||
        String(m.member_id || '').toLowerCase().includes(q)
    );
  }, [members, memberQ]);

  const renderMemberSearchBar = () => (
    <div class="media-filter-bar">
      <div class="member-search-field">
        <Search size={13} class="subtle" style={{ flexShrink: 0 }} aria-hidden="true" />
        <input
          type="text"
          value={memberQ}
          placeholder="搜索群成员、群昵称…"
          aria-label="搜索群成员或群昵称"
          onInput={(e) => setMemberQ(e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === 'Escape' && memberQ) {
              e.stopPropagation();
              setMemberQ('');
            }
          }}
        />
        {memberQ ? (
          <button
            type="button"
            class="pc-clear"
            aria-label="清空成员搜索"
            onClick={() => setMemberQ('')}
          >
            <X size={12} aria-hidden="true" />
          </button>
        ) : (
          members.length > 0 && (
            <span class="member-search-cnt mono">{members.length.toLocaleString('en-US')}</span>
          )
        )}
      </div>
    </div>
  );

  const renderInfoBody = () => {
    if (infoTab === 'members') {
      if (membersQuery.loading && members.length === 0) return <LoadingState />;
      if (members.length === 0) return <EmptyState text="暂无成员信息" />;
      if (filteredMembers.length === 0) {
        return (
          <div class="media-empty-filtered">
            <EmptyState text="无匹配成员" />
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              onClick={() => setMemberQ('')}
            >
              清空搜索
            </button>
          </div>
        );
      }
      const qTrim = memberQ.trim();
      return (
        <div style={{ display: 'flex', flexDirection: 'column', gap: '4px' }}>
          {qTrim && (
            <div class="media-month-title" style={{ marginTop: '2px' }}>
              <span>匹配结果</span>
              <span class="media-total-count">
                {filteredMembers.length.toLocaleString('en-US')} /{' '}
                {members.length.toLocaleString('en-US')} 位
              </span>
            </div>
          )}
          {filteredMembers.map((m) => (
            <button
              key={m.member_id}
              type="button"
              class="room-item"
              style={{ padding: '7px 8px' }}
              onClick={(e) => onOpenProfile(m.member_id, e.currentTarget.getBoundingClientRect())}
            >
              <Avatar id={m.member_id} name={m.display_name} sha256={m.avatar_sha256} size={32} />
              <div style={{ flex: 1, minWidth: 0 }}>
                <div class="truncate" style={{ fontWeight: 500, fontSize: 'var(--fs-small)' }}>
                  <HighlightText text={m.display_name} query={qTrim} />
                </div>
                {m.room_nickname && m.room_nickname !== m.display_name && (
                  <div class="subtle truncate" style={{ fontSize: 'var(--fs-micro)' }}>
                    群昵称：
                    <HighlightText text={m.room_nickname} query={qTrim} />
                  </div>
                )}
              </div>
              {m.is_owner && <span class="chip jade">群主</span>}
            </button>
          ))}
        </div>
      );
    }

    if (mediaPending && activeMediaPage.items.length === 0) {
      return <LoadingState />;
    }

    if (!activeMediaPage.items.length) {
      if (mediaSender.mode !== 'all') {
        const who =
          mediaSender.mode === 'self'
            ? '我'
            : mediaSender.mode === 'other'
              ? activeRoom?.title || '对方'
              : mediaSender.name || mediaSender.handle || '该成员';
        const tabLabel = infoTabs.find((t) => t.value === infoTab)?.label || '内容';
        return (
          <div class="media-empty-filtered">
            <EmptyState text={`${who} 暂无${tabLabel}`} />
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              onClick={() =>
                setMediaSender({ mode: 'all', handle: null, name: null, avatar: null })
              }
            >
              显示全部
            </button>
          </div>
        );
      }
      if (firstMediaQuery.error) {
        return (
          <div class="media-empty-filtered">
            <EmptyState text="加载失败" />
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              onClick={() => void firstMediaQuery.refetch()}
            >
              重试
            </button>
          </div>
        );
      }
      return <EmptyState text="暂无" />;
    }

    const allSenderTotal = mediaSenders.reduce((sum, s) => sum + (s.count || 0), 0);
    const derivedSenderTotal =
      mediaSenders.length > 0
        ? mediaSender.mode === 'all'
          ? allSenderTotal
          : mediaSender.mode === 'self'
            ? mediaSenders.filter((s) => s.is_self).reduce((sum, s) => sum + (s.count || 0), 0)
            : mediaSender.mode === 'other'
              ? mediaSenders.filter((s) => !s.is_self).reduce((sum, s) => sum + (s.count || 0), 0)
              : mediaSenders
                  .filter((s) => s.handle === mediaSender.handle)
                  .reduce((sum, s) => sum + (s.count || 0), 0)
        : null;
    const effectiveTotal =
      typeof activeMediaPage.total === 'number'
        ? activeMediaPage.total
        : derivedSenderTotal != null
          ? derivedSenderTotal
          : !activeMediaPage.next_cursor
            ? activeMediaPage.items.length
            : null;
    const countLabel =
      effectiveTotal != null
        ? mediaSender.mode !== 'all' && allSenderTotal > 0
          ? `${effectiveTotal.toLocaleString('en-US')} / ${allSenderTotal.toLocaleString('en-US')} 项`
          : `共 ${effectiveTotal.toLocaleString('en-US')} 项`
        : '';

    const groups: Array<{ month: string; list: RoomMediaItem[] }> = [];
    let curM: string | null = null;
    activeMediaPage.items.forEach((it) => {
      const mk = fmtMonthKey(it.sent_ts);
      if (mk !== curM) {
        curM = mk;
        groups.push({ month: mk, list: [] });
      }
      groups[groups.length - 1].list.push(it);
    });

    return (
      <div>
        {groups.map((g, gIdx) => (
          <div key={g.month}>
            <div class="media-month-title">
              <span>{g.month}</span>
              {gIdx === 0 && countLabel && <span class="media-total-count">{countLabel}</span>}
            </div>
            {infoTab === 'image' || infoTab === 'video' ? (
              <div class="media-grid">
                {g.list.map((it, idx) => {
                  const sha = it.thumb_sha256 || it.blob_sha256;
                  const isVideoTab = infoTab === 'video';
                  const playable = isVideoTab && isPlayableVideo(it);
                  const openSha = isVideoTab
                    ? playable
                      ? it.blob_sha256
                      : sha
                    : it.blob_sha256 || sha;
                  const senderLabel = it.outgoing ? '我' : it.sender_name;
                  const titleText =
                    isVideoTab && !playable
                      ? `${senderLabel} · ${fmtShortDate(it.sent_ts)} · 仅封面（原视频未下载）`
                      : `${senderLabel} · ${fmtShortDate(it.sent_ts)}`;
                  return (
                    <SheenCard
                      key={`${it.message_id}-${sha || idx}`}
                      className="media-thumb"
                      title={titleText}
                      onClick={() =>
                        openSha &&
                        onOpenLightbox(
                          playable
                            ? {
                                sha256: openSha,
                                kind: 'video',
                                roomId,
                                messageId: it.message_id,
                              }
                            : {
                                sha256: openSha,
                                kind: 'image',
                                alt: isVideoTab ? '视频封面（原视频未下载）' : undefined,
                                notice: isVideoTab ? '仅封面 · 原视频未下载' : undefined,
                                roomId,
                                messageId: it.message_id,
                              }
                        )
                      }
                    >
                      {sha ? (
                        <img src={blobUrl(sha, { thumb: 240 })} alt="" loading="lazy" />
                      ) : (
                        <div class="subtle" style={{ fontSize: '11px', padding: '8px' }}>
                          缺失
                        </div>
                      )}
                      {isVideoTab &&
                        (playable ? (
                          <span
                            style={{
                              position: 'absolute',
                              right: '6px',
                              bottom: '6px',
                              width: '22px',
                              height: '22px',
                              borderRadius: '50%',
                              background: 'rgba(17,17,16,.7)',
                              color: '#fff',
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'center',
                            }}
                          >
                            <Play size={11} aria-hidden="true" />
                          </span>
                        ) : (
                          <span class="media-thumb-badge">仅封面</span>
                        ))}
                    </SheenCard>
                  );
                })}
              </div>
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: '6px' }}>
                {g.list.map((it, idx) => {
                  const key = `${it.message_id}-${it.filename || it.link_title || idx}`;
                  const isArticleLink = infoTab === 'link' && Boolean(it.article_id);
                  const safeLinkUrl =
                    infoTab === 'link' && !it.article_id ? safeHttpUrl(it.link_url) : null;
                  const isExternalLink = Boolean(safeLinkUrl);
                  const rawTitle = it.filename || stripLinkCardPrefix(it.link_title) || '链接';
                  const displayTitle =
                    infoTab === 'link' && !it.filename && rawTitle.includes(' — ')
                      ? rawTitle.slice(0, rawTitle.indexOf(' — ')).trim() || rawTitle
                      : rawTitle;
                  const linkHint = isExternalLink
                    ? it.link_source || extractUrlHost(safeLinkUrl)
                    : infoTab === 'link'
                      ? it.link_source || ''
                      : '';
                  const inner = (
                    <>
                      {infoTab === 'link' ? (
                        <BookOpen size={16} style={{ flex: '0 0 auto' }} aria-hidden="true" />
                      ) : (
                        <FileText size={16} style={{ flex: '0 0 auto' }} aria-hidden="true" />
                      )}
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div
                          class="truncate"
                          style={{ fontSize: 'var(--fs-small)', fontWeight: 500, color: 'var(--ink)' }}
                        >
                          {displayTitle}
                        </div>
                        <div class="mono subtle truncate" style={{ fontSize: 'var(--fs-micro)' }}>
                          {it.size_bytes != null ? `${fmtBytes(it.size_bytes)} · ` : ''}
                          {linkHint ? `${linkHint} · ` : ''}
                          {it.outgoing ? '我' : it.sender_name}
                        </div>
                      </div>
                      {isExternalLink && (
                        <ArrowUpRight
                          size={14}
                          class="subtle"
                          style={{ flex: '0 0 auto' }}
                          aria-hidden="true"
                        />
                      )}
                    </>
                  );
                  if (isExternalLink || isArticleLink) {
                    return (
                      <div key={key} class="info-link-row">
                        {safeLinkUrl ? (
                          <a
                            href={safeLinkUrl}
                            target="_blank"
                            rel="noopener noreferrer"
                            title={safeLinkUrl}
                            class="info-link-main"
                          >
                            {inner}
                          </a>
                        ) : (
                          <button
                            type="button"
                            class="info-link-main"
                            onClick={() => navigate(`/articles/${it.article_id}`)}
                          >
                            {inner}
                          </button>
                        )}
                        <button
                          type="button"
                          class="info-link-locate"
                          title="定位到原消息"
                          aria-label="定位到原消息"
                          onClick={() => onOpenRoomAt(roomId, it.message_id)}
                        >
                          <MessageSquare size={14} aria-hidden="true" />
                        </button>
                      </div>
                    );
                  }
                  return (
                    <button
                      key={key}
                      type="button"
                      class="room-item"
                      style={{
                        padding: '8px 10px',
                        background: 'var(--card)',
                        boxShadow: 'var(--ring-soft)',
                      }}
                      onClick={() => onOpenRoomAt(roomId, it.message_id)}
                    >
                      {inner}
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        ))}

        <InfiniteScrollFooter
          compact
          hasMore={Boolean(activeMediaPage.next_cursor) && !mediaPending}
          loading={loadingMoreMedia}
          error={moreMediaError}
          cursor={activeMediaPage.next_cursor}
          onLoadMore={() => void loadMoreMedia()}
          endText={
            activeMediaPage.items.length > 0
              ? `已加载全部 ${(effectiveTotal ?? activeMediaPage.items.length).toLocaleString('en-US')} 项`
              : ''
          }
        />
      </div>
    );
  };

  const topBar = (
    <>
      <SegmentedControl
        ariaLabel="会话信息"
        value={infoTab}
        onChange={onChangeTab}
        items={infoTabs}
      />
      {infoTab === 'members' ? (
        renderMemberSearchBar()
      ) : (
        <MediaSenderFilter
          key={sendersKey ?? `${roomId}:${infoTab}`}
          roomKind={activeKind}
          roomTitle={activeRoom?.title}
          value={mediaSender}
          onChange={setMediaSender}
          onOpen={() => setRequestedSendersKey(sendersKey)}
          senders={mediaSenders}
          loading={!loadSenders || (!sendersQuery.data && !sendersQuery.error)}
          onRetry={sendersQuery.error ? () => void sendersQuery.refetch() : undefined}
        />
      )}
    </>
  );

  return (
    <>
      {showDesktopPane && (
        <aside class="info-pane desktop-pane">
          <div class="info-pane-top">{topBar}</div>
          <div ref={infoBodyRef} class="info-pane-body">
            {renderInfoBody()}
          </div>
        </aside>
      )}

      {showMobileDrawer && (
        <Drawer title={activeRoom?.title || '会话信息'} width={340} onClose={onCloseDrawer}>
          <div class="info-drawer-top">{topBar}</div>
          {renderInfoBody()}
        </Drawer>
      )}
    </>
  );
}
