import { apiJson, apiPost, fmtDate, navigate, qs } from '../../lib/api';
import { queryClient, useQuery } from '../../lib/query';
import type {
  AnchorRect,
  ContactProfile,
  RoomMemberRow,
  RoomPinResponse,
  RoomSummary,
  ShowToastFn,
  SolitaireRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';
import { Popover } from '../../components/Overlays';

export interface RoomProfilePopoverProps {
  room: RoomSummary;
  anchorRect: AnchorRect;
  onClose: () => void;
  onPinnedChange?: (pinnedTs: number | null) => void;
  showToast: ShowToastFn;
}

const KIND_LABELS: Record<string, string> = {
  group: '群聊',
  biz: '公众号',
  person: '联系人',
  service: '服务',
};

/**
 * Room / group profile card opened from clicking the Chat top-left title capsule.
 * Displays owner, member count, announcement, solitaires, and pin switch.
 */
export function RoomProfilePopover({
  room,
  anchorRect,
  onClose,
  onPinnedChange,
  showToast,
}: RoomProfilePopoverProps) {
  const isGroup = room.kind === 'group';
  const isPerson = room.kind === 'person';
  const isPinned = (room.pinned_ts || 0) > 0;

  const { data: members } = useQuery<RoomMemberRow[]>(
    isGroup ? `/api/rooms/${encodeURIComponent(room.room_id)}/members` : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(`/api/rooms/${encodeURIComponent(room.room_id)}/members`, {
        signal,
      }),
    { staleTimeMs: 60_000 }
  );

  const { data: solitaires } = useQuery<SolitaireRow[]>(
    isGroup ? `/api/solitaires${qs({ room: room.room_id, limit: 5 })}` : null,
    (signal) =>
      apiJson<SolitaireRow[]>(`/api/solitaires${qs({ room: room.room_id, limit: 5 })}`, {
        signal,
      }),
    { staleTimeMs: 60_000 }
  );

  const { data: contact } = useQuery<ContactProfile>(
    isPerson ? `/api/contacts/${encodeURIComponent(room.room_id)}/profile` : null,
    (signal) =>
      apiJson<ContactProfile>(`/api/contacts/${encodeURIComponent(room.room_id)}/profile`, {
        signal,
      }),
    { staleTimeMs: 60_000 }
  );

  const ownerRow = members?.find((m) => m.is_owner);
  const ownerName = ownerRow?.display_name || room.owner || null;
  const memberCount = members?.length || room.member_count || 0;

  const handleTogglePin = async () => {
    const nextPinned = !isPinned;
    try {
      const res = await apiPost<RoomPinResponse>(
        `/api/rooms/${encodeURIComponent(room.room_id)}/pin`,
        { pinned: nextPinned }
      );
      onPinnedChange?.(res.pinned_ts);
      queryClient.invalidate('/api/rooms');
      showToast(nextPinned ? '已置顶' : '已取消置顶');
    } catch {
      showToast('置顶操作失败', 'error');
    }
  };

  return (
    <Popover
      anchorRect={anchorRect}
      onClose={onClose}
      placement="below"
      ariaLabel={room.title}
      width={326}
    >
      <div style={{ display: 'flex', flexDirection: 'column', gap: '14px' }}>
        <div class="row" style={{ gap: '14px' }}>
          <Avatar id={room.room_id} name={room.title} sha256={room.avatar_sha256} size={60} />
          <div class="grow">
            <b
              class="truncate"
              style={{
                display: 'block',
                fontSize: '18px',
                fontWeight: 600,
                color: 'var(--ink)',
                lineHeight: 1.3,
              }}
            >
              {room.title}
            </b>
            <span class="meta">
              {isPerson && contact?.nickname && contact.nickname !== room.title
                ? contact.nickname
                : KIND_LABELS[room.kind] || '会话'}
            </span>
          </div>
        </div>

        <dl class="kv">
          {isGroup && ownerName && (
            <>
              <dt>群主</dt>
              <dd>{ownerName}</dd>
            </>
          )}
          {isGroup && memberCount > 0 && (
            <>
              <dt>成员</dt>
              <dd class="mono">{memberCount} 人</dd>
            </>
          )}
          {isGroup && (
            <>
              <dt>公告</dt>
              <dd>{room.announcement?.trim() || '暂无'}</dd>
            </>
          )}
          {isGroup && (
            <>
              <dt>群接龙</dt>
              <dd>
                {solitaires && solitaires.length > 0
                  ? solitaires.map((s) => s.title || s.header || '接龙').join('、')
                  : '暂无'}
              </dd>
            </>
          )}
          {isPerson && contact?.alias_id && (
            <>
              <dt>微信号</dt>
              <dd>{contact.alias_id}</dd>
            </>
          )}
          {isPerson && contact?.region && (
            <>
              <dt>地区</dt>
              <dd>{contact.region}</dd>
            </>
          )}
          {isPerson && contact?.signature && (
            <>
              <dt>签名</dt>
              <dd>{contact.signature}</dd>
            </>
          )}
          {!isGroup && room.first_ts && (
            <>
              <dt>最早</dt>
              <dd>{fmtDate(room.first_ts)}</dd>
            </>
          )}
          {!isGroup && (
            <>
              <dt>消息</dt>
              <dd class="mono">{(room.message_count || 0).toLocaleString('en-US')} 条</dd>
            </>
          )}
        </dl>

        {isPerson && contact?.shared_rooms && contact.shared_rooms.length > 0 && (
          <div>
            <p class="micro" style={{ marginBottom: '7px' }}>
              共同群聊
            </p>
            <div class="row" style={{ flexWrap: 'wrap', gap: '6px' }}>
              {contact.shared_rooms.slice(0, 6).map(([rid, title]) => (
                <button
                  key={rid}
                  type="button"
                  class="chip"
                  onClick={() => {
                    onClose();
                    navigate(`/chat/${encodeURIComponent(rid)}`);
                  }}
                >
                  {title || rid}
                </button>
              ))}
            </div>
          </div>
        )}

        <button
          type="button"
          class="swr"
          role="switch"
          aria-checked={isPinned}
          onClick={() => void handleTogglePin()}
        >
          <span class="grow">置顶聊天</span>
          <span class="switch-pill" aria-checked={isPinned} />
        </button>
      </div>
    </Popover>
  );
}
