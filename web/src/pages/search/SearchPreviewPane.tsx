import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'preact/hooks';
import { X } from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  currencySymbol,
  fmtDate,
  fmtDuration,
  fmtFullDateTime,
  fmtMinorMoney,
  fmtMonthKey,
  fmtMonthLabel,
  fmtTime,
  isPlayableVideo,
  navigate,
  parseJsonSafe,
  qs,
  stripLinkCardPrefix,
} from '../../lib/api';
import { queryClient, useQuery } from '../../lib/query';
import type {
  ArticleDetailResponse,
  ArticleHit,
  BlobRefItem,
  ContactProfile,
  DirectoryPerson,
  DirectoryRoom,
  LedgerEntry,
  LightboxMedia,
  RoomMemberRow,
  RoomSummary,
  RoomsPageResponse,
  WebMessageRow,
  WebMomentMediaItem,
  WebMomentRow,
  WebSearchHit,
  WebTransferRow,
} from '../../lib/ui-types';
import { Avatar, LoadingState } from '../../components/Motion';

export type PreviewTarget =
  | { kind: 'msg'; id: string; hit: WebSearchHit }
  | { kind: 'img'; id: string; hit: WebSearchHit; sha: string }
  | { kind: 'person'; id: string; person: DirectoryPerson }
  | { kind: 'room'; id: string; room: DirectoryRoom }
  | { kind: 'art'; id: string; art: ArticleHit }
  | { kind: 'mom'; id: string; moment: WebMomentRow }
  | { kind: 'entry'; id: string; entry: LedgerEntry }
  | { kind: 'transfer'; id: string; transfer: WebTransferRow };

export interface SearchPreviewPaneProps {
  target: PreviewTarget | null;
  onClose: () => void;
  onOpenLightbox: (media: LightboxMedia) => void;
  roomAvatars?: Record<string, string | null>;
}

function getRoomMemberCount(room: DirectoryRoom): number {
  return (room as DirectoryRoom & { member_count?: number }).member_count ?? 0;
}

function fmtLedgerAmount(entry: LedgerEntry): string {
  if (entry.amount?.minor != null) {
    return fmtMinorMoney(
      Math.abs(entry.amount.minor),
      entry.amount.scale ?? 2,
      entry.amount.currency || 'CNY'
    );
  }
  const raw = entry.amount_formatted || '';
  if (/^[¥$€£]|^HK\$/.test(raw)) return raw;
  return `${currencySymbol(entry.amount?.currency || 'CNY')}${raw}`;
}

function isSystemMessage(m: WebMessageRow): boolean {
  return m.msg_type === 10000 || m.msg_type === 10002 || m.rich?.kind === 'system';
}

function getSystemMessageText(m: WebMessageRow): string {
  return ((m.rich?.kind === 'system' ? m.rich.text : m.text) || '').trim();
}

