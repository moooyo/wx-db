import type { RefObject } from 'preact';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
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
import {
  Avatar,
  InfiniteScrollFooter,
  LoadingState,
  SegmentedControl,
  type SegmentedItem,
} from '../../components/Motion';

export type DrawerTab = 'members' | 'image' | 'video' | 'file' | 'link';

interface ScopedSendersPage {
  roomId: string;
  page: RoomMediaSendersPage;
}

export interface RoomMediaDrawerProps {
  room: RoomSummary;
  open: boolean;
  scrollRef?: RefObject<HTMLDivElement>;
  onOpenLightbox: (media: LightboxMedia) => void;
  onOpenProfile: (handle: string, rect: AnchorRect) => void;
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
  scrollRef,
  onOpenLightbox,
  onOpenProfile,
  onJumpToMessage,
}: RoomMediaDrawerProps) {
  const isSolo = room.kind === 'biz' || room.kind === 'service';
  const [tab, setTab] = useState<DrawerTab>(
    isSolo ? (room.kind === 'biz' ? 'link' : 'file') : 'members'
  );
  const [senderHandle, setSenderHandle] = useState<string | null>(null);
  const userPickedRoomRef = useRef<string | null>(null);

  // Fetch sender aggregates for all 4 media tabs scoped by room_id to prevent stale cross-room data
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

  const hasAnyCurrent =
    imgSenders !== undefined ||
    vidSenders !== undefined ||
    fileSenders !== undefined ||
    linkSenders !== undefined;
  const sendersSettled =
    hasAnyCurrent &&
    (imgSenders !== undefined || (!imgQ.isFetching && Boolean(imgQ.error))) &&
    (vidSenders !== undefined || (!vidQ.isFetching && Boolean(vidQ.error))) &&
    (fileSenders !== undefined || (!fileQ.isFetching && Boolean(fileQ.error))) &&
    (linkSenders !== undefined || (!linkQ.isFetching && Boolean(linkQ.error)));

  // Reset tab & sender filter when switching rooms (clears manual pick for previous room)
  useEffect(() => {
    setSenderHandle(null);
    if (userPickedRoomRef.current !== room.room_id) {
      userPickedRoomRef.current = null;
      if (isSolo) {
        setTab(room.kind === 'biz' ? 'link' : 'file');
      } else {
        setTab('members');
      }
    }
  }, [room.room_id, room.kind, isSolo]);

  // Auto-select the best non-empty default tab for biz & service rooms once current-room counts arrive
  useEffect(() => {
    if (!isSolo) return;
    if (userPickedRoomRef.current === room.room_id) return;
    if (!sendersSettled) return;

    const order: Array<[DrawerTab, number]> = [
      ['image', imgSenders?.total ?? 0],
      ['video', vidSenders?.total ?? 0],
      ['file', fileSenders?.total ?? 0],
      ['link', linkSenders?.total ?? 0],
    ];
    if (room.kind === 'biz') {
      if ((linkSenders?.total ?? 0) > 0) {
        setTab('link');
      } else {
        const first = order.find(([, c]) => c > 0);
        setTab(first ? first[0] : 'link');
      }
    } else {
      const first = order.find(([, c]) => c > 0);
      setTab(first ? first[0] : 'file');
    }
  }, [
    isSolo,
    room.room_id,
    room.kind,
    sendersSettled,
    imgSenders?.total,
    vidSenders?.total,
    fileSenders?.total,
    linkSenders?.total,
  ]);

  const effectiveTab: DrawerTab = isSolo && tab === 'members' ? 'link' : tab;

  const { data: members, loading: membersLoading } = useQuery<RoomMemberRow[]>(
    effectiveTab === 'members' && !isSolo
      ? `/api/rooms/${encodeURIComponent(room.room_id)}/members`
      : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(`/api/rooms/${encodeURIComponent(room.room_id)}/members`, {
        signal,
      }),
    { staleTimeMs: 60_000, keepPreviousData: true }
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
    loadingMore: mediaLoadingMore,
    hasMore: mediaHasMore,
    nextCursor: mediaCursor,
    moreError: mediaMoreError,
    loadMore: loadMoreMedia,
  } = useInfiniteQuery<RoomMediaPage, RoomMediaItem, string>({
    key: mediaQueryKey,
    enabled: Boolean(mediaQueryKey),
    keepPreviousData: true,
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
    getItemKey: (it) => `${it.message_id}:${it.blob_sha256 || it.thumb_sha256 || it.link_url || it.filename || ''}`,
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

  const tabItems: SegmentedItem<DrawerTab>[] = useMemo(
    () => [
      { value: 'members', label: '成员', disabled: isSolo },
      { value: 'image', label: '图片', dim: imgSenders != null && imgSenders.total === 0 },
      { value: 'video', label: '视频', dim: vidSenders != null && vidSenders.total === 0 },
      { value: 'file', label: '文件', dim: fileSenders != null && fileSenders.total === 0 },
      { value: 'link', label: '链接', dim: linkSenders != null && linkSenders.total === 0 },
    ],
    [isSolo, imgSenders, vidSenders, fileSenders, linkSenders]
  );

  // Group images / videos by YYYY-MM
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

  // Build Lightbox item list for current image/video view
  const openMediaItem = (item: RoomMediaItem, rect: AnchorRect) => {
    const isVid = effectiveTab === 'video';
    const playable = isVid ? isPlayableVideo(item) : false;
    const sha = isVid
      ? playable
        ? item.blob_sha256
        : item.thumb_sha256 || item.blob_sha256
      : item.blob_sha256 || item.thumb_sha256;
    if (!sha) return;
    onOpenLightbox({
      sha256: sha,
      thumbSha256: item.thumb_sha256,
      liveVideoSha256: isVid ? null : item.live_video_sha256,
      kind: isVid ? 'video' : 'image',
      coverOnly: isVid && !playable,
      notice: isVid && !playable ? '视频没有存下来，只有封面' : undefined,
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
    <aside class={`sheet side ${open ? '' : 'off'}`} aria-label="会话资料">
      <div class="side-h row two">
        <div class="segw">
          <SegmentedControl
            items={tabItems}
            value={effectiveTab}
            onChange={(v) => {
              userPickedRoomRef.current = room.room_id;
              setTab(v);
              setSenderHandle(null);
            }}
            ariaLabel="资料类型"
          />
        </div>
      </div>

      {senderStrip && (
        <div class={`strip ${senderHandle ? 'sel' : ''}`} role="group" aria-label="按发送人筛选">
          {senderStrip.map((s) => {
            const keyVal = s.is_self ? 'self' : s.handle;
            const isOn = senderHandle === keyVal;
            const label = `${s.display_name} ${s.count}`;
            return (
              <button
                key={keyVal}
                type="button"
                class={isOn ? 'on' : ''}
                style={{ overflow: 'hidden', borderRadius: '9px' }}
                aria-pressed={isOn}
                aria-label={label}
                title={label}
                onClick={() => setSenderHandle(isOn ? null : keyVal)}
              >
                <Avatar id={s.handle} name={s.display_name} sha256={s.avatar_sha256} size={32} />
              </button>
            );
          })}
        </div>
      )}

      <div ref={scrollRef} class="scr">
        {effectiveTab === 'members' ? (
          membersLoading && !members?.length ? (
            <LoadingState text="载入成员…" />
          ) : !members?.length ? (
            <p class="empty">{EMPTY_LABELS.members}</p>
          ) : (
            members.map((m) => (
              <button
                key={m.member_id}
                type="button"
                class="pr"
                onClick={(e) => onOpenProfile(m.member_id, e.currentTarget.getBoundingClientRect())}
              >
                <Avatar
                  id={m.member_id}
                  name={m.display_name}
                  sha256={m.avatar_sha256}
                  size={36}
                />
                <span class="grow">
                  <span class="truncate" style={{ display: 'block', color: 'var(--ink)', lineHeight: 1.35 }}>
                    {m.display_name}
                  </span>
                  {m.room_nickname && m.room_nickname !== m.display_name && (
                    <span class="micro truncate" style={{ display: 'block', lineHeight: 1.35 }}>
                      {m.room_nickname}
                    </span>
                  )}
                </span>
                {m.is_owner && <span class="chip">群主</span>}
              </button>
            ))
          )
        ) : mediaLoading && mediaItems.length === 0 ? (
          <LoadingState text="正在载入…" />
        ) : mediaItems.length === 0 ? (
          <p class="empty">{EMPTY_LABELS[effectiveTab]}</p>
        ) : effectiveTab === 'image' || effectiveTab === 'video' ? (
          <>
            {monthlyGroups.map((g) => (
              <div key={g.ym}>
                <p class="mt">
                  <span>{g.label}</span>
                  <span>{g.items.length}</span>
                </p>
                <div class="media-grid">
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
                        class="media-thumb"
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
                        {badge && <span class="media-thumb-badge">{badge}</span>}
                      </button>
                    );
                  })}
                </div>
              </div>
            ))}
            <InfiniteScrollFooter
              hasMore={mediaHasMore}
              loading={mediaLoadingMore}
              error={Boolean(mediaMoreError)}
              cursor={mediaCursor}
              onLoadMore={() => void loadMoreMedia()}
              compact
            />
          </>
        ) : (
          <>
            {mediaItems.map((it) => {
              const title =
                (effectiveTab === 'link'
                  ? stripLinkCardPrefix(it.link_title) || it.link_url || it.filename
                  : it.filename || stripLinkCardPrefix(it.link_title) || it.link_url) || '未命名';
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
                  class="pr"
                  style={{ minHeight: '62px' }}
                  title={it.article_id ? '阅读文章' : '定位到原消息'}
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
                      style={{
                        width: '44px',
                        height: '44px',
                        borderRadius: '6px',
                        objectFit: 'cover',
                        flex: 'none',
                        background: 'var(--fill)',
                      }}
                    />
                  ) : (
                    <span
                      class="rm-file-badge"
                      style={
                        effectiveTab === 'link'
                          ? { width: '44px', height: '44px', flexBasis: '44px', borderRadius: '6px' }
                          : undefined
                      }
                    >
                      {ext}
                    </span>
                  )}
                  <span class="grow">
                    <span
                      class="t2"
                      style={{
                        color: 'var(--ink)',
                        lineHeight: 1.4,
                        overflowWrap: 'anywhere',
                      }}
                    >
                      {title}
                    </span>
                    <span class="micro truncate" style={{ display: 'block' }}>
                      {subParts.join(' ')}
                    </span>
                  </span>
                </button>
              );
            })}
            <InfiniteScrollFooter
              hasMore={mediaHasMore}
              loading={mediaLoadingMore}
              error={Boolean(mediaMoreError)}
              cursor={mediaCursor}
              onLoadMore={() => void loadMoreMedia()}
              compact
            />
          </>
        )}
      </div>
    </aside>
  );
}
