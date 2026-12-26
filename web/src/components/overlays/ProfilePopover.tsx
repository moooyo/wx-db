import { apiJson, navigate, parseJsonSafe } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type { AnchorRect, ContactProfile } from '../../lib/ui-types';
import { Avatar, LoadingState } from '../Motion';
import { Popover } from './Primitives';

export interface ProfilePopoverProps {
  handle: string;
  anchorRect: AnchorRect | null;
  onClose: () => void;
  /** Current chat room ID, used to suppress a redundant "聊天记录" button when already in that DM. */
  currentRoomId?: string | null;
  /** Optional "只看 TA" handler (used inside group chats and Moments). */
  onOnlySender?: (handle: string, name: string, avatar?: string | null) => void;
}

export function ProfilePopover({
  handle,
  anchorRect,
  onClose,
  currentRoomId,
  onOnlySender,
}: ProfilePopoverProps) {
  const { data: profile, loading } = useQuery<ContactProfile>(
    handle ? `/api/contacts/${encodeURIComponent(handle)}/profile` : null,
    (signal) => apiJson<ContactProfile>(`/api/contacts/${encodeURIComponent(handle)}/profile`, { signal }),
    { staleTimeMs: 60_000 }
  );

  const labels = parseJsonSafe<string[]>(profile?.labels_json, []);
  const displayName = profile?.remark || profile?.nickname || handle;
  const distinctNickname =
    profile?.remark && profile?.nickname && profile.remark !== profile.nickname
      ? profile.nickname
      : null;
  const wxId = profile?.alias_id || profile?.handle || '';
  const showDmBtn = Boolean(profile?.dm_room_id && profile.dm_room_id !== currentRoomId);

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} ariaLabel="联系人资料" width={326}>
      {loading ? (
        <LoadingState text="载入资料…" />
      ) : !profile ? (
        <div class="meta">暂无联系人资料</div>
      ) : (
        <div>
          <div class="row" style={{ gap: '14px' }}>
            <Avatar id={profile.handle} name={displayName} sha256={profile.avatar_sha256} size={60} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div
                class="truncate"
                style={{ fontSize: '18px', fontWeight: 600, color: 'var(--ink)' }}
              >
                {displayName}
              </div>
              {distinctNickname && (
                <div class="meta truncate" style={{ marginTop: '2px' }}>
                  {distinctNickname}
                </div>
              )}
            </div>
          </div>

          <dl class="kv" style={{ margin: '16px 0 14px' }}>
            {wxId && (
              <>
                <dt>微信号</dt>
                <dd>{wxId}</dd>
              </>
            )}
            {profile.region && (
              <>
                <dt>地区</dt>
                <dd>{profile.region}</dd>
              </>
            )}
            {profile.signature && (
              <>
                <dt>签名</dt>
                <dd>{profile.signature}</dd>
              </>
            )}
            {labels.length > 0 && (
              <>
                <dt>标签</dt>
                <dd>{labels.join('、')}</dd>
              </>
            )}
          </dl>

          {profile.shared_rooms && profile.shared_rooms.length > 0 && (
            <div style={{ marginBottom: '14px' }}>
              <p class="micro" style={{ marginBottom: '7px' }}>
                共同群聊
              </p>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
                {profile.shared_rooms.slice(0, 6).map(([rid, title]) => (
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

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: '8px', paddingTop: '2px' }}>
            {onOnlySender && (
              <button
                type="button"
                class="btn btn-primary"
                onClick={() => {
                  onOnlySender(profile.handle, displayName, profile.avatar_sha256);
                  onClose();
                }}
              >
                只看 TA 的发言
              </button>
            )}
            {showDmBtn && (
              <button
                type="button"
                class="btn btn-secondary"
                onClick={() => {
                  onClose();
                  navigate(`/chat/${encodeURIComponent(profile.dm_room_id!)}`);
                }}
              >
                聊天记录
              </button>
            )}
            <button
              type="button"
              class="btn btn-secondary"
              onClick={() => {
                onClose();
                navigate(`/search?sender=${encodeURIComponent(profile.handle)}`);
              }}
            >
              检索 TA 的消息
            </button>
          </div>
        </div>
      )}
    </Popover>
  );
}