/** Format a readable single-bubble summary for non-text messages inside the context thread. */
function formatContextBubbleText(m: WebMessageRow): string {
  const rich = m.rich;
  const trimmedText = (m.text || '').trim();

  if (rich?.kind === 'transfer' || (m.msg_type === 49 && m.sub_type === 2000)) {
    const detail =
      rich?.kind === 'transfer'
        ? [rich.amount, rich.memo].filter(Boolean).join(' ')
        : '';
    return detail ? `[转账] ${detail}` : trimmedText || '[转账]';
  }
  if (
    rich?.kind === 'red_packet' ||
    (m.msg_type === 49 && (m.sub_type === 2001 || m.sub_type === 2003))
  ) {
    const isSplit = rich?.kind === 'red_packet' && rich.is_group_split;
    const label = isSplit ? '群收款' : '红包';
    const wish = rich?.kind === 'red_packet' ? rich.wish?.trim() : '';
    return wish ? `[${label}] ${wish}` : trimmedText || `[${label}]`;
  }
  if (
    rich?.kind === 'location' ||
    m.msg_type === 48 ||
    (m.msg_type === 49 && m.sub_type === 17)
  ) {
    const loc = rich?.kind === 'location' ? (rich.poi || rich.label || '').trim() : '';
    return loc ? `[位置] ${loc}` : trimmedText || '[位置]';
  }
  if (
    rich?.kind === 'contact_card' ||
    m.msg_type === 42 ||
    m.msg_type === 66 ||
    m.msg_type === 67
  ) {
    const nick = rich?.kind === 'contact_card' ? rich.nickname.trim() : '';
    return nick ? `[名片] ${nick}` : trimmedText || '[名片]';
  }
  if (rich?.kind === 'voip_call' || m.msg_type === 50) {
    const vt = rich?.kind === 'voip_call' ? rich.text.trim() : '';
    return vt ? `[通话] ${vt}` : trimmedText || '[通话]';
  }
  if (
    rich?.kind === 'channels' ||
    (m.msg_type === 49 && (m.sub_type === 51 || m.sub_type === 63))
  ) {
    const ct = rich?.kind === 'channels' ? (rich.title || rich.author || '').trim() : '';
    return ct ? `[视频号] ${ct}` : trimmedText || '[视频号]';
  }
  if (
    rich?.kind === 'mini_program' ||
    (m.msg_type === 49 && (m.sub_type === 33 || m.sub_type === 36))
  ) {
    const mt = rich?.kind === 'mini_program' ? (rich.title || rich.app_name || '').trim() : '';
    return mt ? `[小程序] ${mt}` : trimmedText || '[小程序]';
  }
  if (rich?.kind === 'music' || (m.msg_type === 49 && m.sub_type === 3)) {
    const mu =
      rich?.kind === 'music' ? [rich.title, rich.artist].filter(Boolean).join(' - ') : '';
    return mu ? `[音乐] ${mu}` : trimmedText || '[音乐]';
  }
  if (rich?.kind === 'announcement' || (m.msg_type === 49 && m.sub_type === 87)) {
    const ann = rich?.kind === 'announcement' ? rich.text.trim() : '';
    return ann ? `[群公告] ${ann}` : trimmedText || '[群公告]';
  }
  if (rich?.kind === 'gift' || (m.msg_type === 49 && m.sub_type === 124)) {
    const gt = rich?.kind === 'gift' ? rich.title.trim() : '';
    return gt ? `[微信礼物] ${gt}` : trimmedText || '[微信礼物]';
  }
  if (rich?.kind === 'sticker' || m.sticker_sha256 || m.msg_type === 47) {
    const cap = rich?.kind === 'sticker' ? rich.caption?.trim() : '';
    return cap ? `[表情] ${cap}` : '[表情]';
  }
  if (m.forwarded_json || (m.msg_type === 49 && m.sub_type === 19)) {
    const title = trimmedText.replace(/^\[(?:聊天记录|合并转发)\]\s*/, '');
    return title ? `[合并转发] ${title}` : '[合并转发]';
  }
  if (m.articles && m.articles.length > 0) {
    const title = (m.articles[0]?.title || '').trim();
    return title ? `[链接] ${title}` : '[链接]';
  }
  if (
    rich?.kind === 'link_card' ||
    (m.msg_type === 49 && [4, 5, 24, 44, 53, 68, 92, 135].includes(m.sub_type))
  ) {
    const title = (rich?.kind === 'link_card' ? rich.title : stripLinkCardPrefix(trimmedText)).trim();
    return title ? `[链接] ${title}` : '[链接]';
  }

  const atts = m.attachments || [];
  const fileAtt = atts.find((a) => a.role === 'file');
  if (fileAtt || (m.msg_type === 49 && m.sub_type === 6)) {
    const fname = (fileAtt?.filename || trimmedText.replace(/^\[文件\]\s*/, '')).trim();
    return fname ? `[文件] ${fname}` : '[文件]';
  }
  const voiceAtt = atts.find((a) => a.role === 'voice');
  if (voiceAtt || m.msg_type === 34) {
    const vtext = voiceAtt?.transcript_text?.trim();
    const dur = voiceAtt?.duration_ms ? fmtDuration(voiceAtt.duration_ms) : '';
    return vtext ? `[语音] ${vtext}` : dur ? `[语音] ${dur}` : '[语音]';
  }
  if (m.msg_type === 3 || atts.some((a) => a.role === 'image')) {
    return trimmedText || '[图片]';
  }
  if (m.msg_type === 43 || m.msg_type === 62 || atts.some((a) => a.role === 'video')) {
    return trimmedText || '[视频]';
  }

  return trimmedText || '[消息]';
}

function extractArticleParagraphs(safeHtml: string | null | undefined): string[] {
  if (!safeHtml) return [];
  try {
    const doc = new DOMParser().parseFromString(safeHtml, 'text/html');
    const paras: string[] = [];
    doc.querySelectorAll('p').forEach((p) => {
      const t = (p.textContent || '').trim();
      if (t && paras.length < 3) paras.push(t);
    });
    return paras;
  } catch {
    return [];
  }
}

