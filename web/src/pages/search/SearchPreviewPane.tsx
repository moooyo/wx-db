import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Button, Surface } from '../../glass/ui';
import { glide } from '../../hooks/useGlide';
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
  safeHttpUrl,
  stripLinkCardPrefix,
  subscribeReconnect,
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
  SolitaireRow,
  WebMessageRow,
  WebMomentMediaItem,
  WebMomentRow,
  WebSearchHit,
  WebTransferRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Common';
import { Skeleton } from '../../components/Skeleton';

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
  nar: boolean;
  onClose: () => void;
  onOpenViewer: (media: LightboxMedia) => void;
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

function formatContextBubbleText(m: WebMessageRow): string {
  const rich = m.rich;
  const trimmedText = (m.text || '').trim();

  if (rich?.kind === 'transfer' || (m.msg_type === 49 && m.sub_type === 2000)) {
    const detail =
      rich?.kind === 'transfer' ? [rich.amount, rich.memo].filter(Boolean).join(' ') : '';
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
    const title = (
      rich?.kind === 'link_card' ? rich.title : stripLinkCardPrefix(trimmedText)
    ).trim();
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
  nar,
  onClose,
  onOpenViewer,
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
  const ctxLoadingMoreRef = useRef(false);
  const ctxRetryAfterRef = useRef<{ older: number; newer: number }>({ older: 0, newer: 0 });
  const scrolledRef = useRef<{ key: string; group: string } | null>(null);

  useEffect(
    () =>
      subscribeReconnect(() => {
        ctxRetryAfterRef.current = { older: 0, newer: 0 };
      }),
    []
  );

  const isMsgOrImg = target?.kind === 'msg' || target?.kind === 'img';
  const msgHit = isMsgOrImg ? target.hit : null;
  const imgSha = target?.kind === 'img' ? target.sha : null;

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

  const isGroupRoom = target?.kind === 'room' && target.room.kind === 'group';
  const { data: roomMembers } = useQuery<RoomMemberRow[]>(
    isGroupRoom ? `/api/rooms/${encodeURIComponent(target.room.room_id)}/members` : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(
        `/api/rooms/${encodeURIComponent(target!.kind === 'room' ? target!.room.room_id : '')}/members`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const { data: roomSolitaireData } = useQuery<SolitaireRow[] | { items?: SolitaireRow[] }>(
    isGroupRoom ? `/api/solitaires${qs({ room: target.room.room_id, limit: 1 })}` : null,
    (signal) =>
      apiJson<SolitaireRow[] | { items?: SolitaireRow[] }>(
        `/api/solitaires${qs({
          room: target!.kind === 'room' ? target!.room.room_id : '',
          limit: 1,
        })}`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const latestSolitaire = useMemo(() => {
    const list = Array.isArray(roomSolitaireData)
      ? roomSolitaireData
      : roomSolitaireData?.items || [];
    return list[0] || null;
  }, [roomSolitaireData]);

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

  useEffect(() => {
    ctxRetryAfterRef.current = { older: 0, newer: 0 };
    if (!msgHit) {
      setCtxRows(null);
      setCtxSettledMsgId(null);
      scrolledRef.current = null;
      return;
    }
    const curRows = ctxRowsRef.current;
    const hitIdx =
      curRows && curRows.length > 0 && curRows[0].room_id === msgHit.room_id
        ? curRows.findIndex((r) => r.id === msgHit.id)
        : -1;

    if (hitIdx >= 0) {
      setCtxSettledMsgId(msgHit.id);
      if (hitIdx >= 4 && hitIdx <= curRows!.length - 5) return;
    }

    const ctxUrl = `/api/messages/${msgHit.id}/context?before=20&after=20`;
    const applyCtxRows = (rows: WebMessageRow[]) => {
      const prev = ctxRowsRef.current;
      const sameWindow =
        prev &&
        prev.length === rows.length &&
        (rows.length === 0
          ? prev.length === 0
          : prev[0]?.room_id === rows[0]?.room_id &&
            prev[0]?.id === rows[0]?.id &&
            prev[prev.length - 1]?.id === rows[rows.length - 1]?.id);
      if (!sameWindow) {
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

    // Clear stale rows from a different room/window so the loading skeleton displays immediately.
    if (hitIdx < 0) {
      setCtxRows(null);
      setCtxSettledMsgId(null);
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
        if (hitIdx < 0) setCtxRows([]);
        setCtxSettledMsgId(msgHit.id);
      });
    return () => {
      alive = false;
      ctrl.abort();
    };
  }, [msgHit?.id, msgHit?.room_id]);

  const ctxMatchesRoom = Boolean(
    msgHit &&
      ctxRows &&
      (ctxRows.length === 0
        ? ctxSettledMsgId === msgHit.id
        : ctxRows[0].room_id === msgHit.room_id)
  );
  const hasTargetInCtx = Boolean(
    ctxMatchesRoom && msgHit && ctxRows && ctxRows.some((r) => r.id === msgHit.id)
  );
  const scrollKey = target
    ? isMsgOrImg
      ? `${target.id}:${otherImageRefs.length}`
      : target.id
    : null;
  const scrollGroup = msgHit ? msgHit.room_id : target?.id || '';

  useLayoutEffect(() => {
    const sc = scrRef.current;
    if (!sc || !target || !scrollKey) return;
    const prev = scrolledRef.current;
    if (prev && prev.key === scrollKey) return;
    if (isMsgOrImg) {
      if (!ctxMatchesRoom || !ctxRows) return;
      if (!hasTargetInCtx && ctxSettledMsgId !== target.hit.id) return;
      const getEl = () => sc.querySelector<HTMLElement>('.cx.on');
      const el = getEl();
      scrolledRef.current = { key: scrollKey, group: scrollGroup };
      if (!el) {
        sc.scrollTop = 0;
        return;
      }
      if (prev && prev.group === scrollGroup) {
        glide(sc, getEl, 96);
      } else {
        sc.scrollTop = 0;
        sc.scrollTop = Math.max(
          0,
          el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 96
        );
      }
    } else {
      scrolledRef.current = { key: scrollKey, group: scrollGroup };
      sc.scrollTop = 0;
    }
  }, [
    scrollKey,
    scrollGroup,
    isMsgOrImg,
    ctxMatchesRoom,
    ctxRows,
    hasTargetInCtx,
    ctxSettledMsgId,
    msgHit?.id,
    otherImageRefs.length,
  ]);

  const loadMoreContext = useCallback(
    async (dir: 'older' | 'newer') => {
      if (!msgHit || !ctxRows || ctxRows.length === 0 || ctxLoadingMore || ctxLoadingMoreRef.current) {
        return;
      }
      if (ctxRows[0].room_id !== msgHit.room_id) return;
      if (dir === 'older' && !ctxHasOlder) return;
      if (dir === 'newer' && !ctxHasNewer) return;
      if (Date.now() < ctxRetryAfterRef.current[dir]) return;
      const roomId = msgHit.room_id;
      ctxLoadingMoreRef.current = true;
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
          `/api/rooms/${encodeURIComponent(roomId)}/messages${qs(params)}`
        );
        ctxRetryAfterRef.current[dir] = 0;
        if (!more.length) {
          if (dir === 'older') setCtxHasOlder(false);
          else setCtxHasNewer(false);
          return;
        }
        setCtxRows((prev) => {
          if (!prev || prev.length === 0 || prev[0].room_id !== roomId) return prev;
          const seen = new Set(prev.map((r) => r.id));
          const fresh = more.filter((r) => !seen.has(r.id));
          return dir === 'older' ? [...fresh, ...prev] : [...prev, ...fresh];
        });
        if (dir === 'older' && sc) {
          requestAnimationFrame(() => {
            sc.scrollTop = prevTop + (sc.scrollHeight - prevHeight);
          });
        }
      } catch {
        // Back off briefly per direction so offline scrolling stops spamming failed requests.
        ctxRetryAfterRef.current[dir] = Date.now() + 5_000;
      } finally {
        ctxLoadingMoreRef.current = false;
        setCtxLoadingMore(false);
      }
    },
    [msgHit, ctxRows, ctxLoadingMore, ctxHasOlder, ctxHasNewer]
  );

  const handleCtxScroll = () => {
    const sc = scrRef.current;
    if (!sc || !isMsgOrImg || ctxLoadingMore || ctxLoadingMoreRef.current) return;
    const now = Date.now();
    if (sc.scrollTop < 80 && ctxHasOlder && now >= ctxRetryAfterRef.current.older) {
      void loadMoreContext('older');
    } else if (
      sc.scrollHeight - sc.scrollTop - sc.clientHeight < 120 &&
      ctxHasNewer &&
      now >= ctxRetryAfterRef.current.newer
    ) {
      void loadMoreContext('newer');
    }
  };

  if (!target) {
    return (
      <aside className="side wide none" aria-label="预览">
        <Surface glass={nar} panel className="side-in" />
      </aside>
    );
  }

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
    headerSub =
      personProfile?.nickname && personProfile.nickname !== target.person.display_name
        ? personProfile.nickname
        : '联系人';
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
    const tr = target.transfer;
    const canOpenChat = Boolean(tr.room_id && tr.message_id);
    headerTitle = tr.counterpart_name || tr.room_title || '转账';
    headerSub = fmtFullDateTime(tr.begin_ts, { compactThisYear: true });
    openLabel = canOpenChat ? '打开会话' : '打开账单';
    onOpen = () => {
      if (canOpenChat) {
        navigate(`/chat/${encodeURIComponent(tr.room_id!)}?around=${tr.message_id}`);
      } else {
        const isRedPacket = tr.kind === 'red_envelope' || Boolean(tr.is_group_split);
        const base = isRedPacket ? '/ledger/red-packets' : '/ledger/transfers';
        navigate(
          `${base}${qs({
            month: tr.begin_ts ? fmtMonthKey(tr.begin_ts) : undefined,
            highlight: tr.transfer_id,
          })}`
        );
      }
    };
  }

  const visibleCtxRows =
    ctxMatchesRoom && ctxRows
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
  const roomSolitaireTitle = latestSolitaire?.title || latestSolitaire?.header || null;
  const roomSolitaireMsgId = latestSolitaire?.message_id ?? null;
  const roomSolitaireRoomId =
    target.kind === 'room'
      ? latestSolitaire?.room_id || target.room.room_id
      : latestSolitaire?.room_id || null;
  const artParagraphs = target.kind === 'art' ? extractArticleParagraphs(artDetail?.safe_html) : [];

  return (
    <aside className="side wide" aria-label="预览">
      <Surface glass={nar} panel className="side-in">
        <div className="pvh">
          <span className="grow">
            <b className="truncate">{headerTitle}</b>
            <span className="mono micro truncate">{headerSub}</span>
          </span>
          <Button size="md" text={openLabel} main onPress={onOpen} />
          <button
            type="button"
            className="icon-btn xbtn"
            aria-label="关闭预览"
            onClick={onClose}
          >
            <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
              <path d="m6 6 12 12M18 6 6 18" />
            </svg>
          </button>
        </div>

        <div
          ref={scrRef}
          className="scr pvs"
          tabIndex={0}
          aria-label="预览内容"
          onScroll={handleCtxScroll}
        >
          {isMsgOrImg && (
            <>
              {otherImageRefs.length > 0 && (
                <>
                  <h3>这张图还出现在</h3>
                  {otherImageRefs.slice(0, 6).map((rf) => {
                    const refAvatar =
                      (rf as BlobRefItem & { room_avatar?: string | null }).room_avatar ||
                      (rf.room_id ? resolvedRoomAvatars[rf.room_id] : null) ||
                      null;
                    return (
                      <button
                        key={`${rf.kind}-${rf.id}`}
                        type="button"
                        className="pr"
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
                        <span className="grow truncate">{rf.room_title || rf.sender_name}</span>
                        <span className="mono micro">{fmtDate(rf.ts)}</span>
                      </button>
                    );
                  })}
                </>
              )}

              {visibleCtxRows === null ? (
                <Skeleton kind="people" />
              ) : (
                visibleCtxRows.map((m, idx) => {
                  const prev = visibleCtxRows[idx - 1];
                  const showDay = prev
                    ? fmtDate(prev.sent_ts) !== fmtDate(m.sent_ts)
                    : fmtDate(m.sent_ts) !== fmtDate(target.hit.sent_ts);

                  if (isSystemMessage(m)) {
                    return (
                      <div key={m.id}>
                        {showDay && <p className="sys">{fmtDate(m.sent_ts)}</p>}
                        <p className="sys">{getSystemMessageText(m)}</p>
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

                  return (
                    <div key={m.id}>
                      {showDay && <p className="sys">{fmtDate(m.sent_ts)}</p>}
                      <div
                        className={`cx${m.outgoing ? ' me' : ''}${isTarget ? ' on' : ''}`}
                      >
                        {!m.outgoing && (
                          <Avatar
                            id={m.sender}
                            name={m.sender_name || m.sender}
                            sha256={m.sender_avatar}
                            size={28}
                          />
                        )}
                        <div className="grow">
                          <p className="micro">
                            {m.outgoing ? '' : `${m.sender_name || m.sender} `}
                            {fmtTime(m.sent_ts)}
                          </p>
                          {mediaAtts.length > 0 ? (
                            <>
                              <div className={`cxp${mediaAtts.length > 1 ? ' m' : ''}`}>
                                {mediaAtts.map((a) => {
                                  const isVideo = a.role === 'video';
                                  const playable = isVideo && isPlayableVideo(a);
                                  const thumbSha = (a.thumb_sha256 || a.blob_sha256)!;
                                  const openSha = isVideo
                                    ? playable
                                      ? a.blob_sha256!
                                      : thumbSha
                                    : (a.blob_sha256 || a.thumb_sha256)!;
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
                                            ? undefined
                                            : ratio < 1
                                              ? '170px'
                                              : '250px',
                                        aspectRatio: mediaAtts.length > 1 ? '1' : String(ratio),
                                        cursor: 'zoom-in',
                                      }}
                                      onClick={(e) =>
                                        onOpenViewer({
                                          sha256: openSha,
                                          thumbSha256:
                                            a.thumb_sha256 ||
                                            (isVideo && !playable ? a.blob_sha256 : null),
                                          liveVideoSha256: isVideo
                                            ? null
                                            : liveVideo?.blob_sha256 || null,
                                          kind: isVideo ? 'video' : 'image',
                                          coverOnly: isVideo && !playable,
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
                                      }
                                    />
                                  );
                                })}
                              </div>
                              {firstOcr && <p className="octx">{firstOcr}</p>}
                            </>
                          ) : (
                            <p
                              className="bub"
                              style={
                                m.recalled
                                  ? {
                                      textDecoration: 'line-through',
                                      color: 'var(--subtle)',
                                      background: 'none',
                                    }
                                  : undefined
                              }
                            >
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

          {target.kind === 'person' && (
            <dl className="kv">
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

          {target.kind === 'room' && (
            <dl className="kv">
              {target.room.kind === 'group' && roomOwnerName && (
                <>
                  <dt>群主</dt>
                  <dd>{roomOwnerName}</dd>
                </>
              )}
              {target.room.kind === 'group' && roomSummary?.announcement && (
                <>
                  <dt>公告</dt>
                  <dd>{roomSummary.announcement}</dd>
                </>
              )}
              {target.room.kind === 'group' && roomSolitaireTitle && (
                <>
                  <dt>群接龙</dt>
                  <dd>
                    {roomSolitaireMsgId != null && roomSolitaireRoomId ? (
                      <button
                        type="button"
                        className="lnk"
                        style={{ fontSize: 'inherit', textAlign: 'left' }}
                        onClick={() =>
                          navigate(
                            `/chat/${encodeURIComponent(roomSolitaireRoomId)}?around=${roomSolitaireMsgId}`
                          )
                        }
                      >
                        {roomSolitaireTitle}
                      </button>
                    ) : (
                      roomSolitaireTitle
                    )}
                  </dd>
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
              {target.room.kind !== 'group' && roomSignature && (
                <>
                  <dt>签名</dt>
                  <dd>{roomSignature}</dd>
                </>
              )}
              {target.room.kind !== 'group' && !roomFirstTs && roomContactProfile?.alias_id && (
                <>
                  <dt>微信号</dt>
                  <dd>{roomContactProfile.alias_id}</dd>
                </>
              )}
              {roomFirstTs && roomFirstTs > 0 ? (
                <>
                  <dt>最早一条</dt>
                  <dd>{fmtMonthLabel(fmtMonthKey(roomFirstTs))}</dd>
                </>
              ) : target.room.kind !== 'group' &&
                !roomSummaryLoading &&
                !roomContactLoading &&
                !roomSignature &&
                !roomContactProfile?.alias_id ? (
                <>
                  <dt>最早一条</dt>
                  <dd>暂无消息</dd>
                </>
              ) : null}
              {roomSummary && roomSummary.message_count > 0 && (
                <>
                  <dt>消息</dt>
                  <dd>{`${roomSummary.message_count.toLocaleString('en-US')} 条`}</dd>
                </>
              )}
            </dl>
          )}

          {target.kind === 'art' && (
            <>
              {target.art.cover_sha256 && (
                <img
                  className="pvi"
                  src={blobUrl(target.art.cover_sha256, { thumb: 800 })}
                  alt=""
                />
              )}
              <div className="pvb">
                {artParagraphs.length > 0 ? (
                  artParagraphs.map((p, i) => <p key={i}>{p}</p>)
                ) : target.art.snippets?.length ? (
                  target.art.snippets.slice(0, 3).map((sn, i) => <p key={i}>{sn.text}</p>)
                ) : (
                  <p className="meta">点击「阅读」查看全文</p>
                )}
              </div>
            </>
          )}

          {target.kind === 'mom' &&
            (() => {
              const m = target.moment;
              const media = parseJsonSafe<WebMomentMediaItem[]>(m.media_json, []).filter(
                (it) => it.blob_sha256 || it.thumb_sha256
              );
              const hasLink = Boolean(m.link_title || m.link_url || m.article_id != null);
              const isLinkCoverOnly =
                hasLink && media.length === 1 && media[0].kind !== 'video';
              const displayMedia = isLinkCoverOnly ? [] : media;
              const linkCoverSha =
                m.cover_sha256 ||
                (isLinkCoverOnly
                  ? media[0].thumb_sha256 || media[0].blob_sha256 || null
                  : null);
              const linkLabel =
                m.link_title || m.link_url || (m.article_id != null ? '未命名文章' : '');
              const articleId = m.article_id;
              const safeLink = safeHttpUrl(m.link_url);
              const comments = m.comments_resolved || [];
              const hasComments = comments.length > 0;
              const linkInner = hasLink ? (
                <>
                  {linkCoverSha && (
                    <img
                      className="thumb"
                      src={blobUrl(linkCoverSha, { thumb: 240 })}
                      alt=""
                      loading="lazy"
                    />
                  )}
                  <span className="t2">{linkLabel}</span>
                </>
              ) : null;
              const first = displayMedia[0];
              const isVideo = first?.kind === 'video';
              const coverOnly = Boolean(isVideo && !first?.blob_sha256);
              const thumbSha =
                first?.thumb_sha256 || (isVideo ? null : first?.blob_sha256 || null);
              const openSha = first?.blob_sha256 || first?.thumb_sha256 || null;
              const openMomentViewer = (rect: DOMRect) => {
                if (!openSha) return;
                onOpenViewer({
                  sha256: openSha,
                  thumbSha256: first?.thumb_sha256 || null,
                  kind: isVideo ? 'video' : 'image',
                  coverOnly,
                  senderName: m.author_name,
                  senderAvatar: m.author_avatar,
                  sentTs: m.posted_ts,
                  originRect: rect,
                });
              };
              return (
                <>
                  {thumbSha ? (
                    <img
                      className="pvi"
                      src={blobUrl(thumbSha, { thumb: 800 })}
                      alt=""
                      style={{ cursor: 'zoom-in' }}
                      onClick={(e) => openMomentViewer(e.currentTarget.getBoundingClientRect())}
                    />
                  ) : isVideo && first?.blob_sha256 ? (
                    <video
                      className="pvi"
                      src={blobUrl(first.blob_sha256)}
                      preload="metadata"
                      muted
                      playsInline
                      style={{ cursor: 'zoom-in', display: 'block' }}
                      onClick={(e) => openMomentViewer(e.currentTarget.getBoundingClientRect())}
                    />
                  ) : null}
                  <div className="pvb">
                    {m.text && <p style={{ whiteSpace: 'pre-wrap' }}>{m.text}</p>}
                    {hasLink &&
                      (articleId != null ? (
                        <button
                          type="button"
                          className="lkc"
                          style={hasComments ? { marginBottom: 10 } : undefined}
                          onClick={() => navigate(`/articles/${articleId}`)}
                        >
                          {linkInner}
                        </button>
                      ) : safeLink ? (
                        <button
                          type="button"
                          className="lkc"
                          style={hasComments ? { marginBottom: 10 } : undefined}
                          onClick={() => {
                            window.open(safeLink, '_blank', 'noopener,noreferrer');
                          }}
                        >
                          {linkInner}
                        </button>
                      ) : (
                        <div
                          className="lkc"
                          style={
                            hasComments
                              ? { cursor: 'default', marginBottom: 10 }
                              : { cursor: 'default' }
                          }
                        >
                          {linkInner}
                        </div>
                      ))}
                    {comments.map((c, i) => (
                      <p key={i} className="meta">
                        <b style={{ color: 'var(--name)', fontWeight: 500 }}>{c.name}</b>
                        {c.reply_to_name ? `回复${c.reply_to_name}` : ''}：{c.content}
                      </p>
                    ))}
                  </div>
                </>
              );
            })()}

          {target.kind === 'entry' && (
            <dl className="kv">
              <dt>金额</dt>
              <dd className="mono">{fmtLedgerAmount(target.entry)}</dd>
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

          {target.kind === 'transfer' && (
            <dl className="kv">
              {target.transfer.amount && (
                <>
                  <dt>金额</dt>
                  <dd className="mono">{target.transfer.amount}</dd>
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
      </Surface>
    </aside>
  );
}
