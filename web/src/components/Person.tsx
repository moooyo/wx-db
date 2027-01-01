import { useEffect, useRef } from 'react';
import { Button, Switch } from '../glass/ui';
import { apiJson, fmtMonthKey, fmtMonthLabel, navigate, parseJsonSafe, qs } from '../lib/api';
import { useQuery } from '../lib/query';
import type {
  ContactProfile,
  RoomMemberRow,
  RoomSummary,
  SolitaireRow,
} from '../lib/ui-types';
import { Avatar } from './Common';

export interface PersonAction {
  n: string;
  main?: boolean;
  go: () => void;
}

export type PersonProps = {
  /** Contact handle (for person) or null when inspecting a group/biz room directly. */
  handle?: string | null;
  /** Fallback name/avatar while profile loads, or room summary when inspecting a group/biz room. */
  fallbackName?: string | null;
  fallbackAvatar?: string | null;
  /** Provide `room` when showing a group or official account profile. */
  room?: RoomSummary | null;
  /** Optional pin toggle (shown when opened from a chat header). */
  pinned?: boolean | null;
  onTogglePin?: (next: boolean) => void;
  /** Shared group click handler. */
  onOpenRoom?: (roomId: string) => void;
  /** Optional jump-to-message handler when inspecting the current room's profile card. */
  onJumpToMessage?: (messageId: number) => void;
  /** Bottom action buttons provided by the calling page. */
  actions?: PersonAction[];
  /** Callback invoked when ContactProfile finishes loading (e.g. so caller knows `dm_room_id`). */
  onProfileLoaded?: (profile: ContactProfile) => void;
};

/**
 * Unified Person / Room profile card rendered inside `<Popup>` or Search preview.
 * Mirrors `design/Person.dc.html` and `spec/00-shared.md`.
 */
