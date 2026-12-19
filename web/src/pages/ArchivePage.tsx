import { useState } from 'preact/hooks';
import {
  ShieldCheck,
  Cpu,
  Smile,
  UserPlus,
  ListOrdered,
  Search,
  X,
  LogOut,
  ChevronRight,
} from 'lucide-preact';
import { apiJson, blobUrl, fmtFullDateTime, fmtShortDate, fmtTime, navigate } from '../lib/api';
import { useQuery } from '../lib/query';
import { useInfiniteQuery } from '../lib/useInfiniteQuery';
import type {
  AnchorRect,
  ArchiveStatusResponse,
  EmoticonPackageRow,
  EmoticonRow,
  FriendRequestRow,
  LightboxMedia,
  SolitaireRow,
} from '../lib/ui-types';
import {
  Avatar,
  EmptyState,
  InfiniteScrollFooter,
  LoadingState,
  Odometer,
  SegmentedControl,
} from '../components/Motion';

const SCENE_LABELS: Record<number, string> = {
  1: 'QQ 号',
  3: '搜索微信号',
  6: '手机通讯录',
  8: '群聊',
  13: '手机通讯录',
  14: '群聊',
  15: '搜索手机号',
  17: '名片分享',
  18: '附近的人',
  25: '漂流瓶',
  29: '摇一摇',
  30: '扫一扫',
  48: '雷达加朋友',
  65: '企业微信',
  1000003: '搜索微信号',
  1000014: '群聊',
  1000015: '搜索手机号',
  1000017: '名片分享',
  1000030: '扫一扫',
  1000065: '企业微信',
};

function formatFriendScene(scene: number | null | undefined): string | null {
  if (scene == null || scene === 0) return null;
  return SCENE_LABELS[scene] || `来源 #${scene}`;
}

const EMOTICON_PAGE_SIZE = 48;