export function SearchPreviewPane({
  target,
  onClose,
  onOpenLightbox,
  roomAvatars,
}: SearchPreviewPaneProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const [ctxRows, setCtxRows] = useState<WebMessageRow[] | null>(null);
  const [ctxSettledMsgId, setCtxSettledMsgId] = useState<number | null>(null);
  const [ctxLoadingMore, setCtxLoadingMore] = useState(false);
  const [ctxHasOlder, setCtxHasOlder] = useState(true);
  const [ctxHasNewer, setCtxHasNewer] = useState(true);
  const ctxRowsRef = useRef<WebMessageRow[] | null>(null);
  ctxRowsRef.current = ctxRows;
  const scrolledKeyRef = useRef<string | null>(null);

  const isMsgOrImg = target?.kind === 'msg' || target?.kind === 'img';
  const msgHit = isMsgOrImg ? target.hit : null;
  const imgSha = target?.kind === 'img' ? target.sha : null;

  // Additional detail queries for specific target kinds (declared before early return)
  const { data: blobRefs } = useQuery<BlobRefItem[]>(
    imgSha ? `/api/blobs/${encodeURIComponent(imgSha)}/refs` : null,
    (signal) => apiJson<BlobRefItem[]>(`/api/blobs/${encodeURIComponent(imgSha!)}/refs`, { signal }),
    { staleTimeMs: 60_000 }
  );

  const otherImageRefs = useMemo(
    () =>
      target?.kind === 'img' && blobRefs
        ? blobRefs.filter((r) => r.kind === 'message' && r.id !== target.hit.id && r.room_id)
        : [],
    [target, blobRefs]
  );

  const hasMissingRefAvatar = useMemo(
    () =>
      otherImageRefs.some((rf) => {
        const inlineAvatar = (rf as BlobRefItem & { room_avatar?: string | null }).room_avatar;
        if (inlineAvatar) return false;
        return Boolean(rf.room_id && !(roomAvatars && rf.room_id in roomAvatars));
      }),
    [otherImageRefs, roomAvatars]
  );

  const { data: roomsForAvatars } = useQuery<RoomsPageResponse>(
    hasMissingRefAvatar ? '/api/rooms?limit=200' : null,
    (signal) => apiJson<RoomsPageResponse>('/api/rooms?limit=200', { signal }),
    { staleTimeMs: 300_000 }
  );

  const resolvedRoomAvatars = useMemo(() => {
    const map: Record<string, string | null> = { ...(roomAvatars || {}) };
    if (roomsForAvatars?.items) {
      for (const r of roomsForAvatars.items) {
        if (r.avatar_sha256) map[r.room_id] = r.avatar_sha256;
      }
    }
    return map;
  }, [roomAvatars, roomsForAvatars]);

  const { data: personProfile } = useQuery<ContactProfile>(
    target?.kind === 'person'
      ? `/api/contacts/${encodeURIComponent(target.person.handle)}/profile`
      : null,
    (signal) =>
      apiJson<ContactProfile>(
        `/api/contacts/${encodeURIComponent(target!.kind === 'person' ? target!.person.handle : '')}/profile`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const { data: roomMembers } = useQuery<RoomMemberRow[]>(
    target?.kind === 'room' && target.room.kind === 'group'
      ? `/api/rooms/${encodeURIComponent(target.room.room_id)}/members`
      : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(
        `/api/rooms/${encodeURIComponent(target!.kind === 'room' ? target!.room.room_id : '')}/members`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const roomIdForSummary = target?.kind === 'room' ? target.room.room_id : null;
  const { data: roomSummaryResp, loading: roomSummaryLoading } = useQuery<RoomsPageResponse>(
    roomIdForSummary ? `/api/rooms${qs({ q: roomIdForSummary, limit: 20 })}` : null,
    (signal) =>
      apiJson<RoomsPageResponse>(`/api/rooms${qs({ q: roomIdForSummary!, limit: 20 })}`, {
        signal,
      }),
    { staleTimeMs: 60_000 }
  );

  const roomSummary: RoomSummary | null = useMemo(() => {
    if (!roomIdForSummary || !roomSummaryResp?.items) return null;
    return roomSummaryResp.items.find((r) => r.room_id === roomIdForSummary) || null;
  }, [roomIdForSummary, roomSummaryResp]);

  const needRoomContactProfile = Boolean(
    target?.kind === 'room' &&
      target.room.kind !== 'group' &&
      !roomSummaryLoading &&
      !roomSummary?.first_ts
  );

  const { data: roomContactProfile, loading: roomContactLoading } = useQuery<ContactProfile>(
    needRoomContactProfile
      ? `/api/contacts/${encodeURIComponent(target!.kind === 'room' ? target!.room.room_id : '')}/profile`
      : null,
    (signal) =>
      apiJson<ContactProfile>(
        `/api/contacts/${encodeURIComponent(target!.kind === 'room' ? target!.room.room_id : '')}/profile`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const { data: artDetail } = useQuery<ArticleDetailResponse>(
    target?.kind === 'art' ? `/api/articles/${target.art.id}` : null,
    (signal) =>
      apiJson<ArticleDetailResponse>(
        `/api/articles/${target!.kind === 'art' ? target!.art.id : 0}`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  // Fetch +/-20 message context window for msg/img preview without flashing empty state
  useEffect(() => {
    if (!msgHit) {
      setCtxRows(null);
      setCtxSettledMsgId(null);
      scrolledKeyRef.current = null;
      return;
    }
    const curRows = ctxRowsRef.current;
    const hitIdx =
      curRows && curRows.length > 0 && curRows[0].room_id === msgHit.room_id
        ? curRows.findIndex((r) => r.id === msgHit.id)
        : -1;

    // Fast path: same room and target message already present in loaded context window
    if (hitIdx >= 0) {
      setCtxSettledMsgId(msgHit.id);
      if (hitIdx >= 4 && hitIdx <= curRows!.length - 5) {
        return;
      }
    }

    const ctxUrl = `/api/messages/${msgHit.id}/context?before=20&after=20`;
    const applyCtxRows = (rows: WebMessageRow[]) => {
      const prev = ctxRowsRef.current;
      const sameWindow =
        prev &&
        prev.length === rows.length &&
        (rows.length === 0 ||
          (prev[0]?.id === rows[0]?.id && prev[prev.length - 1]?.id === rows[rows.length - 1]?.id));
      if (!sameWindow) {
        scrolledKeyRef.current = null;
        setCtxRows(rows);
      }
      setCtxHasOlder(true);
      setCtxHasNewer(true);
      setCtxSettledMsgId(msgHit.id);
    };

    const cached = queryClient.get<WebMessageRow[]>(ctxUrl, 60_000);
    if (cached) {
      applyCtxRows(Array.isArray(cached) ? cached : []);
      return;
    }

    let alive = true;
    const ctrl = new AbortController();
    queryClient
      .fetch<WebMessageRow[]>(
        ctxUrl,
        (signal) => apiJson<WebMessageRow[]>(ctxUrl, { signal }),
        { staleTimeMs: 60_000, signal: ctrl.signal }
      )
      .then((rows) => {
        if (!alive) return;
        applyCtxRows(Array.isArray(rows) ? rows : []);
      })
      .catch(() => {
        if (!alive) return;
        if (hitIdx < 0) {
          scrolledKeyRef.current = null;
          setCtxRows([]);
        }
        setCtxSettledMsgId(msgHit.id);
      });
    return () => {
      alive = false;
      ctrl.abort();
    };
  }, [msgHit?.id, msgHit?.room_id]);

  const hasTargetInCtx = Boolean(
    msgHit && ctxRows && ctxRows.some((r) => r.id === msgHit.id)
  );
  const scrollKey = target
    ? isMsgOrImg
      ? `${target.id}:${otherImageRefs.length}`
      : target.id
    : null;

  // Keep the highlighted message anchored ~96px from top once its context (and any cross-room refs) load
  useLayoutEffect(() => {
    const sc = scrRef.current;
    if (!sc || !target || !scrollKey) return;
    if (scrolledKeyRef.current === scrollKey) return;
    if (isMsgOrImg) {
      if (!ctxRows) return;
      if (!hasTargetInCtx && ctxSettledMsgId !== target.hit.id) return;
      const el = sc.querySelector<HTMLElement>('.cx.on');
      scrolledKeyRef.current = scrollKey;
      if (el) {
        const nextTop =
          sc.scrollTop + (el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 96);
        sc.scrollTop = Math.max(0, nextTop);
      } else {
        sc.scrollTop = 0;
      }
    } else {
      scrolledKeyRef.current = scrollKey;
      sc.scrollTop = 0;
    }
  }, [
    scrollKey,
    isMsgOrImg,
    ctxRows,
    hasTargetInCtx,
    ctxSettledMsgId,
    msgHit?.id,
    otherImageRefs.length,
  ]);

  const loadMoreContext = useCallback(
    async (dir: 'older' | 'newer') => {
      if (!msgHit || !ctxRows || ctxRows.length === 0 || ctxLoadingMore) return;
      if (ctxRows[0].room_id !== msgHit.room_id) return;
      if (dir === 'older' && !ctxHasOlder) return;
      if (dir === 'newer' && !ctxHasNewer) return;
      setCtxLoadingMore(true);
      const sc = scrRef.current;
      const prevHeight = sc?.scrollHeight ?? 0;
      const prevTop = sc?.scrollTop ?? 0;
      try {
        const edge = dir === 'older' ? ctxRows[0] : ctxRows[ctxRows.length - 1];
        const params =
          dir === 'older'
            ? { before_ts: edge.sent_ts, before_seq: edge.sort_seq, before_id: edge.id, limit: 20 }
            : { after_ts: edge.sent_ts, after_seq: edge.sort_seq, after_id: edge.id, limit: 20 };
        const more = await apiJson<WebMessageRow[]>(
          `/api/rooms/${encodeURIComponent(msgHit.room_id)}/messages${qs(params)}`
        );
        if (!more.length) {
          if (dir === 'older') setCtxHasOlder(false);
          else setCtxHasNewer(false);
          return;
        }
        setCtxRows((prev) => {
          if (!prev) return prev;
          const seen = new Set(prev.map((r) => r.id));
          const fresh = more.filter((r) => !seen.has(r.id));
          return dir === 'older' ? [...fresh, ...prev] : [...prev, ...fresh];
        });
        if (dir === 'older' && sc) {
          requestAnimationFrame(() => {
            sc.scrollTop = prevTop + (sc.scrollHeight - prevHeight);
          });
        }
      } finally {
        setCtxLoadingMore(false);
      }
    },
    [msgHit, ctxRows, ctxLoadingMore, ctxHasOlder, ctxHasNewer]
  );

  const handleCtxScroll = () => {
    const sc = scrRef.current;
    if (!sc || !isMsgOrImg || ctxLoadingMore) return;
    if (sc.scrollTop < 80 && ctxHasOlder) void loadMoreContext('older');
    else if (sc.scrollHeight - sc.scrollTop - sc.clientHeight < 120 && ctxHasNewer) {
      void loadMoreContext('newer');
    }
  };

  if (!target) {
    return <aside class="sheet side wide keep none" aria-label="预览" />;
  }

  // Header metadata + primary open action
  let headerTitle = '';
  let headerSub = '';
  let openLabel = '打开会话';
  let onOpen = () => {};

  if (target.kind === 'msg' || target.kind === 'img') {
    headerTitle = target.hit.room_title || target.hit.room_id;
    headerSub = fmtFullDateTime(target.hit.sent_ts, { compactThisYear: true });
    openLabel = '打开会话';
    onOpen = () =>
      navigate(`/chat/${encodeURIComponent(target.hit.room_id)}?around=${target.hit.id}`);
  } else if (target.kind === 'person') {
    headerTitle = target.person.display_name;
    headerSub = '联系人';
    openLabel = '打开会话';
    const destRoom =
      target.person.dm_room_id || personProfile?.dm_room_id || personProfile?.shared_rooms?.[0]?.[0];
    onOpen = () => {
      if (destRoom) navigate(`/chat/${encodeURIComponent(destRoom)}`);
      else navigate(`/search${qs({ sender: target.person.handle })}`);
    };
  } else if (target.kind === 'room') {
    headerTitle = target.room.title;
    const memberCount =
      roomMembers?.length || roomSummary?.member_count || getRoomMemberCount(target.room);
    headerSub =
      target.room.kind === 'group'
        ? memberCount > 0
          ? `${memberCount} 人`
          : '群聊'
        : target.room.kind === 'biz'
          ? '公众号'
          : '会话';
    openLabel = '打开会话';
    onOpen = () => navigate(`/chat/${encodeURIComponent(target.room.room_id)}`);
  } else if (target.kind === 'art') {
    headerTitle = target.art.title || '未命名文章';
    headerSub = [
      target.art.publisher_name || '',
      target.art.published_ts ? fmtDate(target.art.published_ts) : '',
    ]
      .filter(Boolean)
      .join(' ');
    openLabel = '阅读';
    onOpen = () => navigate(`/articles/${target.art.id}`);
  } else if (target.kind === 'mom') {
    headerTitle = target.moment.author_name || target.moment.author;
    headerSub = fmtFullDateTime(target.moment.posted_ts, { compactThisYear: true });
    openLabel = '打开朋友圈';
    onOpen = () => navigate(`/moments?around=${target.moment.id}`);
  } else if (target.kind === 'entry') {
    headerTitle = target.entry.counterparty || '账单记录';
    headerSub = fmtFullDateTime(target.entry.occurred_at, { compactThisYear: true });
    openLabel = '打开账单';
    const ym = fmtMonthKey(target.entry.occurred_at);
    onOpen = () => navigate(`/ledger${qs({ month: ym, highlight: String(target.entry.id) })}`);
  } else if (target.kind === 'transfer') {
    headerTitle = target.transfer.counterpart_name || target.transfer.room_title || '转账';
    headerSub = fmtFullDateTime(target.transfer.begin_ts, { compactThisYear: true });
    openLabel = target.transfer.room_id ? '打开会话' : '打开账单';
    onOpen = () => {
      if (target.transfer.room_id && target.transfer.message_id) {
        navigate(
          `/chat/${encodeURIComponent(target.transfer.room_id)}?around=${target.transfer.message_id}`
        );
      } else {
        navigate(
          target.transfer.kind === 'red_envelope' ? '/ledger/red-packets' : '/ledger/transfers'
        );
      }
    };
  }

  const visibleCtxRows = ctxRows
    ? ctxRows.filter((m) => !isSystemMessage(m) || Boolean(getSystemMessageText(m)))
    : null;

  const roomFirstTs = roomSummary?.first_ts || roomContactProfile?.first_ts || null;
  const roomOwnerRow =
    roomMembers?.find((m) => m.is_owner) ||
    (roomSummary?.owner
      ? roomMembers?.find((m) => m.member_id === roomSummary.owner)
      : undefined);
  const roomOwnerName = roomOwnerRow?.display_name || roomSummary?.owner || null;
  const roomSignature = roomSummary?.signature || roomContactProfile?.signature || null;
  const artParagraphs =
    target.kind === 'art' ? extractArticleParagraphs(artDetail?.safe_html) : [];

  return (
    <aside class="sheet side wide keep" aria-label="预览">
      <div class="row" style={{ padding: '14px 20px 10px', gap: '10px' }}>
        <span class="grow">
          <b
            class="truncate"
            style={{
              display: 'block',
              fontWeight: 600,
              fontSize: '15.5px',
              color: 'var(--ink)',
              lineHeight: 1.35,
            }}
          >
            {headerTitle}
          </b>
          <span class="mono micro truncate" style={{ display: 'block' }}>
            {headerSub}
          </span>
        </span>
        <button type="button" class="btn btn-primary" onClick={onOpen}>
          {openLabel}
        </button>
        <button
          type="button"
          class="icon-btn xbtn"
          aria-label="关闭预览"
          onClick={onClose}
        >
          <X size={18} strokeWidth={1.6} aria-hidden="true" />
        </button>
      </div>

      <div
        ref={scrRef}
        class="scr"
        style={{ padding: '4px 16px 24px' }}
        onScroll={handleCtxScroll}
      >
        {/* Message / Image Context Thread */}
        {isMsgOrImg && (
          <>
            {otherImageRefs.length > 0 && (
              <div style={{ marginBottom: '14px' }}>
                <h3 style={{ marginTop: '4px' }}>这张图还出现在</h3>
                {otherImageRefs.slice(0, 6).map((rf) => {
                  const refAvatar =
                    (rf as BlobRefItem & { room_avatar?: string | null }).room_avatar ||
                    (rf.room_id ? resolvedRoomAvatars[rf.room_id] : null) ||
                    null;
                  return (
                    <button
                      key={`${rf.kind}-${rf.id}`}
                      type="button"
                      class="pr"
                      onClick={() =>
                        rf.room_id &&
                        navigate(`/chat/${encodeURIComponent(rf.room_id)}?around=${rf.id}`)
                      }
                    >
                      <Avatar
                        id={rf.room_id || rf.id}
                        name={rf.room_title || rf.sender_name}
                        sha256={refAvatar}
                        size={28}
                      />
                      <span class="grow truncate">{rf.room_title || rf.sender_name}</span>
                      <span class="mono micro">{fmtDate(rf.ts)}</span>
                    </button>
                  );
                })}
              </div>
            )}

            {visibleCtxRows === null ? (
              <LoadingState text="载入上下文…" />
            ) : (
              visibleCtxRows.map((m, idx) => {
                const prev = visibleCtxRows[idx - 1];
                const showDay = prev
                  ? fmtDate(prev.sent_ts) !== fmtDate(m.sent_ts)
                  : fmtDate(m.sent_ts) !== fmtDate(target.hit.sent_ts);

                if (isSystemMessage(m)) {
                  return (
                    <div key={m.id}>
                      {showDay && <p class="sys">{fmtDate(m.sent_ts)}</p>}
                      <p class="sys">{getSystemMessageText(m)}</p>
                    </div>
                  );
                }

                const isTarget = m.id === target.hit.id;
                const isForwardMsg =
                  m.msg_type === 49 && m.sub_type === 19 && Boolean(m.forwarded_json);
                const mediaAtts = isForwardMsg
                  ? []
                  : (m.attachments || []).filter(
                      (a) =>
                        (a.role === 'image' || a.role === 'video') &&
                        (a.thumb_sha256 || a.blob_sha256)
                    );
                const firstOcr = isTarget ? mediaAtts.find((a) => a.ocr_text)?.ocr_text : null;
                const liveVideo = (m.attachments || []).find(
                  (x) => x.role === 'live_video' || x.slot === 'main_live_video'
                );
                const recalledBubStyle = m.recalled
                  ? {
                      textDecoration: 'line-through',
                      color: 'var(--subtle)',
                      background: 'none',
                      boxShadow: isTarget
                        ? 'inset 0 0 0 1px var(--hair), 0 0 0 2px var(--bg), 0 0 0 4px var(--jade)'
                        : 'inset 0 0 0 1px var(--hair)',
                    }
                  : undefined;

                return (
                  <div key={m.id}>
                    {showDay && <p class="sys">{fmtDate(m.sent_ts)}</p>}
                    <div class={`cx ${m.outgoing ? 'me' : ''} ${isTarget ? 'on' : ''}`}>
                      {!m.outgoing && (
                        <Avatar
                          id={m.sender}
                          name={m.sender_name || m.sender}
                          sha256={m.sender_avatar}
                          size={28}
                        />
                      )}
                      <div class="cxb">
                        <p class="micro">
                          {m.outgoing ? '' : `${m.sender_name || m.sender} `}
                          {fmtTime(m.sent_ts)}
                        </p>
                        {mediaAtts.length > 0 ? (
                          <>
                            <div class={`cxp ${mediaAtts.length > 1 ? 'm' : ''}`}>
                              {mediaAtts.map((a) => {
                                const isVideo = a.role === 'video';
                                const playable = isVideo && isPlayableVideo(a);
                                const thumbSha = a.thumb_sha256 || a.blob_sha256!;
                                const openSha = isVideo
                                  ? playable
                                    ? a.blob_sha256!
                                    : thumbSha
                                  : a.blob_sha256 || a.thumb_sha256!;
                                const ratio =
                                  a.width && a.height && a.width > 0 && a.height > 0
                                    ? a.width / a.height
                                    : 1.4;
                                return (
                                  <img
                                    key={a.slot}
                                    src={blobUrl(thumbSha, { thumb: 480 })}
                                    alt=""
                                    style={{
                                      width:
                                        mediaAtts.length > 1
                                          ? '78px'
                                          : ratio < 1
                                            ? '170px'
                                            : '250px',
                                      aspectRatio: mediaAtts.length > 1 ? '1' : String(ratio),
                                      cursor: 'zoom-in',
                                    }}
                                    onClick={(e) =>
                                      isVideo
                                        ? onOpenLightbox({
                                            sha256: openSha,
                                            thumbSha256:
                                              a.thumb_sha256 ||
                                              (!playable ? a.blob_sha256 : null),
                                            kind: 'video',
                                            coverOnly: !playable,
                                            notice: playable
                                              ? undefined
                                              : '视频没有存下来，只有封面',
                                            durationMs: a.duration_ms,
                                            roomId: m.room_id,
                                            messageId: m.id,
                                            senderName: m.sender_name,
                                            senderAvatar: m.sender_avatar,
                                            sentTs: m.sent_ts,
                                            width: a.width,
                                            height: a.height,
                                            originRect: e.currentTarget.getBoundingClientRect(),
                                          })
                                        : onOpenLightbox({
                                            sha256: openSha,
                                            thumbSha256: a.thumb_sha256,
                                            liveVideoSha256: liveVideo?.blob_sha256 || null,
                                            kind: 'image',
                                            roomId: m.room_id,
                                            messageId: m.id,
                                            senderName: m.sender_name,
                                            senderAvatar: m.sender_avatar,
                                            sentTs: m.sent_ts,
                                            width: a.width,
                                            height: a.height,
                                            originRect: e.currentTarget.getBoundingClientRect(),
                                          })
                                    }
                                  />
                                );
                              })}
                            </div>
                            {firstOcr && <p class="octx">{firstOcr}</p>}
                          </>
                        ) : (
                          <p class="bub" style={recalledBubStyle}>
                            {formatContextBubbleText(m)}
                          </p>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })
            )}
          </>
        )}

        {/* Person Profile Preview */}
        {target.kind === 'person' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {personProfile?.nickname && (
              <>
                <dt>昵称</dt>
                <dd>{personProfile.nickname}</dd>
              </>
            )}
            {(personProfile?.alias_id || target.person.handle) && (
              <>
                <dt>微信号</dt>
                <dd>{personProfile?.alias_id || target.person.handle}</dd>
              </>
            )}
            {personProfile?.region && (
              <>
                <dt>地区</dt>
                <dd>{personProfile.region}</dd>
              </>
            )}
            {personProfile?.signature && (
              <>
                <dt>签名</dt>
                <dd>{personProfile.signature}</dd>
              </>
            )}
            {personProfile?.labels_json &&
              parseJsonSafe<string[]>(personProfile.labels_json, []).length > 0 && (
                <>
                  <dt>标签</dt>
                  <dd>{parseJsonSafe<string[]>(personProfile.labels_json, []).join('、')}</dd>
                </>
              )}
            {personProfile?.shared_rooms && personProfile.shared_rooms.length > 0 && (
              <>
                <dt>共同群聊</dt>
                <dd>{personProfile.shared_rooms.map(([, title]) => title).join('、')}</dd>
              </>
            )}
          </dl>
        )}

        {/* Room / Group / Official Account Preview */}
        {target.kind === 'room' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {target.room.kind === 'group' && roomOwnerName && (
              <>
                <dt>群主</dt>
                <dd>{roomOwnerName}</dd>
              </>
            )}
            {target.room.kind === 'group' && roomMembers && roomMembers.length > 0 && (
              <>
                <dt>成员</dt>
                <dd>
                  {roomMembers
                    .slice(0, 18)
                    .map((m) => m.display_name)
                    .join('、')}
                  {roomMembers.length > 18 ? ` 等 ${roomMembers.length} 人` : ''}
                </dd>
              </>
            )}
            {roomFirstTs && roomFirstTs > 0 ? (
              <>
                <dt>最早一条</dt>
                <dd>{fmtMonthLabel(fmtMonthKey(roomFirstTs))}</dd>
              </>
            ) : target.room.kind !== 'group' && !roomSummaryLoading && !roomContactLoading ? (
              roomSignature ? (
                <>
                  <dt>简介</dt>
                  <dd>{roomSignature}</dd>
                </>
              ) : roomContactProfile?.alias_id ? (
                <>
                  <dt>微信号</dt>
                  <dd>{roomContactProfile.alias_id}</dd>
                </>
              ) : (
                <>
                  <dt>最早一条</dt>
                  <dd>暂无消息</dd>
                </>
              )
            ) : null}
          </dl>
        )}

        {/* Article Preview */}
        {target.kind === 'art' && (
          <>
            {target.art.cover_sha256 && (
              <img
                src={blobUrl(target.art.cover_sha256, { thumb: 800 })}
                alt=""
                style={{
                  display: 'block',
                  width: 'calc(100% - 8px)',
                  maxHeight: '420px',
                  objectFit: 'cover',
                  borderRadius: '8px',
                  margin: '0 4px 14px',
                }}
              />
            )}
            <div style={{ padding: '0 4px', fontSize: '14.5px', lineHeight: 1.8, color: 'var(--ink-2)' }}>
              {artParagraphs.length > 0 ? (
                artParagraphs.map((p, i) => (
                  <p key={i} style={{ marginBottom: '10px' }}>
                    {p}
                  </p>
                ))
              ) : target.art.snippets?.length ? (
                target.art.snippets.slice(0, 3).map((sn, i) => (
                  <p key={i} style={{ marginBottom: '10px' }}>
                    {sn.text}
                  </p>
                ))
              ) : (
                <p class="meta">点击「阅读」查看全文</p>
              )}
            </div>
          </>
        )}

        {/* Moment Preview */}
        {target.kind === 'mom' && (() => {
          const media = parseJsonSafe<WebMomentMediaItem[]>(target.moment.media_json, []);
          const firstSha = media[0]?.blob_sha256 || media[0]?.thumb_sha256 || null;
          return (
            <>
              {firstSha && (
                <img
                  src={blobUrl(firstSha, { thumb: 800 })}
                  alt=""
                  style={{
                    width: 'calc(100% - 8px)',
                    maxHeight: '340px',
                    objectFit: 'cover',
                    borderRadius: '8px',
                    margin: '0 4px 14px',
                    cursor: 'zoom-in',
                  }}
                  onClick={(e) =>
                    onOpenLightbox({
                      sha256: media[0]?.blob_sha256 || firstSha,
                      kind: 'image',
                      senderName: target.moment.author_name,
                      senderAvatar: target.moment.author_avatar,
                      sentTs: target.moment.posted_ts,
                      originRect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                />
              )}
              <div style={{ padding: '0 4px', fontSize: '14.5px', lineHeight: 1.75, color: 'var(--ink-2)' }}>
                {target.moment.text && <p style={{ marginBottom: '10px', whiteSpace: 'pre-wrap' }}>{target.moment.text}</p>}
                {(target.moment.comments_resolved || []).map((c, i) => (
                  <p key={i} style={{ marginBottom: '6px', fontSize: '13.5px', color: 'var(--subtle)' }}>
                    <b style={{ color: 'var(--name)', fontWeight: 500 }}>{c.name}</b>
                    {c.reply_to_name ? ` 回复 ${c.reply_to_name}` : ''}：{c.content}
                  </p>
                ))}
              </div>
            </>
          );
        })()}

        {/* Ledger Entry Preview */}
        {target.kind === 'entry' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            <dt>金额</dt>
            <dd class="mono">{fmtLedgerAmount(target.entry)}</dd>
            {target.entry.category && (
              <>
                <dt>分类</dt>
                <dd>{target.entry.category}</dd>
              </>
            )}
            <dt>类型</dt>
            <dd>
              {target.entry.tx_kind === 'expense'
                ? '支出'
                : target.entry.tx_kind === 'income'
                  ? '收入'
                  : target.entry.tx_kind === 'refund'
                    ? '退款'
                    : target.entry.tx_kind}
            </dd>
            <dt>来源</dt>
            <dd>{target.entry.source === 'statement' ? '账单文件' : '微信记录'}</dd>
          </dl>
        )}

        {/* Transfer / Red Packet Preview */}
        {target.kind === 'transfer' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {target.transfer.amount && (
              <>
                <dt>金额</dt>
                <dd class="mono">{target.transfer.amount}</dd>
              </>
            )}
            {target.transfer.memo && (
              <>
                <dt>备注</dt>
                <dd>{target.transfer.memo}</dd>
              </>
            )}
            {target.transfer.status_text && (
              <>
                <dt>状态</dt>
                <dd>{target.transfer.status_text}</dd>
              </>
            )}
            {target.transfer.room_title && (
              <>
                <dt>会话</dt>
                <dd>{target.transfer.room_title}</dd>
              </>
            )}
          </dl>
        )}
      </div>
    </aside>
  );
}