export function Person({
  handle,
  fallbackName,
  fallbackAvatar,
  room,
  pinned = null,
  onTogglePin,
  onOpenRoom,
  onJumpToMessage,
  actions = [],
  onProfileLoaded,
}: PersonProps) {
  const isRoomCard = Boolean(room && (room.kind === 'group' || room.kind === 'biz' || room.kind === 'service'));
  const contactHandle = !isRoomCard ? handle || room?.room_id || null : null;

  const { data: rawProfile } = useQuery<ContactProfile>(
    contactHandle ? `/api/contacts/${encodeURIComponent(contactHandle)}/profile` : null,
    (signal) =>
      apiJson<ContactProfile>(
        `/api/contacts/${encodeURIComponent(contactHandle!)}/profile`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const profile =
    rawProfile && (!rawProfile.handle || rawProfile.handle === contactHandle)
      ? rawProfile
      : undefined;

  const onProfileLoadedRef = useRef(onProfileLoaded);
  onProfileLoadedRef.current = onProfileLoaded;

  useEffect(() => {
    if (profile && contactHandle) {
      onProfileLoadedRef.current?.(profile);
    }
  }, [profile, contactHandle]);

  const isGroup = Boolean(isRoomCard && room?.kind === 'group');
  const { data: members } = useQuery<{ items?: RoomMemberRow[] } | RoomMemberRow[]>(
    isGroup && room ? `/api/rooms/${encodeURIComponent(room.room_id)}/members` : null,
    (signal) => apiJson(`/api/rooms/${encodeURIComponent(room!.room_id)}/members`, { signal }),
    { staleTimeMs: 60_000 }
  );

  const { data: solitaireData } = useQuery<SolitaireRow[] | { items?: SolitaireRow[] }>(
    isGroup && room ? `/api/solitaires${qs({ room: room.room_id, limit: 1 })}` : null,
    (signal) =>
      apiJson<SolitaireRow[] | { items?: SolitaireRow[] }>(
        `/api/solitaires${qs({ room: room!.room_id, limit: 1 })}`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const memberList = Array.isArray(members) ? members : members?.items || [];
  const ownerRow = memberList.find((m) => m.is_owner) || null;
  const solitaireList = Array.isArray(solitaireData) ? solitaireData : solitaireData?.items || [];
  const latestSolitaire = solitaireList[0] || null;

  let displayName = fallbackName || room?.title || contactHandle || '';
  let avatarSha = fallbackAvatar ?? room?.avatar_sha256 ?? null;
  let sub = '';
  const kv: Array<{ k: string; v: string; onClick?: () => void }> = [];
  let sharedRooms: Array<[string, string]> = [];

  if (isRoomCard && room) {
    displayName = room.title || room.room_id;
    avatarSha = room.avatar_sha256;
    sub = room.kind === 'group' ? '群聊' : room.kind === 'biz' ? '公众号' : '';
    if (room.kind === 'group') {
      const ownerName = ownerRow?.display_name || room.owner || '';
      if (ownerName) kv.push({ k: '群主', v: ownerName });
      if (room.announcement) kv.push({ k: '公告', v: room.announcement });
      const solitaireTitle = latestSolitaire?.title || latestSolitaire?.header || '';
      if (solitaireTitle) {
        const solMsgId = latestSolitaire?.message_id;
        const solRoomId = latestSolitaire?.room_id || room.room_id;
        kv.push({
          k: '群接龙',
          v: solitaireTitle,
          onClick:
            solMsgId != null
              ? () => {
                  if (onJumpToMessage) {
                    onJumpToMessage(solMsgId);
                  } else {
                    navigate(`/chat/${encodeURIComponent(solRoomId)}?around=${solMsgId}`);
                  }
                }
              : undefined,
        });
      }
    } else if (room.signature) {
      kv.push({ k: '签名', v: room.signature });
    }
    if (room.first_ts) {
      kv.push({ k: '最早一条', v: fmtMonthLabel(fmtMonthKey(room.first_ts)) });
    }
    if (room.message_count > 0) {
      kv.push({ k: '消息', v: `${room.message_count.toLocaleString('en-US')} 条` });
    }
  } else {
    const p = profile;
    displayName = p?.remark || p?.nickname || fallbackName || room?.title || contactHandle || '';
    avatarSha = p?.avatar_sha256 ?? fallbackAvatar ?? room?.avatar_sha256 ?? null;
    if (p?.nickname && p.nickname !== displayName) {
      sub = p.nickname;
    }
    const labels = parseJsonSafe<string[]>(p?.labels_json || room?.labels_json, []);
    if (p?.alias_id) kv.push({ k: '微信号', v: p.alias_id });
    if (p?.region || room?.region) kv.push({ k: '地区', v: (p?.region || room?.region)! });
    if (p?.signature || room?.signature) {
      kv.push({ k: '签名', v: (p?.signature || room?.signature)! });
    }
    if (labels.length > 0) kv.push({ k: '标签', v: labels.join('、') });
    sharedRooms = p?.shared_rooms || [];
  }

  return (
    <div className="pf">
      <div className="pf-h">
        <Avatar id={room?.room_id || contactHandle || displayName} name={displayName} sha256={avatarSha} size={60} />
        <div className="grow">
          <b className="truncate">{displayName}</b>
          {sub && <span className="meta truncate">{sub}</span>}
        </div>
      </div>

      {kv.length > 0 && (
        <dl className="kv">
          {kv.map((row) => (
            <div key={row.k} style={{ display: 'contents' }}>
              <dt>{row.k}</dt>
              <dd>
                {row.onClick ? (
                  <button
                    type="button"
                    className="lnk"
                    style={{ fontSize: 'inherit', textAlign: 'left' }}
                    onClick={row.onClick}
                  >
                    {row.v}
                  </button>
                ) : (
                  row.v
                )}
              </dd>
            </div>
          ))}
        </dl>
      )}

      {sharedRooms.length > 0 && (
        <>
          <p className="micro">共同群聊</p>
          <div className="picks">
            {sharedRooms.map(([rid, rtitle]) => (
              <button
                key={rid}
                type="button"
                className="pick"
                onClick={() => onOpenRoom?.(rid)}
              >
                {rtitle}
              </button>
            ))}
          </div>
        </>
      )}

      {pinned !== null && onTogglePin && (
        <div className="swr">
          <span className="grow">置顶聊天</span>
          <Switch on={pinned} onChange={onTogglePin} label="置顶聊天" />
        </div>
      )}

      {actions.length > 0 && (
        <div className="pf-a">
          {actions.map((a) => (
            <div key={a.n}>
              <Button size="md" text={a.n} main={Boolean(a.main)} fill onPress={a.go} />
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
