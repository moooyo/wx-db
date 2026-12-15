import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import {
  Search,
  X,
  Pin,
  Users,
  PanelRight,
  ArrowLeft,
  Info,
  MapPin,
  Trash2,
  FileText,
  Play,
  Gift,
  Layers,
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
  VoicePlayer,
} from '../components/Overlays';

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

export function ChatPage({ roomId, aroundId, onOpenLightbox, showToast }) {
  const [roomFilter, setRoomFilter] = useState('all'); // all | pinned | group | biz
  const [findQ, setFindQ] = useState('');
  const [rooms, setRooms] = useState([]);
  const [dirPeople, setDirPeople] = useState([]);
  const [loadingRooms, setLoadingRooms] = useState(true);
  const [syncText, setSyncText] = useState('已同步');

  const [messages, setMessages] = useState([]);
  const [loadingMsgs, setLoadingMsgs] = useState(false);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [hasOlder, setHasOlder] = useState(true);
  const [hasNewer, setHasNewer] = useState(false);
  const [senderFilter, setSenderFilter] = useState(null); // { handle, name }
  const [flashId, setFlashId] = useState(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState(null);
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
  const preserveScrollRef = useRef(null);
  const initialBottomRef = useRef(false);

  const activeRoom = rooms.find((r) => r.room_id === roomId) || null;
  const activeKind = activeRoom?.kind || 'person';
  const infoTabs = INFO_TABSETS[activeKind] || INFO_TABSETS.person;

  // Load sync timestamp once
  useEffect(() => {
    apiJson('/api/status')
      .then((st) => {
        const ts = st.last_ingest_ms
          ? Math.floor(st.last_ingest_ms / 1000)
          : st.last_message_ts;
        if (ts) setSyncText(`已同步 ${fmtTime(ts)}`);
      })
      .catch(() => {});
  }, []);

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
      return;
    }
    let alive = true;
    setLoadingMsgs(true);
    setConfirmDeleteId(null);
    const p = new URLSearchParams({ limit: '50' });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    if (aroundId) p.set('around', String(aroundId));

    apiJson(`/api/rooms/${encodeURIComponent(roomId)}/messages?${p.toString()}`)
      .then((rows) => {
        if (!alive) return;
        setMessages(rows || []);
        setHasOlder((rows || []).length >= 20);
        setHasNewer(Boolean(aroundId));
        if (aroundId) {
          setFlashId(Number(aroundId));
          initialBottomRef.current = false;
          setTimeout(() => {
            const el = document.getElementById(`msg-${aroundId}`);
            el?.scrollIntoView({ block: 'center', behavior: 'smooth' });
          }, 40);
        } else {
          initialBottomRef.current = true;
        }
      })
      .catch(() => alive && setMessages([]))
      .finally(() => alive && setLoadingMsgs(false));
    return () => {
      alive = false;
    };
  }, [roomId, aroundId, senderFilter?.handle]);

  // Scroll to bottom on initial load, or preserve scroll offset when prepending older messages.
  useLayoutEffect(() => {
    const el = timelineRef.current;
    if (!el) return;
    if (preserveScrollRef.current != null) {
      const prevHeight = preserveScrollRef.current;
      preserveScrollRef.current = null;
      el.scrollTop = el.scrollHeight - prevHeight + el.scrollTop;
    } else if (initialBottomRef.current && messages.length > 0) {
      initialBottomRef.current = false;
      el.scrollTop = el.scrollHeight;
    }
  }, [messages]);

  // Load InfoPane content (members or media)
  useEffect(() => {
    if (!roomId) return;
    let alive = true;
    if (infoTab === 'members') {
      apiJson(`/api/rooms/${encodeURIComponent(roomId)}/members`)
        .then((m) => alive && setMembers(m || []))
        .catch(() => alive && setMembers([]));
    } else {
      apiJson(`/api/rooms/${encodeURIComponent(roomId)}/media?kind=${infoTab}&limit=60`)
        .then((mp) => alive && setMediaPage(mp || { total: 0, items: [], next_cursor: null }))
        .catch(() => alive && setMediaPage({ total: 0, items: [], next_cursor: null }));
    }
    return () => {
      alive = false;
    };
  }, [roomId, infoTab]);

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
    const el = e.currentTarget;
    if (el.scrollTop < 120) loadOlder();
    if (hasNewer && el.scrollHeight - el.scrollTop - el.clientHeight < 120) loadNewer();
  };

  const handleDeleteMsg = async (id) => {
    try {
      await apiJson('/api/purge-record', {
        method: 'POST',
        body: { kind: 'message', id, block_rescan: true },
      });
      setMessages((prev) => prev.filter((m) => m.id !== id));
      setConfirmDeleteId(null);
      showToast('已删除消息');
    } catch (e) {
      showToast(`删除失败：${e.message}`);
    }
  };

  const openRoom = (rid, around = null) => {
    setSenderFilter(null);
    navigate(`/chat/${encodeURIComponent(rid)}${around ? `?around=${around}` : ''}`);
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
                        {it.filename || it.link_title || '链接'}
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
                )}&limit=60`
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
          <h1 class="pane-title">聊天</h1>
          <SegmentedControl
            ariaLabel="会话筛选"
            value={roomFilter}
            onChange={setRoomFilter}
            items={[
              { value: 'all', label: '全部' },
              { value: 'pinned', label: '置顶' },
              { value: 'group', label: '群聊' },
              { value: 'biz', label: '公众号' },
            ]}
          />
          <div class="find-field">
            <Search size={15} class="subtle" aria-hidden="true" />
            <input
              type="text"
              value={findQ}
              onInput={(e) => setFindQ(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === 'Escape') setFindQ('');
                else if (e.key === 'Enter' && rooms.length > 0) openRoom(rooms[0].room_id);
              }}
              placeholder="联系人、群、公众号"
              aria-label="筛选会话"
            />
            {findQ && (
              <button
                type="button"
                class="icon-btn"
                style={{ width: '24px', height: '24px' }}
                aria-label="清空搜索"
                onClick={() => setFindQ('')}
              >
                <X size={14} aria-hidden="true" />
              </button>
            )}
          </div>
        </div>

        <div class="chat-list-scroll">
          {loadingRooms ? (
            <LoadingState />
          ) : rooms.length === 0 && dirPeople.length === 0 ? (
            <EmptyState icon={MessageSquare} text={findQ ? '无匹配' : '暂无会话'} />
          ) : (
            <>
              {rooms.map((r) => {
                const active = r.room_id === roomId;
                const preview = r.last_message?.preview || r.last_preview || '';
                const isPinned = r.pinned_ts && r.pinned_ts > 0;
                return (
                  <button
                    key={r.room_id}
                    type="button"
                    class={`room-item ${active ? 'active' : ''}`}
                    onClick={() => openRoom(r.room_id)}
                  >
                    <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={40} />
                    <div class="room-meta">
                      <div class="room-row1">
                        <span class="room-title truncate">
                          <HighlightText text={r.title} query={findQ} />
                        </span>
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: '4px' }}>
                          {isPinned && <Pin size={11} class="subtle" aria-hidden="true" />}
                          <span class="room-time">{fmtShortDate(r.last_ts)}</span>
                        </span>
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

        <button
          type="button"
          class="chat-sync-foot"
          onClick={() => navigate('/archive')}
        >
          <span class="pulse" aria-hidden="true" />
          <span class="mono">{syncText}</span>
        </button>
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
                  class="icon-btn"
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
              <div class="timeline-inner">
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
                      const isSystem = m.msg_type === 10000 || m.msg_type === 10002;
                      const tags = parseJsonSafe(m.tags_json, []);
                      const fwd = parseJsonSafe(m.forwarded_json, null);
                      const fwdItems = Array.isArray(fwd) ? fwd : fwd?.items || [];
                      const isTransfer = m.msg_type === 49 && m.sub_type === 2000;
                      const isRedPacket = m.msg_type === 49 && (m.sub_type === 2001 || m.sub_type === 2003);
                      const isArticleLink =
                        m.msg_type === 49 && [3, 4, 5, 24, 44, 53, 68, 92, 135].includes(m.sub_type);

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

                                {m.reply_preview && (
                                  <div class="msg-reply truncate">
                                    {m.reply_preview.sender_name}：{m.reply_preview.text}
                                  </div>
                                )}

                                {/* Sticker */}
                                {m.sticker_sha256 && (
                                  <img
                                    src={blobUrl(m.sticker_sha256)}
                                    alt={m.text || '表情'}
                                    loading="lazy"
                                    style={{ maxWidth: '128px', maxHeight: '128px', borderRadius: '10px', marginTop: '4px' }}
                                  />
                                )}

                                {/* Merged Forward Card */}
                                {fwdItems.length > 0 ? (
                                  <SheenCard
                                    className="rich-card"
                                    onClick={(e) =>
                                      setForwardPop({
                                        title: m.text?.split('\n')[0] || '合并转发',
                                        items: fwdItems,
                                        rect: e.currentTarget.getBoundingClientRect(),
                                      })
                                    }
                                  >
                                    <div style={{ display: 'flex', alignItems: 'center', gap: '6px', fontWeight: 600 }}>
                                      <Layers size={15} aria-hidden="true" />
                                      <span>{m.text?.split('\n')[0] || '合并转发'}</span>
                                    </div>
                                    {fwdItems.slice(0, 2).map((fi, i) => (
                                      <div key={i} class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                                        {fi.sender ? `${fi.sender}：` : ''}
                                        {fi.text}
                                      </div>
                                    ))}
                                    {fwdItems.length > 2 && (
                                      <div class="subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                                        …共 {fwdItems.length} 条记录
                                      </div>
                                    )}
                                  </SheenCard>
                                ) : isTransfer ? (
                                  <SheenCard
                                    className="rich-card row"
                                    onClick={() => navigate('/ledger/transfers')}
                                  >
                                    <span class="transfer-badge">¥</span>
                                    <div style={{ flex: 1, minWidth: 0 }}>
                                      <div style={{ fontWeight: 600 }}>{m.text}</div>
                                      <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                                        微信转账
                                      </div>
                                    </div>
                                    {m.transfer_status && <span class="chip jade">{m.transfer_status}</span>}
                                  </SheenCard>
                                ) : isRedPacket ? (
                                  <SheenCard
                                    className="rich-card row redpacket-card"
                                    onClick={() => navigate('/ledger/red-packets')}
                                  >
                                    <Gift size={22} aria-hidden="true" />
                                    <div style={{ flex: 1, minWidth: 0 }}>
                                      <div style={{ fontWeight: 600 }}>
                                        {m.text.replace(/^\[微信红包\]\s*/, '') || '微信红包'}
                                      </div>
                                      <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                                        {m.transfer_status || '微信红包'}
                                      </div>
                                    </div>
                                  </SheenCard>
                                ) : isArticleLink ? (
                                  <SheenCard
                                    className="rich-card"
                                    onClick={() => navigate('/articles')}
                                  >
                                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: '8px' }}>
                                      <strong style={{ fontSize: 'var(--fs-ui)' }}>{m.text || '链接卡片'}</strong>
                                      <span class="chip jade">文章</span>
                                    </div>
                                  </SheenCard>
                                ) : (
                                  m.text && !m.sticker_sha256 && <div class="msg-text">{m.text}</div>
                                )}

                                {/* Attachments (image / video / voice / file) */}
                                {(m.attachments || []).map((a) => {
                                  if (a.role === 'image') {
                                    const sha = a.blob_sha256 || a.thumb_sha256;
                                    return (
                                      <div key={a.slot} class="msg-img-wrap">
                                        {sha ? (
                                          <SheenCard
                                            className="msg-img-card"
                                            onClick={() =>
                                              onOpenLightbox({
                                                sha256: a.blob_sha256 || sha,
                                                kind: 'image',
                                                roomId,
                                                messageId: m.id,
                                              })
                                            }
                                          >
                                            <img
                                              src={blobUrl(sha, { thumb: 480 })}
                                              alt="图片"
                                              loading="lazy"
                                            />
                                          </SheenCard>
                                        ) : (
                                          <span class="chip">图片未离线</span>
                                        )}
                                        {a.ocr_text && (
                                          <div>
                                            <button
                                              type="button"
                                              class="chip kind-ocr press"
                                              style={{ border: 0, cursor: 'pointer' }}
                                              onClick={() =>
                                                setOcrOpen((prev) => ({
                                                  ...prev,
                                                  [`${m.id}-${a.slot}`]: !prev[`${m.id}-${a.slot}`],
                                                }))
                                              }
                                            >
                                              图片文字
                                            </button>
                                            {ocrOpen[`${m.id}-${a.slot}`] && (
                                              <div class="ocr-box" style={{ marginTop: '6px' }}>
                                                {a.ocr_text}
                                              </div>
                                            )}
                                          </div>
                                        )}
                                      </div>
                                    );
                                  }
                                  if (a.role === 'voice') {
                                    return <VoicePlayer key={a.slot} attachment={a} />;
                                  }
                                  if (a.role === 'video') {
                                    const poster = a.thumb_sha256;
                                    return (
                                      <SheenCard
                                        key={a.slot}
                                        className="rich-card row"
                                        onClick={() =>
                                          a.blob_sha256 &&
                                          onOpenLightbox({
                                            sha256: a.blob_sha256,
                                            kind: 'video',
                                            roomId,
                                            messageId: m.id,
                                          })
                                        }
                                      >
                                        {poster ? (
                                          <img
                                            src={blobUrl(poster, { thumb: 240 })}
                                            alt="视频封面"
                                            style={{ width: '64px', height: '48px', borderRadius: '8px', objectFit: 'cover' }}
                                          />
                                        ) : (
                                          <Play size={18} aria-hidden="true" />
                                        )}
                                        <div>
                                          <div style={{ fontWeight: 500 }}>视频</div>
                                          {a.bytes != null && (
                                            <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                                              {fmtBytes(a.bytes)}
                                            </div>
                                          )}
                                        </div>
                                      </SheenCard>
                                    );
                                  }
                                  return (
                                    <a
                                      key={a.slot}
                                      href={a.blob_sha256 ? blobUrl(a.blob_sha256, { raw: true }) : '#'}
                                      target="_blank"
                                      rel="noopener noreferrer"
                                      class="rich-card row sheen"
                                    >
                                      <FileText size={18} aria-hidden="true" />
                                      <div style={{ minWidth: 0 }}>
                                        <div class="truncate" style={{ color: 'var(--ink)', fontWeight: 500 }}>
                                          {a.filename || '文件'}
                                        </div>
                                        {a.bytes != null && (
                                          <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                                            {fmtBytes(a.bytes)}
                                          </div>
                                        )}
                                      </div>
                                    </a>
                                  );
                                })}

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

                              {/* Hover Toolbar */}
                              <div class={`msg-tools ${confirmDeleteId === m.id ? 'confirming' : ''}`}>
                                <button
                                  type="button"
                                  class="icon-btn"
                                  aria-label="消息详情"
                                  title="详情"
                                  onClick={(e) =>
                                    setDetailPop({
                                      message: m,
                                      rect: e.currentTarget.getBoundingClientRect(),
                                    })
                                  }
                                >
                                  <Info size={15} aria-hidden="true" />
                                </button>
                                <button
                                  type="button"
                                  class="icon-btn"
                                  aria-label="定位消息"
                                  title="定位"
                                  onClick={() => {
                                    setFlashId(null);
                                    requestAnimationFrame(() => setFlashId(m.id));
                                  }}
                                >
                                  <MapPin size={15} aria-hidden="true" />
                                </button>
                                {confirmDeleteId === m.id ? (
                                  <>
                                    <button
                                      type="button"
                                      class="btn btn-danger btn-sm"
                                      onClick={() => handleDeleteMsg(m.id)}
                                    >
                                      确认删除
                                    </button>
                                    <button
                                      type="button"
                                      class="btn btn-ghost btn-sm"
                                      onClick={() => setConfirmDeleteId(null)}
                                    >
                                      取消
                                    </button>
                                  </>
                                ) : (
                                  <button
                                    type="button"
                                    class="icon-btn"
                                    aria-label="删除消息"
                                    title="删除"
                                    onClick={() => setConfirmDeleteId(m.id)}
                                  >
                                    <Trash2 size={15} aria-hidden="true" />
                                  </button>
                                )}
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
          anchorRect={forwardPop.rect}
          onClose={() => setForwardPop(null)}
        />
      )}
    </div>
  );
}
