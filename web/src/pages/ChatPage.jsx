import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import {
  Search,
  X,
  Pin,
  Users,
  PanelRight,
  ArrowLeft,
  Info,
  FileText,
  Play,
  BookOpen,
  MessageSquare,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtBytes,
  fmtDateDivider,
  fmtDateKey,
  fmtMonthKey,
  fmtShortDate,
  fmtTime,
  navigate,
  parseJsonSafe,
} from '../lib/api';
import {
  Avatar,
  EmptyState,
  HighlightText,
  KindChip,
  LoadingState,
  SegmentedControl,
  SheenCard,
} from '../components/Motion';
import {
  Drawer,
  ForwardPopover,
  MessageDetailPopover,
  ProfilePopover,
} from '../components/Overlays';
import { RichMessageBody } from '../components/RichMessages';

const INFO_TABSETS = {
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

const ROOM_FILTER_ITEMS = [
  { value: 'all', label: '全部' },
  { value: 'pinned', label: '置顶', Icon: Pin },
  { value: 'group', label: '群聊' },
  { value: 'biz', label: '公众号' },
];

const ROOM_FILTER_LABELS = {
  pinned: '仅看置顶',
  group: '仅看群聊',
  biz: '仅看公众号',
};

export function ChatPage({ roomId, aroundId, onOpenLightbox, showToast }) {
  const [roomFilter, setRoomFilter] = useState('all'); // all | pinned | group | biz
  const [findQ, setFindQ] = useState('');
  const [searchOpen, setSearchOpen] = useState(false);
  const [rooms, setRooms] = useState([]);
  const [roomTotal, setRoomTotal] = useState(null);
  const [dirPeople, setDirPeople] = useState([]);
  const [loadingRooms, setLoadingRooms] = useState(true);
  const [activeRoomSnap, setActiveRoomSnap] = useState(null);
  const searchInputRef = useRef(null);
  const listScrollRef = useRef(null);

  const [messages, setMessages] = useState([]);
  const [loadingMsgs, setLoadingMsgs] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [hasOlder, setHasOlder] = useState(true);
  const [hasNewer, setHasNewer] = useState(false);
  const [senderFilter, setSenderFilter] = useState(null); // { handle, name }
  const [flashId, setFlashId] = useState(null);
  const [ocrOpen, setOcrOpen] = useState({});

  const [infoOpen, setInfoOpen] = useState(true);
  const [infoDrawerOpen, setInfoDrawerOpen] = useState(false);
  const [infoTab, setInfoTab] = useState('members');
  const [members, setMembers] = useState([]);
  const [mediaPage, setMediaPage] = useState({ total: 0, items: [], next_cursor: null });

  const [profilePop, setProfilePop] = useState(null);
  const [detailPop, setDetailPop] = useState(null);
  const [forwardPop, setForwardPop] = useState(null);

  const timelineRef = useRef(null);
  const timelineInnerRef = useRef(null);
  const preserveScrollRef = useRef(null);
  const initialBottomRef = useRef(false);
  const pinBottomRef = useRef(false);
  const pendingAroundRef = useRef(null);
  const lastBottomScrollRef = useRef(0);
  const lastInfoFetchKeyRef = useRef('');

  const matchedRoom = rooms.find((r) => r.room_id === roomId) || null;
  const activeRoom =
    matchedRoom || (activeRoomSnap && activeRoomSnap.room_id === roomId ? activeRoomSnap : null);
  const activeKind = activeRoom?.kind || 'person';
  const activePinned = Boolean(activeRoom?.pinned_ts && activeRoom.pinned_ts > 0);
  const infoTabs = INFO_TABSETS[activeKind] || INFO_TABSETS.person;

  useEffect(() => {
    if (matchedRoom) setActiveRoomSnap(matchedRoom);
  }, [matchedRoom]);

  // Focus morphing search input when expanded
  useEffect(() => {
    if (searchOpen) {
      const id = setTimeout(() => searchInputRef.current?.focus(), 90);
      return () => clearTimeout(id);
    }
  }, [searchOpen]);

  // Load room list + directory matches when filter or findQ changes
  useEffect(() => {
    let alive = true;
    const timer = setTimeout(async () => {
      setLoadingRooms(true);
      try {
        const p = new URLSearchParams({ limit: '250' });
        if (roomFilter === 'pinned') p.set('pinned', '1');
        else if (roomFilter === 'group') p.set('kind', 'group');
        else if (roomFilter === 'biz') p.set('kind', 'biz');
        if (findQ.trim()) p.set('q', findQ.trim());

        const res = await apiJson(`/api/rooms?${p.toString()}`);
        if (!alive) return;
        const list = res.items || [];
        setRooms(list);
        setRoomTotal(typeof res.total === 'number' ? res.total : list.length);
        if (listScrollRef.current) listScrollRef.current.scrollTop = 0;

        if (findQ.trim()) {
          const dir = await apiJson(`/api/directory?q=${encodeURIComponent(findQ.trim())}&limit=12`);
          if (!alive) return;
          const roomIds = new Set(list.map((r) => r.room_id));
          setDirPeople((dir.people || []).filter((pe) => !pe.dm_room_id || !roomIds.has(pe.dm_room_id)));
        } else {
          setDirPeople([]);
        }
      } catch {
        if (alive) setRooms([]);
      } finally {
        if (alive) setLoadingRooms(false);
      }
    }, findQ ? 140 : 0);
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [roomFilter, findQ]);

  // Reset infoTab when room kind changes
  useEffect(() => {
    const valid = infoTabs.some((t) => t.value === infoTab);
    if (!valid && infoTabs[0]) setInfoTab(infoTabs[0].value);
  }, [activeKind]);

  // Load messages when roomId, aroundId, or senderFilter changes
  useEffect(() => {
    if (!roomId) {
      setMessages([]);
      setLoadingMsgs(false);
      initialBottomRef.current = false;
      pinBottomRef.current = false;
      pendingAroundRef.current = null;
      return;
    }
    let alive = true;
    setLoadingMsgs(true);
    setMessages([]);
    setHasOlder(false);
    setHasNewer(false);
    initialBottomRef.current = !aroundId;
    pinBottomRef.current = !aroundId;
    pendingAroundRef.current = aroundId ? String(aroundId) : null;
    const p = new URLSearchParams({ limit: '50' });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    if (aroundId) p.set('around', String(aroundId));

    apiJson(`/api/rooms/${encodeURIComponent(roomId)}/messages?${p.toString()}`)
      .then((rows) => {
        if (!alive) return;
        const list = rows || [];
        if (aroundId) {
          setFlashId(Number(aroundId));
          initialBottomRef.current = false;
          pinBottomRef.current = false;
          pendingAroundRef.current = String(aroundId);
        } else {
          initialBottomRef.current = true;
          pinBottomRef.current = true;
          pendingAroundRef.current = null;
        }
        setMessages(list);
        setHasOlder(list.length >= 20);
        setHasNewer(Boolean(aroundId));
        setLoadingMsgs(false);
      })
      .catch(() => {
        if (!alive) return;
        initialBottomRef.current = false;
        pinBottomRef.current = false;
        pendingAroundRef.current = null;
        setMessages([]);
        setLoadingMsgs(false);
      });
    return () => {
      alive = false;
    };
  }, [roomId, aroundId, senderFilter?.handle]);

  const scrollTimelineToBottom = () => {
    const el = timelineRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
    lastBottomScrollRef.current = el.scrollTop;
  };

  // Scroll to bottom on initial load, jump to anchor on `aroundId`, or preserve scroll offset when prepending older messages.
  useLayoutEffect(() => {
    const el = timelineRef.current;
    if (!el || loadingMsgs) return;
    if (preserveScrollRef.current != null) {
      const prevHeight = preserveScrollRef.current;
      preserveScrollRef.current = null;
      pinBottomRef.current = false;
      el.scrollTop = el.scrollHeight - prevHeight + el.scrollTop;
    } else if (pendingAroundRef.current && messages.length > 0) {
      const targetId = pendingAroundRef.current;
      pendingAroundRef.current = null;
      const targetEl = document.getElementById(`msg-${targetId}`);
      targetEl?.scrollIntoView({ block: 'center', behavior: 'smooth' });
    } else if (initialBottomRef.current && messages.length > 0) {
      initialBottomRef.current = false;
      scrollTimelineToBottom();
      requestAnimationFrame(() => {
        if (pinBottomRef.current) scrollTimelineToBottom();
      });
    }
  }, [messages, loadingMsgs]);

  // Keep timeline pinned to the bottom while initial lazy images/media settle, releasing immediately on user scroll-up.
  useEffect(() => {
    if (!roomId || loadingMsgs || aroundId || messages.length === 0) return;
    const scroller = timelineRef.current;
    const inner = timelineInnerRef.current;
    if (!scroller || !inner) return;

    const keepBottom = () => {
      if (pinBottomRef.current) scrollTimelineToBottom();
    };
    const releasePin = () => {
      pinBottomRef.current = false;
    };
    const onWheel = (e) => {
      if (e.deltaY < 0) releasePin();
    };
    const onKeyDown = (e) => {
      if (e.key === 'ArrowUp' || e.key === 'PageUp' || e.key === 'Home') releasePin();
    };

    let ro = null;
    if (typeof ResizeObserver !== 'undefined') {
      ro = new ResizeObserver(keepBottom);
      ro.observe(inner);
      ro.observe(scroller);
    }
    scroller.addEventListener('load', keepBottom, true);
    scroller.addEventListener('wheel', onWheel, { passive: true });
    scroller.addEventListener('touchstart', releasePin, { passive: true });
    window.addEventListener('keydown', onKeyDown);

    const settleTimer = setTimeout(releasePin, 3000);
    return () => {
      clearTimeout(settleTimer);
      ro && ro.disconnect();
      scroller.removeEventListener('load', keepBottom, true);
      scroller.removeEventListener('wheel', onWheel);
      scroller.removeEventListener('touchstart', releasePin);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, [roomId, aroundId, senderFilter?.handle, loadingMsgs]);

  // Load InfoPane content (members or media) once room metadata is ready, avoiding duplicate calls
  useEffect(() => {
    if (!roomId || (!infoOpen && !infoDrawerOpen)) return;
    if (loadingRooms && !activeRoom) return;
    if (!infoTabs.some((t) => t.value === infoTab)) return;
    const fetchKey = `${roomId}:${infoTab}`;
    if (lastInfoFetchKeyRef.current === fetchKey) return;
    lastInfoFetchKeyRef.current = fetchKey;
    let alive = true;
    if (infoTab === 'members') {
      apiJson(`/api/rooms/${encodeURIComponent(roomId)}/members`)
        .then((m) => alive && setMembers(m || []))
        .catch(() => {
          if (alive) {
            lastInfoFetchKeyRef.current = '';
            setMembers([]);
          }
        });
    } else {
      apiJson(`/api/rooms/${encodeURIComponent(roomId)}/media?kind=${infoTab}&limit=24`)
        .then((mp) => alive && setMediaPage(mp || { total: 0, items: [], next_cursor: null }))
        .catch(() => {
          if (alive) {
            lastInfoFetchKeyRef.current = '';
            setMediaPage({ total: 0, items: [], next_cursor: null });
          }
        });
    }
    return () => {
      alive = false;
    };
  }, [roomId, infoTab, infoOpen, infoDrawerOpen, Boolean(activeRoom)]);

  const loadOlder = async () => {
    if (loadingOlder || !hasOlder || !roomId || messages.length === 0) return;
    const first = messages[0];
    setLoadingOlder(true);
    const p = new URLSearchParams({
      limit: '50',
      before_ts: String(first.sent_ts),
      before_seq: String(first.sort_seq),
      before_id: String(first.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    try {
      const older = await apiJson(`/api/rooms/${encodeURIComponent(roomId)}/messages?${p.toString()}`);
      if (!older || older.length === 0) {
        setHasOlder(false);
      } else {
        if (timelineRef.current) preserveScrollRef.current = timelineRef.current.scrollHeight;
        setMessages((prev) => [...older, ...prev]);
        if (older.length < 50) setHasOlder(false);
      }
    } finally {
      setLoadingOlder(false);
    }
  };

  const loadNewer = async () => {
    if (!hasNewer || !roomId || messages.length === 0) return;
    const last = messages[messages.length - 1];
    const p = new URLSearchParams({
      limit: '50',
      after_ts: String(last.sent_ts),
      after_seq: String(last.sort_seq),
      after_id: String(last.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    const newer = await apiJson(`/api/rooms/${encodeURIComponent(roomId)}/messages?${p.toString()}`);
    if (!newer || newer.length === 0) {
      setHasNewer(false);
    } else {
      setMessages((prev) => [...prev, ...newer]);
      if (newer.length < 50) setHasNewer(false);
    }
  };

  const handleTimelineScroll = (e) => {
    if (loadingMsgs || initialBottomRef.current) return;
    const el = e.currentTarget;
    if (pinBottomRef.current) {
      if (el.scrollTop < lastBottomScrollRef.current - 8) {
        pinBottomRef.current = false;
      } else {
        lastBottomScrollRef.current = el.scrollTop;
        return;
      }
    }
    if (el.scrollTop < 120) loadOlder();
    if (hasNewer && el.scrollHeight - el.scrollTop - el.clientHeight < 120) loadNewer();
  };

  const openRoom = (rid, around = null) => {
    setSenderFilter(null);
    navigate(`/chat/${encodeURIComponent(rid)}${around ? `?around=${around}` : ''}`);
  };

  const sortRoomsByPinnedAndLatest = (list) =>
    [...list].sort((a, b) => {
      const pa = a.pinned_ts && a.pinned_ts > 0 ? 1 : 0;
      const pb = b.pinned_ts && b.pinned_ts > 0 ? 1 : 0;
      if (pb !== pa) return pb - pa;
      const td = (b.last_ts || 0) - (a.last_ts || 0);
      if (td !== 0) return td;
      return String(a.room_id || '').localeCompare(String(b.room_id || ''));
    });

  const toggleRoomPin = async (targetRoom, e) => {
    if (e) {
      e.preventDefault();
      e.stopPropagation();
    }
    if (!targetRoom?.room_id) return;
    const rid = targetRoom.room_id;
    const nextPinned = !(targetRoom.pinned_ts && targetRoom.pinned_ts > 0);
    const optimisticTs = nextPinned ? Math.floor(Date.now() / 1000) : null;

    setRooms((prev) => {
      if (!nextPinned && roomFilter === 'pinned') {
        return prev.filter((r) => r.room_id !== rid);
      }
      return sortRoomsByPinnedAndLatest(
        prev.map((r) => (r.room_id === rid ? { ...r, pinned_ts: optimisticTs } : r))
      );
    });
    if (!nextPinned && roomFilter === 'pinned') {
      setRoomTotal((t) => (typeof t === 'number' ? Math.max(0, t - 1) : t));
    }
    if (activeRoomSnap?.room_id === rid) {
      setActiveRoomSnap((prev) => (prev ? { ...prev, pinned_ts: optimisticTs } : prev));
    }

    try {
      const res = await apiJson(`/api/rooms/${encodeURIComponent(rid)}/pin`, {
        method: 'POST',
        body: { pinned: nextPinned },
      });
      const confirmedTs = res?.pinned_ts ?? null;
      setRooms((prev) =>
        sortRoomsByPinnedAndLatest(
          prev.map((r) => (r.room_id === rid ? { ...r, pinned_ts: confirmedTs } : r))
        )
      );
      if (activeRoomSnap?.room_id === rid) {
        setActiveRoomSnap((prev) => (prev ? { ...prev, pinned_ts: confirmedTs } : prev));
      }
      showToast?.(nextPinned ? '已置顶会话' : '已取消置顶', 'success');
    } catch {
      // Revert optimistic update on failure
      setRooms((prev) => {
        const exists = prev.some((r) => r.room_id === rid);
        if (!exists && !nextPinned && roomFilter === 'pinned') {
          return sortRoomsByPinnedAndLatest([targetRoom, ...prev]);
        }
        return sortRoomsByPinnedAndLatest(
          prev.map((r) =>
            r.room_id === rid ? { ...r, pinned_ts: targetRoom.pinned_ts } : r
          )
        );
      });
      if (!nextPinned && roomFilter === 'pinned') {
        setRoomTotal((t) => (typeof t === 'number' ? t + 1 : t));
      }
      if (activeRoomSnap?.room_id === rid) {
        setActiveRoomSnap((prev) =>
          prev ? { ...prev, pinned_ts: targetRoom.pinned_ts } : prev
        );
      }
      showToast?.('置顶状态更新失败', 'error');
    }
  };

  const jumpToMessage = (targetId) => {
    if (!targetId) return;
    const el = document.getElementById(`msg-${targetId}`);
    if (el) {
      el.scrollIntoView({ block: 'center', behavior: 'smooth' });
      setFlashId(null);
      requestAnimationFrame(() => setFlashId(targetId));
    } else if (roomId) {
      openRoom(roomId, targetId);
    }
  };

  const renderInfoBody = () => {
    if (infoTab === 'members') {
      if (members.length === 0) return <EmptyState text="暂无成员信息" />;
      return (
        <div style={{ display: 'flex', flexDirection: 'column', gap: '4px' }}>
          {members.map((m) => (
            <button
              key={m.member_id}
              type="button"
              class="room-item"
              style={{ padding: '7px 8px' }}
              onClick={(e) =>
                setProfilePop({ handle: m.member_id, rect: e.currentTarget.getBoundingClientRect() })
              }
            >
              <Avatar id={m.member_id} name={m.display_name} sha256={m.avatar_sha256} size={32} />
              <div style={{ flex: 1, minWidth: 0 }}>
                <div class="truncate" style={{ fontWeight: 500, fontSize: 'var(--fs-small)' }}>
                  {m.display_name}
                </div>
                {m.room_nickname && m.room_nickname !== m.display_name && (
                  <div class="subtle truncate" style={{ fontSize: 'var(--fs-micro)' }}>
                    群昵称：{m.room_nickname}
                  </div>
                )}
              </div>
              {m.is_owner && <span class="chip jade">群主</span>}
            </button>
          ))}
        </div>
      );
    }

    if (!mediaPage.items.length) return <EmptyState text="暂无" />;

    // Group media by month
    const groups = [];
    let curM = null;
    mediaPage.items.forEach((it) => {
      const mk = fmtMonthKey(it.sent_ts);
      if (mk !== curM) {
        curM = mk;
        groups.push({ month: mk, list: [] });
      }
      groups[groups.length - 1].list.push(it);
    });

    return (
      <div>
        {groups.map((g) => (
          <div key={g.month}>
            <div class="media-month-title">{g.month}</div>
            {infoTab === 'image' || infoTab === 'video' ? (
              <div class="media-grid">
                {g.list.map((it) => {
                  const sha = it.thumb_sha256 || it.blob_sha256;
                  return (
                    <SheenCard
                      key={`${it.message_id}-${sha}`}
                      className="media-thumb"
                      onClick={() =>
                        it.blob_sha256 &&
                        onOpenLightbox({
                          sha256: it.blob_sha256,
                          kind: infoTab === 'video' ? 'video' : 'image',
                          roomId,
                          messageId: it.message_id,
                        })
                      }
                    >
                      {sha ? (
                        <img src={blobUrl(sha, { thumb: 240 })} alt="" loading="lazy" />
                      ) : (
                        <div class="subtle" style={{ fontSize: '11px', padding: '8px' }}>
                          缺失
                        </div>
                      )}
                      {infoTab === 'video' && (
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
                      )}
                    </SheenCard>
                  );
                })}
              </div>
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: '6px' }}>
                {g.list.map((it) => (
                  <button
                    key={`${it.message_id}-${it.filename || it.link_title}`}
                    type="button"
                    class="room-item"
                    style={{ padding: '8px 10px', background: 'var(--card)', boxShadow: 'var(--ring-soft)' }}
                    onClick={() => {
                      if (it.article_id) navigate(`/articles/${it.article_id}`);
                      else openRoom(roomId, it.message_id);
                    }}
                  >
                    {infoTab === 'link' ? (
                      <BookOpen size={16} aria-hidden="true" />
                    ) : (
                      <FileText size={16} aria-hidden="true" />
                    )}
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div class="truncate" style={{ fontSize: 'var(--fs-small)', fontWeight: 500 }}>
                        {it.filename || (it.link_title || '').replace(/^\[链接\]\s*/, '') || '链接'}
                      </div>
                      <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                        {it.size_bytes != null ? `${fmtBytes(it.size_bytes)} · ` : ''}
                        {it.sender_name}
                      </div>
                    </div>
                  </button>
                ))}
              </div>
            )}
          </div>
        ))}
        {mediaPage.next_cursor && (
          <button
            type="button"
            class="btn btn-secondary btn-sm press"
            style={{ width: '100%', marginTop: '12px' }}
            onClick={async () => {
              const more = await apiJson(
                `/api/rooms/${encodeURIComponent(roomId)}/media?kind=${infoTab}&cursor=${encodeURIComponent(
                  mediaPage.next_cursor
                )}&limit=24`
              );
              setMediaPage((prev) => ({
                total: more.total,
                items: [...prev.items, ...(more.items || [])],
                next_cursor: more.next_cursor,
              }));
            }}
          >
            加载更多
          </button>
        )}
      </div>
    );
  };

  return (
    <div class={`chat-layout ${roomId ? 'has-room' : ''}`}>
      {/* Left: Room List */}
      <aside class="chat-list-pane">
        <div class="chat-list-top">
          <div class="chat-list-head">
            <h1 class="pane-title">聊天</h1>
            {roomFilter !== 'all' ? (
              <button
                type="button"
                class="chat-filter-pill press"
                title="点击返回全部会话"
                aria-label={`当前${ROOM_FILTER_LABELS[roomFilter]}，点击显示全部`}
                onClick={() => setRoomFilter('all')}
              >
                {roomFilter === 'pinned' && <Pin size={12} strokeWidth={2.2} aria-hidden="true" />}
                <span>{ROOM_FILTER_LABELS[roomFilter]}</span>
                {roomTotal != null && (
                  <span class="mono">{roomTotal.toLocaleString('en-US')}</span>
                )}
                <X size={12} aria-hidden="true" />
              </button>
            ) : (
              roomTotal != null && (
                <span class="chat-list-count mono">{roomTotal.toLocaleString('en-US')}</span>
              )
            )}
          </div>
        </div>

        <div
          ref={listScrollRef}
          class={`chat-list-scroll with-dock ${loadingRooms && rooms.length > 0 ? 'is-refreshing' : ''}`}
        >
          {loadingRooms && rooms.length === 0 ? (
            <LoadingState />
          ) : rooms.length === 0 && dirPeople.length === 0 ? (
            <EmptyState
              icon={roomFilter === 'pinned' ? Pin : MessageSquare}
              text={findQ ? '无匹配' : roomFilter === 'pinned' ? '暂无置顶会话' : '暂无会话'}
            />
          ) : (
            <>
              {rooms.map((r, idx) => {
                const active = r.room_id === roomId;
                const preview = r.last_message?.preview || r.last_preview || '';
                const isPinned = Boolean(r.pinned_ts && r.pinned_ts > 0);
                const nextRoom = rooms[idx + 1];
                const nextPinned = Boolean(nextRoom?.pinned_ts && nextRoom.pinned_ts > 0);
                const showPinDivider = isPinned && nextRoom && !nextPinned;
                return (
                  <div key={r.room_id}>
                    <div
                      class={`room-row ${isPinned ? 'pinned' : ''} ${active ? 'active' : ''}`}
                    >
                      <button
                        type="button"
                        class="room-row-main"
                        onClick={() => openRoom(r.room_id)}
                      >
                        <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={40} />
                        <div class="room-meta">
                          <div class="room-row1">
                            <span class="room-title truncate">
                              <HighlightText text={r.title} query={findQ} />
                            </span>
                            <span class="room-time">{fmtShortDate(r.last_ts)}</span>
                          </div>
                          <div class="room-preview truncate">
                            {findQ && r.match && r.match.field !== 'title' ? (
                              <span class="room-match-reason truncate">{r.match.text}</span>
                            ) : (
                              <span class="truncate">{preview || '—'}</span>
                            )}
                          </div>
                        </div>
                      </button>
                      <button
                        type="button"
                        class={`room-pin-btn press ${isPinned ? 'pinned' : ''}`}
                        aria-label={isPinned ? `取消置顶 ${r.title}` : `置顶 ${r.title}`}
                        aria-pressed={isPinned}
                        title={isPinned ? '取消置顶' : '置顶会话'}
                        onClick={(e) => toggleRoomPin(r, e)}
                      >
                        <Pin
                          size={14}
                          strokeWidth={2}
                          fill={isPinned ? 'currentColor' : 'none'}
                          aria-hidden="true"
                        />
                      </button>
                    </div>
                    {showPinDivider && <div class="room-pin-divider" aria-hidden="true" />}
                  </div>
                );
              })}

              {dirPeople.length > 0 && (
                <>
                  <div class="list-section-label">联系人与群成员</div>
                  {dirPeople.map((p) => {
                    const sub =
                      p.matched?.field === 'room_nickname'
                        ? `群昵称：${p.matched.text}`
                        : p.matched?.field === 'alias'
                        ? `微信号：${p.matched.text}`
                        : p.matched?.field === 'label'
                        ? `标签：${p.matched.text}`
                        : p.matched?.room_title
                        ? `${p.matched.room_title} 的群成员`
                        : p.handle;
                    return (
                      <button
                        key={p.handle}
                        type="button"
                        class="room-item"
                        onClick={(e) =>
                          setProfilePop({
                            handle: p.handle,
                            rect: e.currentTarget.getBoundingClientRect(),
                          })
                        }
                      >
                        <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={36} />
                        <div class="room-meta">
                          <div class="room-title truncate">
                            <HighlightText text={p.display_name} query={findQ} />
                          </div>
                          <div class="room-preview truncate">{sub}</div>
                        </div>
                      </button>
                    );
                  })}
                </>
              )}
            </>
          )}
        </div>

        {/* Floating Apple Liquid Glass Bottom Dock: Semicircular Tab Bar + Detached Circular Morphing Search */}
        <div class="chat-float-dock">
          {searchOpen && (
            <div class="morph-quick-bar">
              <SegmentedControl
                ariaLabel="搜索范围筛选"
                value={roomFilter}
                onChange={setRoomFilter}
                items={ROOM_FILTER_ITEMS}
              />
            </div>
          )}

          <div class="chat-dock-row">
            <div
              class={`chat-dock-tabs ${searchOpen ? 'hidden-for-search' : ''}`}
              aria-hidden={searchOpen ? 'true' : undefined}
              inert={searchOpen || undefined}
              style={{ marginRight: '62px' }}
            >
              <SegmentedControl
                ariaLabel="会话筛选"
                value={roomFilter}
                onChange={setRoomFilter}
                items={ROOM_FILTER_ITEMS}
              />
            </div>

            <div class={`morph-search ${searchOpen ? 'expanded' : ''}`}>
              {!searchOpen ? (
                <button
                  type="button"
                  class="morph-search-trigger press"
                  aria-label="展开联系人搜索"
                  title="搜索联系人、群、公众号"
                  onClick={() => setSearchOpen(true)}
                >
                  <Search size={18} strokeWidth={1.9} aria-hidden="true" />
                </button>
              ) : (
                <>
                  <Search size={16} class="subtle" style={{ flexShrink: 0 }} aria-hidden="true" />
                  <input
                    ref={searchInputRef}
                    type="text"
                    class="morph-search-input"
                    value={findQ}
                    onInput={(e) => setFindQ(e.currentTarget.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Escape') {
                        setFindQ('');
                        setSearchOpen(false);
                      } else if (e.key === 'Enter' && rooms.length > 0) {
                        openRoom(rooms[0].room_id);
                      }
                    }}
                    placeholder="搜索联系人、群、公众号…"
                    aria-label="搜索会话"
                  />
                  <button
                    type="button"
                    class="morph-search-close press"
                    aria-label="关闭搜索"
                    onClick={() => {
                      setFindQ('');
                      setSearchOpen(false);
                    }}
                  >
                    <X size={15} aria-hidden="true" />
                  </button>
                </>
              )}
            </div>
          </div>
        </div>
      </aside>

      {/* Center: Timeline */}
      <main class="chat-main-pane">
        {!roomId ? (
          <EmptyState icon={MessageSquare} text="选择一个会话" />
        ) : (
          <>
            <header class="chat-header">
              <div style={{ display: 'flex', alignItems: 'center', gap: '6px', minWidth: 0 }}>
                <button
                  type="button"
                  class="icon-btn chat-header-back"
                  aria-label="返回会话列表"
                  onClick={() => navigate('/chat')}
                >
                  <ArrowLeft size={17} aria-hidden="true" />
                </button>
                <button
                  type="button"
                  class="chat-header-id"
                  onClick={(e) =>
                    setProfilePop({
                      handle: roomId,
                      rect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                >
                  <Avatar
                    id={roomId}
                    name={activeRoom?.title || roomId}
                    sha256={activeRoom?.avatar_sha256}
                    size={38}
                  />
                  <div style={{ minWidth: 0 }}>
                    <div class="chat-header-title truncate">{activeRoom?.title || roomId}</div>
                    <div class="chat-header-sub mono">
                      {activeRoom?.kind === 'group' && activeRoom?.member_count > 0
                        ? `${activeRoom.member_count} 位成员 · `
                        : ''}
                      {(activeRoom?.message_count || messages.length).toLocaleString('en-US')} 条消息
                    </div>
                  </div>
                </button>
              </div>
              <div class="chat-header-actions">
                <button
                  type="button"
                  class={`icon-btn press ${activePinned ? 'pin-active' : ''}`}
                  aria-label={activePinned ? '取消置顶此会话' : '置顶此会话'}
                  aria-pressed={activePinned}
                  title={activePinned ? '取消置顶' : '置顶此会话'}
                  onClick={() =>
                    toggleRoomPin(activeRoom || { room_id: roomId, pinned_ts: null })
                  }
                >
                  <Pin
                    size={16}
                    fill={activePinned ? 'currentColor' : 'none'}
                    aria-hidden="true"
                  />
                </button>
                <button
                  type="button"
                  class="icon-btn press"
                  aria-label="在此会话中检索"
                  title="在此会话中检索"
                  onClick={() => navigate(`/search?room=${encodeURIComponent(roomId)}`)}
                >
                  <Search size={17} aria-hidden="true" />
                </button>
                {activeRoom?.kind === 'group' && (
                  <button
                    type="button"
                    class={`icon-btn press ${infoTab === 'members' && infoOpen ? 'active' : ''}`}
                    aria-label="群成员"
                    title="群成员"
                    onClick={() => {
                      setInfoTab('members');
                      if (window.innerWidth <= 1180) setInfoDrawerOpen(true);
                      else setInfoOpen(true);
                    }}
                  >
                    <Users size={17} aria-hidden="true" />
                  </button>
                )}
                <button
                  type="button"
                  class={`icon-btn press ${infoOpen ? 'active' : ''}`}
                  aria-label="切换右侧信息栏"
                  title="信息栏"
                  onClick={() => {
                    if (window.innerWidth <= 1180) setInfoDrawerOpen((v) => !v);
                    else setInfoOpen((v) => !v);
                  }}
                >
                  <PanelRight size={17} aria-hidden="true" />
                </button>
              </div>
            </header>

            {senderFilter && (
              <div class="sender-filter-bar">
                <span>只看 {senderFilter.name} 的发言</span>
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  onClick={() => setSenderFilter(null)}
                >
                  取消筛选
                </button>
              </div>
            )}

            <div ref={timelineRef} class="timeline-scroll" onScroll={handleTimelineScroll}>
              <div ref={timelineInnerRef} class="timeline-inner">
                {loadingOlder && (
                  <div class="subtle mono" style={{ textAlign: 'center', padding: '10px', fontSize: 'var(--fs-meta)' }}>
                    正在载入更早的消息…
                  </div>
                )}

                {loadingMsgs ? (
                  <LoadingState />
                ) : messages.length === 0 ? (
                  <EmptyState text="暂无消息" />
                ) : (
                  (() => {
                    let prevDay = null;
                    return messages.map((m, idx) => {
                      const dayKey = fmtDateKey(m.sent_ts);
                      const showDivider = dayKey !== prevDay;
                      prevDay = dayKey;
                      const isSystem =
                        m.msg_type === 10000 ||
                        m.msg_type === 10002 ||
                        (m.msg_type === 49 && m.sub_type === 62);
                      const tags = parseJsonSafe(m.tags_json, []);
                      const tailIdx = messages.length - 1 - idx;
                      const riseDelay = tailIdx < 10 ? (9 - Math.min(9, tailIdx)) * 50 : null;
                      return (
                        <div key={m.id}>
                          {showDivider && (
                            <div class="date-divider">{fmtDateDivider(m.sent_ts)}</div>
                          )}

                          {isSystem ? (
                            <div id={`msg-${m.id}`} class="msg-row system">
                              {m.text}
                            </div>
                          ) : (
                            <div
                              id={`msg-${m.id}`}
                              class={`msg-row ${riseDelay != null ? 'rise' : ''} ${m.recalled ? 'recalled' : ''} ${
                                flashId === m.id ? 'flash' : ''
                              }`}
                              style={riseDelay != null ? { animationDelay: `${riseDelay}ms` } : undefined}
                            >
                              <button
                                type="button"
                                class="msg-avatar-btn"
                                aria-label={`查看 ${m.sender_name} 资料`}
                                onClick={(e) =>
                                  setProfilePop({
                                    handle: m.sender,
                                    rect: e.currentTarget.getBoundingClientRect(),
                                  })
                                }
                              >
                                <Avatar
                                  id={m.sender}
                                  name={m.sender_name}
                                  sha256={m.sender_avatar}
                                  size={36}
                                />
                              </button>

                              <div class="msg-body">
                                <div class="msg-head">
                                  <span class={`msg-sender ${m.outgoing ? 'me' : ''}`}>
                                    {m.outgoing ? '我' : m.sender_name}
                                  </span>
                                  <span class="msg-ts">{fmtTime(m.sent_ts)}</span>
                                  {m.recalled && <KindChip kind="recalled" />}
                                </div>

                                <RichMessageBody
                                  message={m}
                                  roomId={roomId}
                                  ocrOpen={ocrOpen}
                                  onToggleOcr={(key) => {
                                    pinBottomRef.current = false;
                                    setOcrOpen((prev) => ({ ...prev, [key]: !prev[key] }));
                                  }}
                                  onOpenLightbox={onOpenLightbox}
                                  onOpenForward={(title, items, rect, attachments, messageId) =>
                                    setForwardPop({ title, items, rect, attachments, messageId })
                                  }
                                  onJumpToMessage={jumpToMessage}
                                />

                                {(m.note || tags.length > 0) && (
                                  <div class="msg-annotations">
                                    {m.note && <span class="chip">备注：{m.note}</span>}
                                    {tags.map((t) => (
                                      <span key={t} class="chip jade">
                                        {t}
                                      </span>
                                    ))}
                                  </div>
                                )}
                              </div>

                              {/* Hover Toolbar (Detail only; no delete or redundant locate) */}
                              <div class="msg-tools">
                                <button
                                  type="button"
                                  class="icon-btn"
                                  aria-label="消息详情"
                                  title="详情与备注"
                                  onClick={(e) =>
                                    setDetailPop({
                                      message: m,
                                      rect: e.currentTarget.getBoundingClientRect(),
                                    })
                                  }
                                >
                                  <Info size={15} aria-hidden="true" />
                                </button>
                              </div>
                            </div>
                          )}
                        </div>
                      );
                    });
                  })()
                )}

                {hasNewer && (
                  <div style={{ textAlign: 'center', padding: '12px' }}>
                    <button type="button" class="btn btn-secondary btn-sm press" onClick={loadNewer}>
                      载入更新的消息
                    </button>
                  </div>
                )}
              </div>
            </div>
          </>
        )}
      </main>

      {/* Right: InfoPane (desktop) */}
      {roomId && infoOpen && (
        <aside class="info-pane desktop-pane">
          <div class="info-pane-top">
            <SegmentedControl
              ariaLabel="会话信息"
              value={infoTab}
              onChange={setInfoTab}
              items={infoTabs}
            />
          </div>
          <div class="info-pane-body">{renderInfoBody()}</div>
        </aside>
      )}

      {/* Right: InfoPane Drawer (<=1180px) */}
      {roomId && infoDrawerOpen && (
        <Drawer title={activeRoom?.title || '会话信息'} width={340} onClose={() => setInfoDrawerOpen(false)}>
          <div style={{ marginBottom: '12px' }}>
            <SegmentedControl
              ariaLabel="会话信息"
              value={infoTab}
              onChange={setInfoTab}
              items={infoTabs}
            />
          </div>
          {renderInfoBody()}
        </Drawer>
      )}

      {/* Popovers */}
      {profilePop && (
        <ProfilePopover
          handle={profilePop.handle}
          roomContext={roomId}
          anchorRect={profilePop.rect}
          onClose={() => setProfilePop(null)}
          onFilterSender={(h, name) => setSenderFilter({ handle: h, name })}
          onOpenChat={(rid) => openRoom(rid)}
        />
      )}

      {detailPop && (
        <MessageDetailPopover
          message={detailPop.message}
          anchorRect={detailPop.rect}
          onClose={() => setDetailPop(null)}
          showToast={showToast}
          onUpdated={(updated) =>
            setMessages((prev) => prev.map((m) => (m.id === updated.id ? updated : m)))
          }
        />
      )}

      {forwardPop && (
        <ForwardPopover
          title={forwardPop.title}
          items={forwardPop.items}
          attachments={forwardPop.attachments}
          roomId={roomId}
          messageId={forwardPop.messageId}
          anchorRect={forwardPop.rect}
          onClose={() => setForwardPop(null)}
          onOpenLightbox={onOpenLightbox}
        />
      )}
    </div>
  );
}