export function ArchivePage({
  onOpenLightbox,
  onRequestLogout,
}: {
  onOpenLightbox?: (media: LightboxMedia) => void;
  onRequestLogout?: (rect: AnchorRect) => void;
}) {
  const [tab, setTab] = useState<'emoticons' | 'requests' | 'solitaires'>('emoticons');
  const [activePkg, setActivePkg] = useState('');
  const [reqDir, setReqDir] = useState<'all' | 'in' | 'out'>('all');
  const [reqQ, setReqQ] = useState('');

  const statusQuery = useQuery<ArchiveStatusResponse>(
    '/api/status',
    (signal) => apiJson<ArchiveStatusResponse>('/api/status', { signal }),
    { staleTimeMs: 30_000 }
  );

  const packagesQuery = useQuery<EmoticonPackageRow[]>(
    '/api/emoticons/packages',
    (signal) => apiJson<EmoticonPackageRow[]>('/api/emoticons/packages', { signal }).catch(() => []),
    { staleTimeMs: 60_000 }
  );

  const firstEmoticonsUrl = activePkg
    ? `/api/emoticons?package_id=${encodeURIComponent(activePkg)}&limit=${EMOTICON_PAGE_SIZE}`
    : `/api/emoticons?limit=${EMOTICON_PAGE_SIZE}`;

  const emoticonsQuery = useInfiniteQuery<EmoticonRow[], EmoticonRow, number>({
    key: firstEmoticonsUrl,
    fetchPage: (offset, signal) => {
      if (offset == null) {
        return apiJson<EmoticonRow[]>(firstEmoticonsUrl, { signal }).catch(() => []);
      }
      const p = new URLSearchParams({
        limit: String(EMOTICON_PAGE_SIZE),
        offset: String(offset),
      });
      if (activePkg) p.set('package_id', activePkg);
      return apiJson<EmoticonRow[]>(`/api/emoticons?${p.toString()}`, { signal });
    },
    getItems: (page) => page || [],
    getNextCursor: (page, all) => (page && page.length >= EMOTICON_PAGE_SIZE ? all.length : null),
    getItemKey: (x) => x.id ?? x.md5 ?? x.blob_sha256 ?? '',
    staleTimeMs: 60_000,
  });

  const activeEmoticons = emoticonsQuery.items;
  const emoticonsPending = emoticonsQuery.loading;

  const requestsQuery = useQuery<FriendRequestRow[]>(
    tab === 'requests' ? '/api/friend-requests?limit=500' : null,
    (signal) =>
      apiJson<FriendRequestRow[]>('/api/friend-requests?limit=500', { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: tab === 'requests' }
  );

  const solitairesQuery = useQuery<SolitaireRow[]>(
    tab === 'solitaires' ? '/api/solitaires' : null,
    (signal) => apiJson<SolitaireRow[]>('/api/solitaires', { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: tab === 'solitaires' }
  );

  const status = statusQuery.data;
  const packages = packagesQuery.data ?? [];
  const requests = requestsQuery.data ?? null;
  const solitaires = solitairesQuery.data ?? null;

  if (statusQuery.error && !status) {
    return (
      <div class="page-scroll">
        <div class="page-inner">
          <div class="card">
            <EmptyState
              text={`加载档案状态失败：${statusQuery.error.message || '请稍后重试'}`}
              action={
                <button
                  type="button"
                  class="btn btn-secondary btn-sm press"
                  onClick={() => void statusQuery.refetch()}
                >
                  重试
                </button>
              }
            />
          </div>
        </div>
      </div>
    );
  }

  if (statusQuery.loading || !status) {
    return (
      <div class="page-scroll">
        <div class="page-inner">
          <LoadingState />
        </div>
      </div>
    );
  }

  const syncTime = status.last_ingest_ms
    ? fmtTime(Math.floor(status.last_ingest_ms / 1000))
    : status.last_message_ts
      ? fmtTime(status.last_message_ts)
      : '—';
  const idx = status.index || { state: 'ready', dirty_count: status.index_dirty || 0 };
  const enr = status.enrich || {};
  const pct = (done: number, total: number) =>
    total > 0 ? `${Math.round((done / total) * 100)}%` : '0%';

  return (
    <div class="page-scroll">
      <div class="page-inner">
        <div class="page-head">
          <div>
            <h1 class="page-title">档案状态</h1>
            <div class="mono subtle" style={{ fontSize: 'var(--fs-meta)', marginTop: '6px' }}>
              账号 {status.account} · UID {status.archive_uid.slice(0, 8)}
            </div>
          </div>
          <div
            style={{
              display: 'inline-flex',
              alignItems: 'center',
              gap: '10px',
              fontSize: 'var(--fs-meta)',
              flexWrap: 'wrap',
            }}
          >
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
              <span class="pulse" aria-hidden="true" />
              <span class="mono subtle">已同步 {syncTime}</span>
            </span>
            {onRequestLogout && (
              <button
                type="button"
                class="btn btn-secondary btn-sm press archive-mobile-logout"
                onClick={(e) => onRequestLogout(e.currentTarget.getBoundingClientRect())}
              >
                <LogOut size={13} aria-hidden="true" />
                退出登录
              </button>
            )}
          </div>
        </div>

        <div class="stat-grid">
          <div class="stat-card">
            <div class="stat-k">消息</div>
            <div class="stat-v">
              <Odometer value={status.messages} />
            </div>
          </div>
          <div class="stat-card">
            <div class="stat-k">联系人与群</div>
            <div class="stat-v">
              <Odometer value={status.contacts} />
            </div>
          </div>
          <div class="stat-card">
            <div class="stat-k">媒体文件</div>
            <div class="stat-v">
              <Odometer value={status.blobs_present} />
            </div>
          </div>
          <div class="stat-card">
            <div class="stat-k">朋友圈</div>
            <div class="stat-v">
              <Odometer value={status.moments} />
            </div>
          </div>
          <div class="stat-card">
            <div class="stat-k">文章</div>
            <div class="stat-v">
              <Odometer value={status.articles_total} />
            </div>
          </div>
        </div>

        <div class="card-grid-2" style={{ marginBottom: '26px' }}>
          <section class="card" style={{ padding: '20px 22px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '14px' }}>
              <ShieldCheck size={17} aria-hidden="true" />
              <strong style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>校验与备份</strong>
            </div>
            <div
              style={{
                display: 'grid',
                gridTemplateColumns: '110px 1fr',
                gap: '10px',
                fontSize: 'var(--fs-small)',
              }}
            >
              <span class="subtle">完整性校验</span>
              <span>
                {status.last_verify_ms ? (
                  <span class="mono">
                    {fmtFullDateTime(Math.floor(status.last_verify_ms / 1000))}
                  </span>
                ) : (
                  <span class="chip warn">尚未校验</span>
                )}
              </span>
              <span class="subtle">最近备份</span>
              <span>
                {status.last_backup_ms ? (
                  <span class="mono">
                    {fmtFullDateTime(Math.floor(status.last_backup_ms / 1000))}
                  </span>
                ) : (
                  <span class="chip warn">尚未备份</span>
                )}
              </span>
              <span class="subtle">文件健康</span>
              <span class="mono">
                损坏 {(status.corrupt_blobs || 0).toLocaleString('en-US')} · 缺失{' '}
                {(status.blobs_missing || 0).toLocaleString('en-US')} · 已清除{' '}
                {(status.blobs_purged || 0).toLocaleString('en-US')}
              </span>
              <span class="subtle">检索索引</span>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                <span
                  class={`chip ${
                    idx.state === 'ready' ? 'jade' : idx.state === 'dirty' ? 'warn' : 'danger'
                  }`}
                >
                  {idx.state === 'ready' ? '就绪' : idx.state === 'dirty' ? '待同步' : '未就绪'}
                </span>
                <span class="mono subtle">
                  待同步 {(idx.dirty_count || 0).toLocaleString('en-US')}
                </span>
              </span>
            </div>
          </section>

          <section class="card" style={{ padding: '20px 22px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '14px' }}>
              <Cpu size={17} aria-hidden="true" />
              <strong style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>
                本地增强覆盖
              </strong>
            </div>
            <div
              style={{
                display: 'grid',
                gridTemplateColumns: '110px 1fr',
                gap: '10px',
                fontSize: 'var(--fs-small)',
              }}
            >
              <span class="subtle">图片文字 OCR</span>
              <span class="mono">
                {(enr.ocr_done ?? 0).toLocaleString('en-US')} /{' '}
                {(enr.ocr_total ?? 0).toLocaleString('en-US')}{' '}
                <span class="chip">{pct(enr.ocr_done || 0, enr.ocr_total || 0)}</span>
              </span>
              <span class="subtle">语音转写</span>
              <span class="mono">
                {(enr.voice_done ?? 0).toLocaleString('en-US')} /{' '}
                {(enr.voice_total ?? 0).toLocaleString('en-US')}{' '}
                <span class="chip">{pct(enr.voice_done || 0, enr.voice_total || 0)}</span>
              </span>
              <span class="subtle">离线转码</span>
              <span style={{ display: 'inline-flex', gap: '6px', flexWrap: 'wrap' }}>
                <span class={`chip ${enr.ffmpeg_available ? 'jade' : 'warn'}`}>
                  ffmpeg {enr.ffmpeg_available ? '就绪' : '未安装'}
                </span>
                <span class={`chip ${enr.silk_decoder_available ? 'jade' : 'warn'}`}>
                  SILK {enr.silk_decoder_available ? '就绪' : '未安装'}
                </span>
              </span>
              <span class="subtle">文章待处理</span>
              <span>
                {(status.articles_pending || 0) > 0 ? (
                  <button
                    type="button"
                    class="chip warn press"
                    style={{ border: 0, cursor: 'pointer', display: 'inline-flex', alignItems: 'center', gap: '3px' }}
                    onClick={() => navigate('/articles?state=todo')}
                  >
                    <span class="mono">{(status.articles_pending || 0).toLocaleString('en-US')}</span> 篇
                    <ChevronRight size={12} aria-hidden="true" />
                  </button>
                ) : (
                  <span class="mono">0 篇</span>
                )}
              </span>
            </div>
          </section>
        </div>

        <div style={{ marginBottom: '16px', maxWidth: '420px' }}>
          <SegmentedControl
            ariaLabel="档案附属记录"
            value={tab}
            onChange={setTab}
            items={[
              {
                value: 'emoticons',
                label: '表情',
                count: status.emoticons ?? activeEmoticons.length,
              },
              {
                value: 'requests',
                label: '好友验证',
                count: status.friend_requests ?? requests?.length ?? 0,
              },
              {
                value: 'solitaires',
                label: '群接龙',
                count: status.solitaires ?? solitaires?.length ?? 0,
              },
            ]}
          />
        </div>

        {tab === 'emoticons' && (
          <div class="card" style={{ padding: '18px 20px' }}>
            {packages.length > 0 && (
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px', marginBottom: '14px' }}>
                <button
                  type="button"
                  class={`btn btn-sm ${activePkg === '' ? 'btn-primary' : 'btn-secondary'}`}
                  onClick={() => setActivePkg('')}
                >
                  全部
                </button>
                {packages.map((p) => (
                  <button
                    key={p.package_id}
                    type="button"
                    class={`btn btn-sm ${activePkg === p.package_id ? 'btn-primary' : 'btn-secondary'}`}
                    onClick={() => setActivePkg(p.package_id)}
                  >
                    {p.name || p.package_id}
                    <span class="mono" style={{ opacity: 0.7 }}>
                      {p.item_count}
                    </span>
                  </button>
                ))}
              </div>
            )}
            {emoticonsPending && activeEmoticons.length === 0 ? (
              <LoadingState />
            ) : activeEmoticons.length === 0 ? (
              <EmptyState icon={Smile} text="暂无已归档表情" />
            ) : (
              <>
                <div
                  style={{
                    display: 'grid',
                    gridTemplateColumns: 'repeat(auto-fill, minmax(76px, 1fr))',
                    gap: '10px',
                  }}
                >
                  {activeEmoticons.map((e) => (
                    <button
                      key={e.md5}
                      type="button"
                      title={e.caption || '表情'}
                      aria-label={e.caption || '表情'}
                      onClick={() =>
                        e.blob_sha256 &&
                        onOpenLightbox?.({
                          kind: 'image',
                          sha256: e.blob_sha256,
                          filename: e.caption || '表情',
                        })
                      }
                      style={{
                        padding: '8px',
                        border: 0,
                        borderRadius: '12px',
                        background: 'var(--paper)',
                        display: 'flex',
                        flexDirection: 'column',
                        alignItems: 'center',
                        gap: '4px',
                        cursor: e.blob_sha256 ? 'pointer' : 'default',
                      }}
                    >
                      {e.blob_sha256 ? (
                        <img
                          src={blobUrl(e.blob_sha256, { thumb: 240 })}
                          alt={e.caption || ''}
                          loading="lazy"
                          decoding="async"
                          style={{ width: '56px', height: '56px', objectFit: 'contain' }}
                        />
                      ) : (
                        <div
                          class="subtle"
                          style={{
                            width: '56px',
                            height: '56px',
                            display: 'flex',
                            alignItems: 'center',
                            justifyContent: 'center',
                            fontSize: '11px',
                          }}
                        >
                          未离线
                        </div>
                      )}
                      {e.caption && (
                        <span class="subtle truncate" style={{ maxWidth: '100%', fontSize: '11px' }}>
                          {e.caption}
                        </span>
                      )}
                    </button>
                  ))}
                </div>
                <InfiniteScrollFooter
                  hasMore={emoticonsQuery.hasMore}
                  loading={emoticonsQuery.loadingMore}
                  error={Boolean(emoticonsQuery.moreError)}
                  cursor={`${activePkg}:${activeEmoticons.length}`}
                  onLoadMore={() => void emoticonsQuery.loadMore()}
                  endText={`已加载全部 ${activeEmoticons.length.toLocaleString('en-US')} 个表情`}
                />
              </>
            )}
          </div>
        )}

        {tab === 'requests' && (
          <div class="card" style={{ padding: '16px 20px' }}>
            <div
              style={{
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '10px',
                marginBottom: '14px',
              }}
            >
              <div style={{ width: '240px' }}>
                <SegmentedControl
                  ariaLabel="好友验证方向"
                  value={reqDir}
                  onChange={setReqDir}
                  items={[
                    { value: 'all', label: '全部' },
                    { value: 'in', label: '收到' },
                    { value: 'out', label: '我发出' },
                  ]}
                />
              </div>
              <div
                class="find-field"
                style={{ width: 'min(260px, 100%)', borderRadius: '9999px' }}
              >
                <Search size={14} class="subtle" aria-hidden="true" />
                <input
                  type="text"
                  value={reqQ}
                  onInput={(e) => setReqQ(e.currentTarget.value)}
                  placeholder="搜索昵称、验证语…"
                  aria-label="筛选好友验证记录"
                />
                {reqQ && (
                  <button
                    type="button"
                    class="icon-btn"
                    style={{ width: '22px', height: '22px' }}
                    aria-label="清空"
                    onClick={() => setReqQ('')}
                  >
                    <X size={13} aria-hidden="true" />
                  </button>
                )}
              </div>
            </div>

            {(() => {
              if (requestsQuery.loading || requests === null) {
                return <LoadingState />;
              }
              const qLow = reqQ.trim().toLowerCase();
              const filteredReqs = requests.filter((r) => {
                if (reqDir === 'in' && r.is_sender) return false;
                if (reqDir === 'out' && !r.is_sender) return false;
                if (!qLow) return true;
                const name = (r.display_name || r.remark || r.username || '').toLowerCase();
                const content = (r.content || '').toLowerCase();
                const scene = (formatFriendScene(r.scene) || '').toLowerCase();
                return name.includes(qLow) || content.includes(qLow) || scene.includes(qLow);
              });

              if (filteredReqs.length === 0) {
                return <EmptyState icon={UserPlus} text="暂无匹配的好友验证记录" />;
              }

              return (
                <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
                  {filteredReqs.map((r) => {
                    const isStranger = r.username?.endsWith('@stranger');
                    const title =
                      r.display_name && r.display_name !== r.username
                        ? r.display_name
                        : r.remark || (isStranger ? '陌生人' : r.username);
                    const sceneLabel = formatFriendScene(r.scene);
                    return (
                      <div
                        key={r.id}
                        style={{
                          display: 'flex',
                          alignItems: 'flex-start',
                          gap: '12px',
                          padding: '11px 14px',
                          borderRadius: '14px',
                          background: 'var(--sunken)',
                        }}
                      >
                        <Avatar
                          id={r.username}
                          name={title}
                          sha256={r.avatar_sha256}
                          size={38}
                        />
                        <div style={{ flex: 1, minWidth: 0 }}>
                          <div
                            style={{
                              display: 'flex',
                              alignItems: 'center',
                              flexWrap: 'wrap',
                              gap: '6px',
                            }}
                          >
                            <strong style={{ color: 'var(--ink)' }}>{title}</strong>
                            <span class={`chip ${r.is_sender ? 'jade' : ''}`}>
                              {r.is_sender ? '我发出' : '收到'}
                            </span>
                            {sceneLabel && <span class="chip">{sceneLabel}</span>}
                            {isStranger && <span class="chip">陌生人</span>}
                          </div>
                          <div
                            class="muted"
                            style={{
                              fontSize: 'var(--fs-meta)',
                              marginTop: '4px',
                              lineHeight: 1.5,
                            }}
                          >
                            {r.content || '请求添加好友'}
                          </div>
                        </div>
                        <span
                          class="mono subtle"
                          style={{
                            fontSize: 'var(--fs-micro)',
                            whiteSpace: 'nowrap',
                            marginTop: '2px',
                          }}
                        >
                          {fmtShortDate(r.ts)}
                        </span>
                      </div>
                    );
                  })}
                </div>
              );
            })()}
          </div>
        )}

        {tab === 'solitaires' && (
          <div class="card" style={{ padding: '16px 20px' }}>
            {solitairesQuery.loading || solitaires === null ? (
              <LoadingState />
            ) : solitaires.length === 0 ? (
              <EmptyState icon={ListOrdered} text="暂无群接龙记录" />
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: '12px' }}>
                {solitaires.map((s) => (
                  <div
                    key={s.sid}
                    style={{
                      padding: '14px 16px',
                      borderRadius: '12px',
                      background: 'var(--paper)',
                    }}
                  >
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'center',
                        gap: '8px',
                        marginBottom: '6px',
                      }}
                    >
                      <div
                        style={{ display: 'flex', alignItems: 'center', gap: '8px', minWidth: 0 }}
                      >
                        <strong class="truncate">{s.title || '群接龙'}</strong>
                        {s.room_title &&
                          (s.room_id ? (
                            <button
                              type="button"
                              class="chip truncate press"
                              style={{ maxWidth: '220px', border: 0, cursor: 'pointer' }}
                              title={`打开会话 ${s.room_title}`}
                              onClick={() => navigate(`/chat/${encodeURIComponent(s.room_id!)}`)}
                            >
                              {s.room_title}
                            </button>
                          ) : (
                            <span class="chip truncate" style={{ maxWidth: '220px' }}>
                              {s.room_title}
                            </span>
                          ))}
                      </div>
                      <span
                        class="mono subtle"
                        style={{ fontSize: 'var(--fs-micro)', whiteSpace: 'nowrap' }}
                      >
                        {fmtShortDate(s.active_ts)}
                      </span>
                    </div>
                    {s.header && s.header !== s.title && (
                      <div
                        class="muted"
                        style={{
                          fontSize: 'var(--fs-small)',
                          marginBottom: '6px',
                          whiteSpace: 'pre-line',
                        }}
                      >
                        {s.header}
                      </div>
                    )}
                    <div
                      class="msg-text"
                      style={{ fontSize: 'var(--fs-small)', whiteSpace: 'pre-line' }}
                    >
                      {s.content}
                    </div>
                    {s.footer && (
                      <div
                        class="subtle"
                        style={{ fontSize: 'var(--fs-meta)', marginTop: '6px' }}
                      >
                        {s.footer}
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
