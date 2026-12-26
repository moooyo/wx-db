import { apiJson, fmtMonthKey, fmtMonthLabel, navigate, parseJsonSafe, qs } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type {
  AnchorRect,
  ContactProfile,
  RoomMemberRow,
  RoomSummary,
  SolitaireRow,
} from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';
import { Popover } from '../../components/Overlays';

export interface RoomProfilePopoverProps {
  room: RoomSummary;
  anchorRect: AnchorRect;
  placement?: 'below' | 'side';
  showPin?: boolean;
  onClose: () => void;
  onTogglePin?: () => void;
}

const KIND_LABELS: Record<string, string> = {
  group: '群聊',
  biz: '公众号',
  person: '联系人',
  service: '服务',
};

/**
 * Room / group / biz / DM header profile card opened from the Chat title capsule
 * or from clicking a biz sender avatar in the timeline.
 */
export function RoomProfilePopover({
  room,
  anchorRect,
  placement = 'below',
  showPin = true,
  onClose,
  onTogglePin,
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
  const labels = parseJsonSafe<string[]>(contact?.labels_json ?? room.labels_json, []);
  const wxId = contact?.alias_id || contact?.handle || '';

  return (
    <Popover
      anchorRect={anchorRect}
      onClose={onClose}
      placement={placement}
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
          {isPerson && wxId && (
            <>
              <dt>微信号</dt>
              <dd>{wxId}</dd>
            </>
          )}
          {isPerson && (contact?.region || room.region) && (
            <>
              <dt>地区</dt>
              <dd>{contact?.region || room.region}</dd>
            </>
          )}
          {isPerson && (contact?.signature || room.signature) && (
            <>
              <dt>签名</dt>
              <dd>{contact?.signature || room.signature}</dd>
            </>
          )}
          {isPerson && labels.length > 0 && (
            <>
              <dt>标签</dt>
              <dd>{labels.join('、')}</dd>
            </>
          )}
          {!isGroup && !isPerson && room.first_ts && (
            <>
              <dt>最早</dt>
              <dd>{fmtMonthLabel(fmtMonthKey(room.first_ts))}</dd>
            </>
          )}
          {!isGroup && !isPerson && (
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

        {showPin && onTogglePin && (
          <button
            type="button"
            class="swr"
            role="switch"
            aria-checked={isPinned}
            onClick={onTogglePin}
          >
            <span class="grow">置顶聊天</span>
            <span class="switch-pill" aria-checked={isPinned} />
          </button>
        )}

        {isPerson && (
          <div class="row" style={{ flexWrap: 'wrap', gap: '8px' }}>
            <button
              type="button"
              class="btn btn-secondary"
              style={{ flex: '1 1 auto' }}
              onClick={() => {
                onClose();
                navigate(`/search${qs({ sender: contact?.handle || room.room_id })}`);
              }}
            >
              检索 TA 的消息
            </button>
          </div>
        )}
      </div>
    </Popover>
  );
}
