import { useEffect, useMemo, useRef, useState, type CSSProperties, type RefObject } from 'react';
import { Surface, Tabs, type At, type Item } from '../../glass/ui';
import {
  apiJson,
  blobUrl,
  fmtBytes,
  fmtDate,
  fmtDuration,
  fmtMonthKey,
  fmtMonthLabel,
  isPlayableVideo,
  navigate,
  qs,
  stripLinkCardPrefix,
} from '../../lib/api';
import { useQuery } from '../../lib/query';
import { useInfiniteQuery } from '../../lib/useInfiniteQuery';
import type {
  AnchorRect,
  LightboxMedia,
  RoomMediaItem,
  RoomMediaPage,
  RoomMediaSendersPage,
  RoomMemberRow,
  RoomSummary,
} from '../../lib/ui-types';
import { Avatar, InfiniteSentinel } from '../../components/Common';
import { Skeleton } from '../../components/Skeleton';
import { Status } from '../../components/Status';

export type DrawerTab = 'members' | 'image' | 'video' | 'file' | 'link';

interface ScopedSendersPage {
  roomId: string;
  page: RoomMediaSendersPage;
}

export interface RoomMediaDrawerProps {
  room: RoomSummary;
  open: boolean;
  nar: boolean;
  isOffline: boolean;
  scrollRef?: RefObject<HTMLDivElement | null>;
  onRetryLink?: () => void;
  onOpenViewer: (media: LightboxMedia) => void;
  onOpenProfile: (
    handle: string,
    anchor: At,
    fallbackName?: string,
    knownMember?: boolean
  ) => void;
  onJumpToMessage: (msgId: number) => void;
}

const EMPTY_LABELS: Record<DrawerTab, string> = {
  members: '暂无成员',
  image: '暂无图片',
  video: '暂无视频',
  file: '暂无文件',
  link: '暂无链接',
};

