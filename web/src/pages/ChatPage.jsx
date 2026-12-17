import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import {
  Search,
  X,
  Pin,
  Users,
  User,
  ChevronDown,
  Check,
  PanelRight,
  ArrowLeft,
  ArrowUpRight,
  Info,
  FileText,
  Play,
  BookOpen,
  MessageSquare,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  extractUrlHost,
  fmtBytes,
  fmtDateDivider,
  fmtDateKey,
  fmtMonthKey,
  fmtShortDate,
  fmtTime,
  isPlayableVideo,
  navigate,
  parseJsonSafe,
  stripLinkCardPrefix,
} from '../lib/api';
import {
  Avatar,
  EmptyState,
  HighlightText,
  InfiniteScrollFooter,
  KindChip,
  LoadingState,
  SegmentedControl,
  SheenCard,
} from '../components/Motion';
import { VirtualSlice } from '../components/VirtualList';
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

const MEDIA_PAGE_SIZE = 36;
const ROOM_PAGE_SIZE = 60;

function MediaSenderFilter({ roomKind, roomTitle, value, onChange, senders, loading }) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [hiIdx, setHiIdx] = useState(0);
  const pickerRef = useRef(null);
  const inputRef = useRef(null);

  const nonSelfSenders = useMemo(() => senders.filter((s) => !s.is_self), [senders]);
  const allCount = useMemo(() => senders.reduce((sum, s) => sum + (s.count || 0), 0), [senders]);
  const isMultiSender = roomKind === 'group' || nonSelfSenders.length > 1;
  const hasDistinctRoomNick = useMemo(
    () =>
      senders.some(
        (s) => !s.is_self && s.room_nickname && s.room_nickname !== s.display_name
      ),
    [senders]
  );
  const showSearch = senders.length > 3 || hasDistinctRoomNick;

  const filteredOptions = useMemo(() => {
    const q = query.trim().toLowerCase();
    const list = [];
    if (!q) {
      list.push({
        key: '__all__',
        isAll: true,
        display_name: '全部成员',
        count: allCount,
      });
    }
    senders.forEach((s) => {
      const label = s.is_self ? '我' : s.display_name || s.handle;
      if (
        !q ||
        label.toLowerCase().includes(q) ||
        String(s.display_name || '').toLowerCase().includes(q) ||
        String(s.room_nickname || '').toLowerCase().includes(q) ||
        String(s.handle || '').toLowerCase().includes(q)
      ) {
        list.push({ ...s, key: s.is_self ? '__self__' : s.handle });
      }
    });
    return list;
  }, [senders, query, allCount]);

  useEffect(() => {
    if (!open) {
      setQuery('');
      return;
    }
    if (showSearch) {
      requestAnimationFrame(() => inputRef.current?.focus());
    }
    const onDown = (e) => {
      if (pickerRef.current && !pickerRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    const onKey = (e) => {
      if (e.key === 'Escape') setOpen(false);
    };
    window.addEventListener('pointerdown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open, showSearch]);

  useEffect(() => {
    if (!open) return;
    setHiIdx(0);
  }, [open, query]);

  const selectOption = (opt) => {
    if (!opt) return;
    if (opt.isAll) {
      onChange({ mode: 'all', handle: null, name: null, avatar: null });
    } else if (opt.is_self) {
      onChange({ mode: 'self', handle: null, name: null, avatar: null });
    } else {
      onChange({
        mode: 'handle',
        handle: opt.handle,
        name: opt.display_name || opt.handle,
        avatar: opt.avatar_sha256 || null,
      });
    }
    setOpen(false);
  };

  const handlePickerKeyDown = (e) => {
    if (!open) {
      if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        setOpen(true);
      }
      return;
    }
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      setHiIdx((i) => Math.min(filteredOptions.length - 1, i + 1));
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      setHiIdx((i) => Math.max(0, i - 1));
    } else if (e.key === 'Enter') {
      e.preventDefault();
      selectOption(filteredOptions[hiIdx]);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      setOpen(false);
    }
  };

  if (!isMultiSender) {
    return (
      <div class="media-filter-bar" role="group" aria-label="按发送者筛选">
        <div class="media-filter-pills is-full">
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'all' ? 'active' : ''}`}
            aria-pressed={value.mode === 'all'}
            onClick={() => onChange({ mode: 'all', handle: null, name: null, avatar: null })}
          >
            全部
          </button>
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'self' ? 'active' : ''}`}
            aria-pressed={value.mode === 'self'}
            title="只看我发送的"
            onClick={() => onChange({ mode: 'self', handle: null, name: null, avatar: null })}
          >
            我
          </button>
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'other' ? 'active' : ''}`}
            aria-pressed={value.mode === 'other'}
            title={roomTitle ? `只看 ${roomTitle} 发送的` : '只看对方发送的'}
            onClick={() => onChange({ mode: 'other', handle: null, name: null, avatar: null })}
          >
            对方
          </button>
        </div>
      </div>
    );
  }

  const hasHandle = value.mode === 'handle' && Boolean(value.handle);

  return (
    <div class="media-filter-bar" role="group" aria-label="按发送者筛选">
      <div class="media-filter-pills">
        <button
          type="button"
          class={`media-filter-pill press ${value.mode === 'all' ? 'active' : ''}`}
          aria-pressed={value.mode === 'all'}
          onClick={() => onChange({ mode: 'all', handle: null, name: null, avatar: null })}
        >
          全部
        </button>
        <button
          type="button"
          class={`media-filter-pill press ${value.mode === 'self' ? 'active' : ''}`}
          aria-pressed={value.mode === 'self'}
          title="只看我发送的"
          onClick={() => onChange({ mode: 'self', handle: null, name: null, avatar: null })}
        >
          我
        </button>
      </div>

      <div ref={pickerRef} class={`media-picker-wrap ${open ? 'open' : ''}`}>
        <div class={`media-picker-box ${hasHandle ? 'has-value' : ''}`}>
          <button
            type="button"
            class="media-picker-trigger press"
            role="combobox"
            aria-label="按发送者筛选"
            aria-expanded={open}
            aria-haspopup="listbox"
            title={hasHandle ? `只看 ${value.name || value.handle} 发送的` : '选择群成员筛选'}
            onClick={() => setOpen((v) => !v)}
            onKeyDown={handlePickerKeyDown}
          >
            {hasHandle ? (
              <>
                <Avatar
                  id={value.handle}
                  name={value.name || value.handle}
                  sha256={value.avatar}
                  size={18}
                />
                <span class="media-picker-label truncate">{value.name || value.handle}</span>
              </>
            ) : (
              <>
                <User size={13} class="media-picker-ico" aria-hidden="true" />
                <span class="media-picker-label truncate">按成员筛选</span>
                <ChevronDown size={13} class="media-picker-chev" aria-hidden="true" />
              </>
            )}
          </button>
          {hasHandle && (
            <button
              type="button"
              class="media-picker-clear"
              aria-label="清除成员筛选"
              title="清除筛选"
              onClick={() => {
                setOpen(false);
                onChange({ mode: 'all', handle: null, name: null, avatar: null });
              }}
            >
              <X size={12} aria-hidden="true" />
            </button>
          )}
        </div>

        {open && (
          <div class="media-picker-sheet pop-in" role="listbox" aria-label="选择发送者">
            {showSearch && (
              <div class="pc-search">
                <Search size={13} class="subtle" aria-hidden="true" />
                <input
                  ref={inputRef}
                  type="text"
                  value={query}
                  placeholder="搜索昵称或群昵称…"
                  aria-label="搜索昵称或群昵称"
                  onInput={(e) => setQuery(e.currentTarget.value)}
                  onKeyDown={handlePickerKeyDown}
                />
                {query && (
                  <button
                    type="button"
                    class="pc-clear"
                    aria-label="清空搜索"
                    onClick={() => setQuery('')}
                  >
                    <X size={12} aria-hidden="true" />
                  </button>
                )}
              </div>
            )}
            <div class="media-picker-list">
              {loading && senders.length === 0 ? (
                <div class="pc-empty">载入中…</div>
              ) : filteredOptions.length === 0 ? (
                <div class="pc-empty">无匹配成员</div>
              ) : (
                filteredOptions.map((opt, idx) => {
                  const isSel = opt.isAll
                    ? value.mode === 'all'
                    : opt.is_self
                    ? value.mode === 'self'
                    : value.mode === 'handle' && value.handle === opt.handle;
                  const showRoomNick =
                    !opt.isAll &&
                    !opt.is_self &&
                    opt.room_nickname &&
                    opt.room_nickname !== opt.display_name;
                  return (
                    <button
                      key={opt.key}
                      type="button"
                      role="option"
                      aria-selected={isSel}
                      class={`media-picker-opt ${isSel ? 'selected' : ''} ${
                        idx === hiIdx ? 'hovered' : ''
                      }`}
                      onMouseEnter={() => setHiIdx(idx)}
                      onClick={() => selectOption(opt)}
                    >
                      {opt.isAll ? (
                        <span class="media-picker-all-ico" aria-hidden="true">
                          <Users size={13} />
                        </span>
                      ) : (
                        <Avatar
                          id={opt.handle}
                          name={opt.is_self ? '我' : opt.display_name || opt.handle}
                          sha256={opt.avatar_sha256}
                          size={22}
                        />
                      )}
                      <span class="media-picker-opt-text">
                        <span class="media-picker-opt-name truncate">
                          {opt.is_self ? '我' : opt.display_name || opt.handle}
                        </span>
                        {showRoomNick && (
                          <span class="media-picker-opt-sub truncate">
                            群昵称：{opt.room_nickname}
                          </span>
                        )}
                      </span>
                      <span class="media-picker-cnt mono">
                        {(opt.count || 0).toLocaleString('en-US')}
                      </span>
                      {isSel && <Check size={13} class="pc-check" aria-hidden="true" />}
                    </button>
                  );
                })
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

export function ChatPage({ roomId, aroundId, onOpenLightbox, showToast }) {
  const [roomFilter, setRoomFilter] = useState('all'); // all | pinned | group | biz
  const [findQ, setFindQ] = useState('');
  const [searchOpen, setSearchOpen] = useState(false);
  const [rooms, setRooms] = useState([]);
  const [roomTotal, setRoomTotal] = useState(null);
  const [roomNextCursor, setRoomNextCursor] = useState(null);
  const [loadingMoreRooms, setLoadingMoreRooms] = useState(false);
  const [roomsMoreError, setRoomsMoreError] = useState(false);
  const [dirPeople, setDirPeople] = useState([]);
  const [loadingRooms, setLoadingRooms] = useState(true);
  const [activeRoomSnap, setActiveRoomSnap] = useState(null);
  const searchInputRef = useRef(null);
  const listScrollRef = useRef(null);
  const roomsReqSeqRef = useRef(0);
  const loadingMoreRoomsRef = useRef(false);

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
  const [memberQ, setMemberQ] = useState('');
  const [mediaPage, setMediaPage] = useState({ total: 0, items: [], next_cursor: null });
  const [mediaSender, setMediaSender] = useState({
    mode: 'all',
    handle: null,
    name: null,
    avatar: null,
  });
  const [mediaSenders, setMediaSenders] = useState([]);
  const [loadingMediaSenders, setLoadingMediaSenders] = useState(false);
  const [loadingMedia, setLoadingMedia] = useState(false);
  const [loadingMoreMedia, setLoadingMoreMedia] = useState(false);
  const [mediaError, setMediaError] = useState(false);

  const [profilePop, setProfilePop] = useState(null);
  const [detailPop, setDetailPop] = useState(null);
  const [forwardPop, setForwardPop] = useState(null);

  const timelineRef = useRef(null);
  const timelineInnerRef = useRef(null);
  const infoBodyRef = useRef(null);
  const preserveScrollRef = useRef(null);
  const initialBottomRef = useRef(false);
  const pinBottomRef = useRef(false);
  const pendingAroundRef = useRef(null);
  const lastBottomScrollRef = useRef(0);
  const lastInfoFetchKeyRef = useRef('');
  const lastSendersFetchKeyRef = useRef('');
  const mediaReqSeqRef = useRef(0);
  const sendersReqSeqRef = useRef(0);
  const loadingMoreMediaRef = useRef(false);
  const loadingOlderRef = useRef(false);
  const loadingNewerRef = useRef(false);
  const activeRoomIdRef = useRef(roomId);
  activeRoomIdRef.current = roomId;

  const mediaSenderParam =
    mediaSender.mode === 'self'
      ? 'self'
      : mediaSender.mode === 'other'
      ? 'other'
      : mediaSender.mode === 'handle' && mediaSender.handle
      ? mediaSender.handle
      : null;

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
      const reqSeq = ++roomsReqSeqRef.current;
      loadingMoreRoomsRef.current = false;
      setLoadingMoreRooms(false);
      setRoomsMoreError(false);
      setLoadingRooms(true);
      try {
        const p = new URLSearchParams({ limit: String(ROOM_PAGE_SIZE) });
        if (roomFilter === 'pinned') p.set('pinned', '1');
        else if (roomFilter === 'group') p.set('kind', 'group');
        else if (roomFilter === 'biz') p.set('kind', 'biz');
        if (findQ.trim()) p.set('q', findQ.trim());

        const res = await apiJson(`/api/rooms?${p.toString()}`);
        if (!alive || reqSeq !== roomsReqSeqRef.current) return;
        const list = res.items || [];
        setRooms(list);
        setRoomTotal(typeof res.total === 'number' ? res.total : list.length);
        setRoomNextCursor(res.next_cursor || null);
        if (listScrollRef.current) listScrollRef.current.scrollTop = 0;

        if (findQ.trim()) {
          const dir = await apiJson(`/api/directory?q=${encodeURIComponent(findQ.trim())}&limit=12`);
          if (!alive || reqSeq !== roomsReqSeqRef.current) return;
          const roomIds = new Set(list.map((r) => r.room_id));
          setDirPeople((dir.people || []).filter((pe) => !pe.dm_room_id || !roomIds.has(pe.dm_room_id)));
        } else {
          setDirPeople([]);
        }
      } catch {
        if (alive && reqSeq === roomsReqSeqRef.current) {
          setRooms([]);
          setRoomNextCursor(null);
        }
      } finally {
        if (alive && reqSeq === roomsReqSeqRef.current) setLoadingRooms(false);
      }
    }, findQ ? 140 : 0);
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [roomFilter, findQ]);

  const loadMoreRooms = async () => {
    if (!roomNextCursor || loadingRooms || loadingMoreRoomsRef.current) return;
    const reqSeq = roomsReqSeqRef.current;
    loadingMoreRoomsRef.current = true;
    setLoadingMoreRooms(true);
    setRoomsMoreError(false);
    try {
      const p = new URLSearchParams({
        limit: String(ROOM_PAGE_SIZE),
        cursor: String(roomNextCursor),
      });
      if (roomFilter === 'pinned') p.set('pinned', '1');
      else if (roomFilter === 'group') p.set('kind', 'group');
      else if (roomFilter === 'biz') p.set('kind', 'biz');
      if (findQ.trim()) p.set('q', findQ.trim());

      const res = await apiJson(`/api/rooms?${p.toString()}`);
      if (reqSeq !== roomsReqSeqRef.current) return;
      const freshItems = res.items || [];
      setRooms((prev) => {
        const seen = new Set(prev.map((r) => r.room_id));
        const next = freshItems.filter((r) => !seen.has(r.room_id));
        return [...prev, ...next];
      });
      if (typeof res.total === 'number') setRoomTotal(res.total);
      setRoomNextCursor(res.next_cursor || null);
    } catch {
      if (reqSeq === roomsReqSeqRef.current) setRoomsMoreError(true);
    } finally {
      if (reqSeq === roomsReqSeqRef.current) {
        loadingMoreRoomsRef.current = false;
        setLoadingMoreRooms(false);
      }
    }
  };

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

  // Reset media sender filter and member search when switching rooms
  useEffect(() => {
    setMemberQ('');
    setMediaSender({ mode: 'all', handle: null, name: null, avatar: null });
    setMediaSenders([]);
    setLoadingMediaSenders(false);
    setMediaPage({ total: null, items: [], next_cursor: null });
    setMediaError(false);
    loadingMoreMediaRef.current = false;
    loadingOlderRef.current = false;
    loadingNewerRef.current = false;
    setLoadingMoreMedia(false);
    lastInfoFetchKeyRef.current = '';
    lastSendersFetchKeyRef.current = '';
  }, [roomId]);

  // Clear cached sender breakdown when switching between media tabs (image/video/file/link)
  useEffect(() => {
    setMediaSenders([]);
    lastSendersFetchKeyRef.current = '';
  }, [infoTab]);

  // Load media sender breakdown + total in parallel once per (roomId, infoTab), cached server-side
  useEffect(() => {
    if (!roomId || (!infoOpen && !infoDrawerOpen) || infoTab === 'members') return;
    if (loadingRooms && !activeRoom) return;
    if (!infoTabs.some((t) => t.value === infoTab)) return;
    const key = `${roomId}:${infoTab}`;
    if (lastSendersFetchKeyRef.current === key) return;
    lastSendersFetchKeyRef.current = key;
    const reqSeq = ++sendersReqSeqRef.current;
    let alive = true;
    setLoadingMediaSenders(true);
    apiJson(`/api/rooms/${encodeURIComponent(roomId)}/media/senders?kind=${infoTab}`)
      .then((res) => {
        if (!alive || reqSeq !== sendersReqSeqRef.current) return;
        setMediaSenders(Array.isArray(res?.senders) ? res.senders : []);
        setLoadingMediaSenders(false);
      })
      .catch(() => {
        if (!alive || reqSeq !== sendersReqSeqRef.current) return;
        lastSendersFetchKeyRef.current = '';
        setMediaSenders([]);
        setLoadingMediaSenders(false);
      });
    return () => {
      alive = false;
    };
  }, [roomId, infoTab, infoOpen, infoDrawerOpen, Boolean(activeRoom)]);

  // Load InfoPane content (members or media) once room metadata is ready, avoiding duplicate calls
  useEffect(() => {
    if (!roomId || (!infoOpen && !infoDrawerOpen)) return;
    if (loadingRooms && !activeRoom) return;
    if (!infoTabs.some((t) => t.value === infoTab)) return;
    const fetchKey =
      infoTab === 'members'
        ? `${roomId}:members`
        : `${roomId}:${infoTab}:${mediaSenderParam || 'all'}`;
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
      const reqSeq = ++mediaReqSeqRef.current;
      loadingMoreMediaRef.current = false;
      setLoadingMoreMedia(false);
      setLoadingMedia(true);
      setMediaError(false);
      setMediaPage({ total: null, items: [], next_cursor: null });
      if (infoBodyRef.current) infoBodyRef.current.scrollTop = 0;

      const p = new URLSearchParams({
        kind: infoTab,
        limit: String(MEDIA_PAGE_SIZE),
        count: '0',
      });
      if (mediaSenderParam) p.set('sender', mediaSenderParam);

      apiJson(`/api/rooms/${encodeURIComponent(roomId)}/media?${p.toString()}`)
        .then((mp) => {
          if (!alive || reqSeq !== mediaReqSeqRef.current) return;
          setMediaPage({
            total: typeof mp?.total === 'number' ? mp.total : null,
            items: mp?.items || [],
            next_cursor: mp?.next_cursor || null,
          });
          setLoadingMedia(false);
        })
        .catch(() => {
          if (!alive || reqSeq !== mediaReqSeqRef.current) return;
          lastInfoFetchKeyRef.current = '';
          setMediaPage({ total: null, items: [], next_cursor: null });
          setMediaError(true);
          setLoadingMedia(false);
        });
    }
    return () => {
      alive = false;
    };
  }, [roomId, infoTab, mediaSenderParam, infoOpen, infoDrawerOpen, Boolean(activeRoom)]);

  const loadMoreMedia = async () => {
    if (
      !roomId ||
      infoTab === 'members' ||
      !mediaPage.next_cursor ||
      loadingMedia ||
      loadingMoreMediaRef.current
    ) {
      return;
    }
    const reqSeq = mediaReqSeqRef.current;
    loadingMoreMediaRef.current = true;
    setLoadingMoreMedia(true);
    setMediaError(false);
    try {
      const p = new URLSearchParams({
        kind: infoTab,
        cursor: mediaPage.next_cursor,
        limit: String(MEDIA_PAGE_SIZE),
        count: '0',
      });
      if (mediaSenderParam) p.set('sender', mediaSenderParam);
      const more = await apiJson(
        `/api/rooms/${encodeURIComponent(roomId)}/media?${p.toString()}`
      );
      if (reqSeq !== mediaReqSeqRef.current) return;
      setMediaPage((prev) => {
        const keyOf = (x) =>
          `${x.message_id}:${x.blob_sha256 || x.thumb_sha256 || x.filename || x.link_title || ''}`;
        const seen = new Set(prev.items.map(keyOf));
        const fresh = (more?.items || []).filter((x) => {
          const k = keyOf(x);
          if (seen.has(k)) return false;
          seen.add(k);
          return true;
        });
        return {
          total: typeof more?.total === 'number' ? more.total : prev.total,
          items: [...prev.items, ...fresh],
          next_cursor: more?.next_cursor || null,
        };
      });
    } catch {
      if (reqSeq === mediaReqSeqRef.current) {
        setMediaError(true);
      }
    } finally {
      if (reqSeq === mediaReqSeqRef.current) {
        loadingMoreMediaRef.current = false;
        setLoadingMoreMedia(false);
      }
    }
  };

  const loadOlder = async () => {
    if (loadingOlderRef.current || loadingOlder || !hasOlder || !roomId || messages.length === 0) return;
    const reqRoom = roomId;
    const first = messages[0];
    loadingOlderRef.current = true;
    setLoadingOlder(true);
    const p = new URLSearchParams({
      limit: '50',
      before_ts: String(first.sent_ts),
      before_seq: String(first.sort_seq),
      before_id: String(first.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    try {
      const older = await apiJson(`/api/rooms/${encodeURIComponent(reqRoom)}/messages?${p.toString()}`);
      if (activeRoomIdRef.current !== reqRoom) return;
      if (!older || older.length === 0) {
        setHasOlder(false);
      } else {
        if (timelineRef.current) preserveScrollRef.current = timelineRef.current.scrollHeight;
        setMessages((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const uniqueOlder = older.filter((m) => !seen.has(m.id));
          return uniqueOlder.length ? [...uniqueOlder, ...prev] : prev;
        });
        if (older.length < 50) setHasOlder(false);
      }
    } finally {
      loadingOlderRef.current = false;
      if (activeRoomIdRef.current === reqRoom) setLoadingOlder(false);
    }
  };

  const loadNewer = async () => {
    if (loadingNewerRef.current || !hasNewer || !roomId || messages.length === 0) return;
    const reqRoom = roomId;
    const last = messages[messages.length - 1];
    loadingNewerRef.current = true;
    const p = new URLSearchParams({
      limit: '50',
      after_ts: String(last.sent_ts),
      after_seq: String(last.sort_seq),
      after_id: String(last.id),
    });
    if (senderFilter?.handle) p.set('sender', senderFilter.handle);
    try {
      const newer = await apiJson(`/api/rooms/${encodeURIComponent(reqRoom)}/messages?${p.toString()}`);
      if (activeRoomIdRef.current !== reqRoom) return;
      if (!newer || newer.length === 0) {
        setHasNewer(false);
      } else {
        setMessages((prev) => {
          const seen = new Set(prev.map((m) => m.id));
          const uniqueNewer = newer.filter((m) => !seen.has(m.id));
          return uniqueNewer.length ? [...prev, ...uniqueNewer] : prev;
        });
        if (newer.length < 50) setHasNewer(false);
      }
    } finally {
      loadingNewerRef.current = false;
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
    if (rid !== roomId) {
      setMemberQ('');
      setMediaSender({ mode: 'all', handle: null, name: null, avatar: null });
      setMediaSenders([]);
      setLoadingMediaSenders(false);
      setMediaPage({ total: null, items: [], next_cursor: null });
      setMediaError(false);
      loadingMoreMediaRef.current = false;
      setLoadingMoreMedia(false);
      lastInfoFetchKeyRef.current = '';
      lastSendersFetchKeyRef.current = '';
    }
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
              onClick={(e) =>
                setProfilePop({ handle: m.member_id, rect: e.currentTarget.getBoundingClientRect() })
              }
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

    if (loadingMedia && mediaPage.items.length === 0) {
      return <LoadingState />;
    }

    if (!mediaPage.items.length) {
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
      if (mediaError) {
        return (
          <div class="media-empty-filtered">
            <EmptyState text="加载失败" />
            <button
              type="button"
              class="btn btn-secondary btn-sm press"
              onClick={() => {
                lastInfoFetchKeyRef.current = '';
                setMediaError(false);
                setMediaSender((prev) => ({ ...prev }));
              }}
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
      typeof mediaPage.total === 'number'
        ? mediaPage.total
        : derivedSenderTotal != null
        ? derivedSenderTotal
        : !mediaPage.next_cursor
        ? mediaPage.items.length
        : null;
    const countLabel =
      effectiveTotal != null
        ? mediaSender.mode !== 'all' && allSenderTotal > 0
          ? `${effectiveTotal.toLocaleString('en-US')} / ${allSenderTotal.toLocaleString('en-US')} 项`
          : `共 ${effectiveTotal.toLocaleString('en-US')} 项`
        : '';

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
                  const openSha = isVideoTab ? (playable ? it.blob_sha256 : sha) : it.blob_sha256 || sha;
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
                  const isExternalLink = infoTab === 'link' && !it.article_id && Boolean(it.link_url);
                  const rawTitle = it.filename || stripLinkCardPrefix(it.link_title) || '链接';
                  const displayTitle =
                    infoTab === 'link' && !it.filename && rawTitle.includes(' — ')
                      ? rawTitle.slice(0, rawTitle.indexOf(' — ')).trim() || rawTitle
                      : rawTitle;
                  const linkHint = isExternalLink
                    ? it.link_source || extractUrlHost(it.link_url)
                    : '';
                  const inner = (
                    <>
                      {infoTab === 'link' ? (
                        <BookOpen size={16} style={{ flex: '0 0 auto' }} aria-hidden="true" />
                      ) : (
                        <FileText size={16} style={{ flex: '0 0 auto' }} aria-hidden="true" />
                      )}
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div class="truncate" style={{ fontSize: 'var(--fs-small)', fontWeight: 500, color: 'var(--ink)' }}>
                          {displayTitle}
                        </div>
                        <div class="mono subtle truncate" style={{ fontSize: 'var(--fs-micro)' }}>
                          {it.size_bytes != null ? `${fmtBytes(it.size_bytes)} · ` : ''}
                          {linkHint ? `${linkHint} · ` : ''}
                          {it.outgoing ? '我' : it.sender_name}
                        </div>
                      </div>
                      {isExternalLink && (
                        <ArrowUpRight size={14} class="subtle" style={{ flex: '0 0 auto' }} aria-hidden="true" />
                      )}
                    </>
                  );
                  if (isExternalLink || isArticleLink) {
                    return (
                      <div key={key} class="info-link-row">
                        {isExternalLink ? (
                          <a
                            href={it.link_url}
                            target="_blank"
                            rel="noopener noreferrer"
                            title={it.link_url}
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
                          onClick={() => openRoom(roomId, it.message_id)}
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
                      style={{ padding: '8px 10px', background: 'var(--card)', boxShadow: 'var(--ring-soft)' }}
                      onClick={() => openRoom(roomId, it.message_id)}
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
          hasMore={Boolean(mediaPage.next_cursor) && !loadingMedia}
          loading={loadingMoreMedia}
          error={mediaError}
          cursor={mediaPage.next_cursor}
          onLoadMore={loadMoreMedia}
          endText={
            mediaPage.items.length > 0
              ? `已加载全部 ${(effectiveTotal ?? mediaPage.items.length).toLocaleString('en-US')} 项`
              : ''
          }
        />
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
              <VirtualSlice
                items={rooms}
                scrollRef={listScrollRef}
                rowHeight={62}
                renderItem={(r, idx) => {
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
                }}
              />

              <InfiniteScrollFooter
                compact
                hasMore={Boolean(roomNextCursor) && !loadingRooms}
                loading={loadingMoreRooms}
                error={roomsMoreError}
                cursor={roomNextCursor}
                onLoadMore={loadMoreRooms}
                endText={
                  rooms.length > 0 && !findQ.trim()
                    ? `已加载全部 ${(roomTotal ?? rooms.length).toLocaleString('en-US')} 个会话`
                    : ''
                }
              />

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
            {infoTab === 'members' ? (
              renderMemberSearchBar()
            ) : (
              <MediaSenderFilter
                roomKind={activeKind}
                roomTitle={activeRoom?.title}
                value={mediaSender}
                onChange={setMediaSender}
                senders={mediaSenders}
                loading={loadingMediaSenders}
              />
            )}
          </div>
          <div ref={infoBodyRef} class="info-pane-body">
            {renderInfoBody()}
          </div>
        </aside>
      )}

      {/* Right: InfoPane Drawer (<=1180px) */}
      {roomId && infoDrawerOpen && (
        <Drawer title={activeRoom?.title || '会话信息'} width={340} onClose={() => setInfoDrawerOpen(false)}>
          <div class="info-drawer-top">
            <SegmentedControl
              ariaLabel="会话信息"
              value={infoTab}
              onChange={setInfoTab}
              items={infoTabs}
            />
            {infoTab === 'members' ? (
              renderMemberSearchBar()
            ) : (
              <MediaSenderFilter
                roomKind={activeKind}
                roomTitle={activeRoom?.title}
                value={mediaSender}
                onChange={setMediaSender}
                senders={mediaSenders}
                loading={loadingMediaSenders}
              />
            )}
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
