import { apiJson, fmtDate, navigate, parseJsonSafe } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type { AnchorRect, ContactProfile } from '../../lib/ui-types';
import { Avatar, LoadingState } from '../Motion';
import { Popover } from './Primitives';

export interface ProfilePopoverProps {
  handle: string;
  anchorRect: AnchorRect | null;
  onClose: () => void;
  /** Optional "只看 TA" handler (used inside group chats and Moments). */
  onOnlySender?: (handle: string, name: string) => void;
}

export function ProfilePopover({
  handle,
  anchorRect,
  onClose,
  onOnlySender,
}: ProfilePopoverProps) {
  const { data: profile, loading } = useQuery<ContactProfile>(
    handle ? `/api/contacts/${encodeURIComponent(handle)}/profile` : null,
    (signal) => apiJson<ContactProfile>(`/api/contacts/${encodeURIComponent(handle)}/profile`, { signal }),
    { staleTimeMs: 60_000 }
  );

  const labels = parseJsonSafe<string[]>(profile?.labels_json, []);
  const displayName = profile?.remark || profile?.nickname || handle;

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} ariaLabel="联系人资料" width={316}>
      {loading ? (
        <LoadingState text="载入资料…" />
      ) : !profile ? (
        <div class="meta">暂无联系人资料</div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: '14px' }}>
          <div class="row" style={{ gap: '14px' }}>
            <Avatar id={profile.handle} name={displayName} sha256={profile.avatar_sha256} size={60} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div
                class="truncate"
                style={{ fontSize: '17px', fontWeight: 600, color: 'var(--ink)' }}
              >
                {displayName}
              </div>
              {profile.remark && profile.nickname && profile.remark !== profile.nickname && (
                <div class="meta truncate" style={{ marginTop: '2px' }}>
                  昵称：{profile.nickname}
                </div>
              )}
              <div class="micro truncate" style={{ marginTop: '2px' }}>
                {profile.alias_id || profile.handle}
              </div>
            </div>
          </div>

          <dl class="kv">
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
            {profile.first_ts && (
              <>
                <dt>最早一条</dt>
                <dd>{fmtDate(profile.first_ts)}</dd>
              </>
            )}
            {profile.shared_rooms && profile.shared_rooms.length > 0 && (
              <>
                <dt>共同群聊</dt>
                <dd>
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
                    {profile.shared_rooms.slice(0, 6).map(([rid, title]) => (
                      <button
                        key={rid}
                        type="button"
                        class="lnk"
                        onClick={() => {
                          onClose();
                          navigate(`/chat/${encodeURIComponent(rid)}`);
                        }}
                      >
                        {title || rid}
                      </button>
                    ))}
                  </div>
                </dd>
              </>
            )}
          </dl>

          <div class="row" style={{ gap: '8px', paddingTop: '4px' }}>
            {onOnlySender && (
              <button
                type="button"
                class="btn btn-secondary grow"
                onClick={() => {
                  onOnlySender(profile.handle, displayName);
                  onClose();
                }}
              >
                只看 TA
              </button>
            )}
            {profile.dm_room_id && (
              <button
                type="button"
                class="btn btn-jade grow"
                onClick={() => {
                  onClose();
                  navigate(`/chat/${encodeURIComponent(profile.dm_room_id!)}`);
                }}
              >
                聊天记录
              </button>
            )}
          </div>
        </div>
      )}
    </Popover>
  );
}
