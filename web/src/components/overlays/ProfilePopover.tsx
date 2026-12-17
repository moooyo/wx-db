import { Filter, Search, X } from 'lucide-preact';
import { apiJson, navigate, parseJsonSafe } from '../../lib/api';
import { useQuery } from '../../lib/query';
import type { AnchorRect, ContactProfile, SolitaireRow } from '../../lib/ui-types';
import { Avatar } from '../Motion';
import { Popover } from './Primitives';

export function ProfilePopover({
  handle,
  roomContext,
  anchorRect,
  onClose,
  onFilterSender,
  onOpenChat,
}: {
  handle: string;
  roomContext: string | null;
  anchorRect: AnchorRect;
  onClose: () => void;
  onFilterSender?: (handle: string, name: string) => void;
  onOpenChat: (roomId: string) => void;
}) {
  const profileUrl = `/api/contacts/${encodeURIComponent(handle)}/profile`;
  const profileQuery = useQuery<ContactProfile>(
    profileUrl,
    (signal) => apiJson<ContactProfile>(profileUrl, { signal }),
    { staleTimeMs: 60_000 }
  );

  const profile = profileQuery.data ?? null;
  const err = profileQuery.error?.message ?? null;

  const solitaireUrl =
    profile?.kind === 'group' ? `/api/solitaires?room=${encodeURIComponent(handle)}` : null;
  const solitairesQuery = useQuery<SolitaireRow[]>(
    solitaireUrl,
    (signal) => apiJson<SolitaireRow[]>(solitaireUrl!, { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: Boolean(solitaireUrl) }
  );
  const solitaires = solitairesQuery.data ?? [];

  const labels = parseJsonSafe<string[]>(profile?.labels_json, []);
  const displayName = profile?.remark || profile?.nickname || profile?.alias_id || handle;

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} width={356}>
      {err ? (
        <div class="subtle" style={{ padding: '12px 0' }}>
          暂无资料（{handle}）
        </div>
      ) : !profile ? (
        <div class="subtle" style={{ padding: '12px 0' }}>
          正在载入资料…
        </div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: '14px' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: '12px' }}>
            <Avatar
              id={profile.handle}
              name={displayName}
              sha256={profile.avatar_sha256}
              size={48}
            />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div style={{ fontSize: 'var(--fs-h2)', fontWeight: 600, color: 'var(--ink)' }}>
                {displayName}
              </div>
              {profile.nickname && profile.remark && profile.nickname !== profile.remark && (
                <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                  昵称：{profile.nickname}
                </div>
              )}
              <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                {profile.alias_id || profile.handle}
              </div>
            </div>
            <button type="button" class="icon-btn" aria-label="关闭" onClick={onClose}>
              <X size={16} aria-hidden="true" />
            </button>
          </div>

          {(profile.region || profile.signature) && (
            <div
              style={{
                display: 'flex',
                flexDirection: 'column',
                gap: '4px',
                fontSize: 'var(--fs-meta)',
              }}
            >
              {profile.region && <div class="subtle">地区：{profile.region}</div>}
              {profile.signature && <div class="muted">{profile.signature}</div>}
            </div>
          )}

          {labels.length > 0 && (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
              {labels.map((lb) => (
                <span key={lb} class="chip">
                  {lb}
                </span>
              ))}
            </div>
          )}

          {profile.shared_rooms && profile.shared_rooms.length > 0 && (
            <div>
              <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
                共同群聊（{profile.shared_rooms.length}）
              </div>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
                {profile.shared_rooms.slice(0, 8).map(([rid, rtitle]) => (
                  <button
                    key={rid}
                    type="button"
                    class="chip press"
                    style={{ border: 0, cursor: 'pointer' }}
                    onClick={() => {
                      onClose();
                      onOpenChat(rid);
                    }}
                  >
                    {rtitle}
                  </button>
                ))}
              </div>
            </div>
          )}

          {solitaires.length > 0 && (
            <div>
              <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
                本群接龙（{solitaires.length}）
              </div>
              {solitaires.slice(0, 3).map((s) => (
                <div
                  key={s.sid}
                  style={{
                    fontSize: 'var(--fs-meta)',
                    padding: '6px 8px',
                    borderRadius: '8px',
                    background: 'var(--paper)',
                    marginBottom: '4px',
                  }}
                >
                  {s.title || s.content.slice(0, 60)}
                </div>
              ))}
            </div>
          )}

          <div
            style={{
              display: 'flex',
              flexWrap: 'wrap',
              gap: '8px',
              paddingTop: '10px',
              borderTop: '1px solid var(--line-inner)',
            }}
          >
            {roomContext && profile.kind === 'person' && onFilterSender && (
              <button
                type="button"
                class="btn btn-secondary btn-sm press"
                onClick={() => {
                  onFilterSender(profile.handle, displayName);
                  onClose();
                }}
              >
                <Filter size={13} aria-hidden="true" />
                只看 TA 的发言
              </button>
            )}
            {profile.dm_room_id && profile.dm_room_id !== roomContext && (
              <button
                type="button"
                class="btn btn-secondary btn-sm press"
                onClick={() => {
                  onClose();
                  if (profile.dm_room_id) onOpenChat(profile.dm_room_id);
                }}
              >
                聊天记录
              </button>
            )}
            <button
              type="button"
              class="btn btn-primary btn-sm press"
              onClick={() => {
                onClose();
                if (profile.kind === 'group') {
                  navigate(`/search?room=${encodeURIComponent(profile.handle)}`);
                } else {
                  navigate(`/search?sender=${encodeURIComponent(profile.handle)}`);
                }
              }}
            >
              <Search size={13} aria-hidden="true" />
              {profile.kind === 'group' ? '搜索群内消息' : '搜索 TA 的消息'}
            </button>
          </div>
        </div>
      )}
    </Popover>
  );
}