export function RoomMediaDrawer({
  room,
  open,
  nar,
  isOffline,
  scrollRef,
  onRetryLink,
  onOpenViewer,
  onOpenProfile,
  onJumpToMessage,
}: RoomMediaDrawerProps) {
  const isGroup = room.kind === 'group';
  const [tab, setTab] = useState<DrawerTab>(
    isGroup ? 'members' : room.kind === 'biz' ? 'link' : 'image'
  );
  const [senderHandle, setSenderHandle] = useState<string | null>(null);
  const userPickedRoomRef = useRef<string | null>(null);

  const imgQ = useQuery<ScopedSendersPage>(
    `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=image`,
    async (signal) => ({
      roomId: room.room_id,
      page: await apiJson<RoomMediaSendersPage>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=image`,
        { signal }
      ),
    }),
    { staleTimeMs: 60_000 }
  );
  const vidQ = useQuery<ScopedSendersPage>(
    `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=video`,
    async (signal) => ({
      roomId: room.room_id,
      page: await apiJson<RoomMediaSendersPage>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=video`,
        { signal }
      ),
    }),
    { staleTimeMs: 60_000 }
  );
  const fileQ = useQuery<ScopedSendersPage>(
    `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=file`,
    async (signal) => ({
      roomId: room.room_id,
      page: await apiJson<RoomMediaSendersPage>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=file`,
        { signal }
      ),
    }),
    { staleTimeMs: 60_000 }
  );
  const linkQ = useQuery<ScopedSendersPage>(
    `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=link`,
    async (signal) => ({
      roomId: room.room_id,
      page: await apiJson<RoomMediaSendersPage>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/media/senders?kind=link`,
        { signal }
      ),
    }),
    { staleTimeMs: 60_000 }
  );

  const imgSenders = imgQ.data?.roomId === room.room_id ? imgQ.data.page : undefined;
  const vidSenders = vidQ.data?.roomId === room.room_id ? vidQ.data.page : undefined;
  const fileSenders = fileQ.data?.roomId === room.room_id ? fileQ.data.page : undefined;
  const linkSenders = linkQ.data?.roomId === room.room_id ? linkQ.data.page : undefined;

  const sendersSettled =
    (imgSenders !== undefined || (!imgQ.isFetching && Boolean(imgQ.error))) &&
    (vidSenders !== undefined || (!vidQ.isFetching && Boolean(vidQ.error))) &&
    (fileSenders !== undefined || (!fileQ.isFetching && Boolean(fileQ.error))) &&
    (linkSenders !== undefined || (!linkQ.isFetching && Boolean(linkQ.error)));

  useEffect(() => {
    setSenderHandle(null);
    if (userPickedRoomRef.current !== room.room_id) {
      userPickedRoomRef.current = null;
      setTab(isGroup ? 'members' : room.kind === 'biz' ? 'link' : 'image');
    }
  }, [room.room_id, room.kind, isGroup]);

  // For non-group rooms, auto-open the first tab that has content (spec/01-chat.md)
  useEffect(() => {
    if (isGroup || userPickedRoomRef.current === room.room_id || !sendersSettled) return;
    const order: Array<[DrawerTab, number]> = [
      ['image', imgSenders?.total ?? 0],
      ['video', vidSenders?.total ?? 0],
      ['file', fileSenders?.total ?? 0],
      ['link', linkSenders?.total ?? 0],
    ];
    const first = order.find(([, c]) => c > 0);
    setTab(first ? first[0] : 'image');
  }, [
    isGroup,
    room.room_id,
    sendersSettled,
    imgSenders?.total,
    vidSenders?.total,
    fileSenders?.total,
    linkSenders?.total,
  ]);

  const effectiveTab: DrawerTab = !isGroup && tab === 'members' ? 'image' : tab;

  const {
    data: members,
    loading: membersLoading,
    error: membersError,
    refetch: refetchMembers,
  } = useQuery<RoomMemberRow[]>(
    effectiveTab === 'members' && isGroup
      ? `/api/rooms/${encodeURIComponent(room.room_id)}/members`
      : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(`/api/rooms/${encodeURIComponent(room.room_id)}/members`, {
        signal,
      }),
    { staleTimeMs: 60_000 }
  );

  const mediaQueryKey =
    effectiveTab !== 'members'
      ? `/api/rooms/${encodeURIComponent(room.room_id)}/media${qs({
          kind: effectiveTab,
          sender: senderHandle ?? undefined,
          limit: 60,
          count: 0,
        })}`
      : null;

  const {
    items: mediaItems,
    loading: mediaLoading,
    error: mediaError,
    loadingMore: mediaLoadingMore,
    hasMore: mediaHasMore,
    nextCursor: mediaCursor,
    moreError: mediaMoreError,
    loadMore: loadMoreMedia,
    refetch: refetchMedia,
  } = useInfiniteQuery<RoomMediaPage, RoomMediaItem, string>({
    key: mediaQueryKey,
    enabled: Boolean(mediaQueryKey),
    fetchPage: (cursor, signal) =>
      apiJson<RoomMediaPage>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/media${qs({
          kind: effectiveTab,
          sender: senderHandle ?? undefined,
          cursor: cursor ?? undefined,
          limit: 60,
          count: 0,
        })}`,
        { signal }
      ),
    getItems: (p) => p.items || [],
    getNextCursor: (p) => p.next_cursor,
    getItemKey: (it) =>
      `${it.message_id}:${it.blob_sha256 || it.thumb_sha256 || it.link_url || it.filename || ''}`,
  });

  const activeSendersPage =
    effectiveTab === 'image'
      ? imgSenders
      : effectiveTab === 'video'
        ? vidSenders
        : effectiveTab === 'file'
          ? fileSenders
          : effectiveTab === 'link'
            ? linkSenders
            : undefined;

  const senderStrip =
    effectiveTab !== 'members' &&
    room.kind !== 'biz' &&
    activeSendersPage &&
    activeSendersPage.senders.length > 1
      ? activeSendersPage.senders
      : null;

  const tabItems: Item[] = useMemo(() => {
    const base: Item[] = [
      { v: 'image', n: '图片', dim: imgSenders != null && imgSenders.total === 0 },
      { v: 'video', n: '视频', dim: vidSenders != null && vidSenders.total === 0 },
      { v: 'file', n: '文件', dim: fileSenders != null && fileSenders.total === 0 },
      { v: 'link', n: '链接', dim: linkSenders != null && linkSenders.total === 0 },
    ];
    return isGroup ? [{ v: 'members', n: '成员' }, ...base] : base;
  }, [isGroup, imgSenders, vidSenders, fileSenders, linkSenders]);

  const monthlyGroups = useMemo(() => {
    if (effectiveTab !== 'image' && effectiveTab !== 'video') return [];
    const map = new Map<string, RoomMediaItem[]>();
    for (const it of mediaItems) {
      const ym = fmtMonthKey(it.sent_ts);
      const list = map.get(ym);
      if (list) list.push(it);
      else map.set(ym, [it]);
    }
    return Array.from(map.entries()).map(([ym, list]) => ({
      ym,
      label: fmtMonthLabel(ym),
      items: list,
    }));
  }, [effectiveTab, mediaItems]);

  const openMediaItem = (item: RoomMediaItem, rect: AnchorRect) => {
    const isVid = effectiveTab === 'video';
    const playable = isVid ? isPlayableVideo(item) : false;
    const sha = isVid
      ? playable
        ? item.blob_sha256
        : item.thumb_sha256 || item.blob_sha256
      : item.blob_sha256 || item.thumb_sha256;
    if (!sha) return;
    onOpenViewer({
      sha256: sha,
      thumbSha256: item.thumb_sha256,
      liveVideoSha256: isVid ? null : item.live_video_sha256,
      kind: isVid ? 'video' : 'image',
      coverOnly: isVid && !playable,
      notice: isVid && !playable ? '视频未保存，只有封面' : undefined,
      durationMs: item.duration_ms,
      roomId: room.room_id,
      messageId: item.message_id,
      senderName: item.sender_name,
      senderAvatar: item.sender_avatar,
      sentTs: item.sent_ts,
      width: item.width,
      height: item.height,
      originRect: rect,
    });
  };

  return (
    <aside
      className={`side${open ? '' : ' off'}`}
      aria-label={isGroup ? '成员与文件' : '图片与文件'}
    >
      <Surface glass={nar} panel className="side-in">
        <div className="side-h">
          <Tabs
            items={tabItems}
            value={effectiveTab}
            onPick={(v) => {
              userPickedRoomRef.current = room.room_id;
              setTab(v as DrawerTab);
              setSenderHandle(null);
            }}
            label="类型"
            inline
            fill
          />
        </div>

        {senderStrip && (
          <div
            className={`strip${senderHandle ? ' sel' : ''}`}
            role="group"
            aria-label="按发送人筛选"
          >
            {senderStrip.map((s) => {
              const keyVal = s.is_self ? 'self' : s.handle;
              const isOn = senderHandle === keyVal;
              const label = `${s.display_name} ${s.count}`;
              return (
                <button
                  key={keyVal}
                  type="button"
                  className={isOn ? 'on' : undefined}
                  aria-pressed={isOn}
                  aria-label={label}
                  title={label}
                  onClick={() => setSenderHandle(isOn ? null : keyVal)}
                >
                  <Avatar
                    id={s.handle}
                    name={s.display_name}
                    sha256={s.avatar_sha256}
                    size={36}
                  />
                </button>
              );
            })}
          </div>
        )}

        <div ref={scrollRef} className="scr" tabIndex={0} aria-label="资料列表">
          {effectiveTab === 'members' ? (
            membersLoading && !members?.length ? (
              <Skeleton kind="people" />
            ) : membersError && !members?.length ? (
              <div
                style={
                  {
                    position: 'relative',
                    minHeight: 260,
                    height: '100%',
                    '--l': '0px',
                    '--b': '0px',
                  } as CSSProperties
                }
              >
                <Status
                  kind="miss"
                  onRetry={() => {
                    onRetryLink?.();
                    void refetchMembers();
                  }}
                />
              </div>
            ) : !members?.length ? (
              <p className="empty">{EMPTY_LABELS.members}</p>
            ) : (
              members.map((m) => (
                <button
                  key={m.member_id}
                  type="button"
                  className="pr"
                  onClick={(e) => {
                    const r = e.currentTarget.getBoundingClientRect();
                    onOpenProfile(
                      m.member_id,
                      { x: r.left, y: r.top, w: r.width, h: r.height },
                      m.display_name,
                      true
                    );
                  }}
                >
                  <Avatar
                    id={m.member_id}
                    name={m.display_name}
                    sha256={m.avatar_sha256}
                    size={36}
                  />
                  <span className="grow">
                    <span className="truncate">{m.display_name}</span>
                    {m.room_nickname && m.room_nickname !== m.display_name && (
                      <span className="micro truncate">{m.room_nickname}</span>
                    )}
                  </span>
                  {m.is_owner && <span className="chip">群主</span>}
                </button>
              ))
            )
          ) : mediaLoading && mediaItems.length === 0 ? (
            <Skeleton kind="people" />
          ) : mediaError && mediaItems.length === 0 ? (
            <div
              style={
                {
                  position: 'relative',
                  minHeight: 260,
                  height: '100%',
                  '--l': '0px',
                  '--b': '0px',
                } as CSSProperties
              }
            >
              <Status
                kind="miss"
                onRetry={() => {
                  onRetryLink?.();
                  void refetchMedia();
                  if (effectiveTab === 'image') void imgQ.refetch();
                  else if (effectiveTab === 'video') void vidQ.refetch();
                  else if (effectiveTab === 'file') void fileQ.refetch();
                  else if (effectiveTab === 'link') void linkQ.refetch();
                }}
              />
            </div>
          ) : mediaItems.length === 0 ? (
            <p className="empty">{EMPTY_LABELS[effectiveTab]}</p>
          ) : effectiveTab === 'image' || effectiveTab === 'video' ? (
            <>
              {monthlyGroups.map((g) => (
                <div key={g.ym}>
                  <p className="mt">
                    <span>{g.label}</span>
                    <span>{g.items.length}</span>
                  </p>
                  <div className="media-grid">
                    {g.items.map((it) => {
                      const thumbSha = it.thumb_sha256 || it.blob_sha256;
                      const isVid = effectiveTab === 'video';
                      const playable = isVid && isPlayableVideo(it);
                      const openSha = isVid
                        ? playable
                          ? it.blob_sha256
                          : it.thumb_sha256 || it.blob_sha256
                        : it.blob_sha256 || it.thumb_sha256;
                      const badge = isVid
                        ? playable
                          ? it.duration_ms
                            ? fmtDuration(it.duration_ms)
                            : null
                          : '仅封面'
                        : it.live_video_sha256
                          ? '实况'
                          : null;
                      return (
                        <button
                          key={`${it.message_id}:${thumbSha}`}
                          type="button"
                          className="media-thumb"
                          data-thumb-mid={it.message_id}
                          data-thumb-sha={openSha || ''}
                          aria-label={fmtDate(it.sent_ts)}
                          onClick={(e) =>
                            openMediaItem(it, e.currentTarget.getBoundingClientRect())
                          }
                        >
                          {thumbSha && (
                            <img
                              src={blobUrl(thumbSha, { thumb: 240 })}
                              alt=""
                              loading="lazy"
                            />
                          )}
                          {badge && <span className="media-thumb-badge">{badge}</span>}
                        </button>
                      );
                    })}
                  </div>
                </div>
              ))}
              <InfiniteSentinel
                hasMore={mediaHasMore}
                loading={mediaLoadingMore}
                error={Boolean(mediaMoreError)}
                offline={isOffline}
                cursor={mediaCursor}
                onLoadMore={() => void loadMoreMedia()}
              />
            </>
          ) : (
            <>
              {mediaItems.map((it) => {
                const title =
                  (effectiveTab === 'link'
                    ? stripLinkCardPrefix(it.link_title) || it.link_url || it.filename
                    : it.filename || stripLinkCardPrefix(it.link_title) || it.link_url) ||
                  '未命名';
                const ext =
                  effectiveTab === 'file'
                    ? title.includes('.')
                      ? (title.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
                      : 'FILE'
                    : 'LINK';
                const subParts = [
                  room.kind === 'biz' ? '' : it.sender_name,
                  fmtDate(it.sent_ts),
                  it.size_bytes != null ? fmtBytes(it.size_bytes) : '',
                ].filter(Boolean);
                return (
                  <button
                    key={`${it.message_id}:${title}`}
                    type="button"
                    className="pr tall"
                    title={it.article_id ? '阅读' : '定位到这条消息'}
                    onClick={() => {
                      if (it.article_id) navigate(`/articles/${it.article_id}`);
                      else onJumpToMessage(it.message_id);
                    }}
                  >
                    {effectiveTab === 'link' && it.thumb_sha256 ? (
                      <img
                        src={blobUrl(it.thumb_sha256, { thumb: 240 })}
                        alt=""
                        loading="lazy"
                        className="thumb"
                      />
                    ) : (
                      <span className="rm-file-badge">{ext}</span>
                    )}
                    <span className="grow">
                      <span className="t2">{title}</span>
                      <span className="micro truncate">{subParts.join(' ')}</span>
                    </span>
                  </button>
                );
              })}
              <InfiniteSentinel
                hasMore={mediaHasMore}
                loading={mediaLoadingMore}
                error={Boolean(mediaMoreError)}
                offline={isOffline}
                cursor={mediaCursor}
                onLoadMore={() => void loadMoreMedia()}
              />
            </>
          )}
        </div>
      </Surface>
    </aside>
  );
}
