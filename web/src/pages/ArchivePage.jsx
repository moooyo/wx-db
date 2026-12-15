import { useEffect, useState } from 'preact/hooks';
import { HardDrive, ShieldCheck, Cpu, Smile, UserPlus, ListOrdered } from 'lucide-preact';
import { apiJson, blobUrl, fmtFullDateTime, fmtShortDate, fmtTime } from '../lib/api';
import { Avatar, EmptyState, LoadingState, Odometer, SegmentedControl } from '../components/Motion';

export function ArchivePage() {
  const [status, setStatus] = useState(null);
  const [tab, setTab] = useState('emoticons');
  const [packages, setPackages] = useState([]);
  const [emoticons, setEmoticons] = useState([]);
  const [activePkg, setActivePkg] = useState('');
  const [requests, setRequests] = useState([]);
  const [solitaires, setSolitaires] = useState([]);
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    let alive = true;
    Promise.all([
      apiJson('/api/status'),
      apiJson('/api/emoticons/packages'),
      apiJson('/api/emoticons?limit=120'),
      apiJson('/api/friend-requests'),
      apiJson('/api/solitaires'),
    ])
      .then(([st, pkgs, ems, reqs, sols]) => {
        if (!alive) return;
        setStatus(st);
        setPackages(pkgs || []);
        setEmoticons(ems || []);
        setRequests(reqs || []);
        setSolitaires(sols || []);
      })
      .catch(() => {})
      .finally(() => alive && setLoading(false));
    return () => {
      alive = false;
    };
  }, []);

  const selectPkg = async (pid) => {
    setActivePkg(pid);
    const q = pid ? `?package_id=${encodeURIComponent(pid)}&limit=160` : '?limit=120';
    const res = await apiJson(`/api/emoticons${q}`);
    setEmoticons(res || []);
  };

  if (loading || !status) {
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
  const pct = (done, total) => (total > 0 ? `${Math.round((done / total) * 100)}%` : '0%');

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
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: '8px', fontSize: 'var(--fs-meta)' }}>
            <span class="pulse" aria-hidden="true" />
            <span class="mono subtle">已同步 {syncTime}</span>
          </div>
        </div>

        {/* 5 Stat Cards with Odometer */}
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

        {/* Verification & Honest Enrichment Metrics */}
        <div class="card-grid-2" style={{ marginBottom: '26px' }}>
          <section class="card" style={{ padding: '20px 22px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '14px' }}>
              <ShieldCheck size={17} aria-hidden="true" />
              <strong style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>校验与备份</strong>
            </div>
            <div style={{ display: 'grid', gridTemplateColumns: '110px 1fr', gap: '10px', fontSize: 'var(--fs-small)' }}>
              <span class="subtle">完整性校验</span>
              <span class="mono">
                {status.last_verify_ms ? fmtFullDateTime(Math.floor(status.last_verify_ms / 1000)) : '尚未校验'}
              </span>
              <span class="subtle">最近备份</span>
              <span>
                {status.last_backup_ms ? (
                  <span class="mono">{fmtFullDateTime(Math.floor(status.last_backup_ms / 1000))}</span>
                ) : (
                  <span class="chip warn">尚未备份</span>
                )}
              </span>
              <span class="subtle">文件健康</span>
              <span class="mono">
                损坏 {status.corrupt_blobs} · 缺失 {status.blobs_missing} · 已清除 {status.blobs_purged}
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
                <span class="mono subtle">待同步 {idx.dirty_count}</span>
              </span>
            </div>
          </section>

          <section class="card" style={{ padding: '20px 22px' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: '8px', marginBottom: '14px' }}>
              <Cpu size={17} aria-hidden="true" />
              <strong style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>本地增强覆盖</strong>
            </div>
            <div style={{ display: 'grid', gridTemplateColumns: '110px 1fr', gap: '10px', fontSize: 'var(--fs-small)' }}>
              <span class="subtle">图片文字 OCR</span>
              <span class="mono">
                {enr.ocr_done ?? 0} / {enr.ocr_total ?? 0}{' '}
                <span class="chip">{pct(enr.ocr_done || 0, enr.ocr_total || 0)}</span>
              </span>
              <span class="subtle">语音转写</span>
              <span class="mono">
                {enr.voice_done ?? 0} / {enr.voice_total ?? 0}{' '}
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
              <span class="mono">{status.articles_pending} 篇</span>
            </div>
          </section>
        </div>

        {/* Emoticons, Friend Requests, Solitaires */}
        <div style={{ marginBottom: '16px', maxWidth: '420px' }}>
          <SegmentedControl
            ariaLabel="档案附属记录"
            value={tab}
            onChange={setTab}
            items={[
              { value: 'emoticons', label: '表情', count: emoticons.length },
              { value: 'requests', label: '好友申请', count: requests.length },
              { value: 'solitaires', label: '群接龙', count: solitaires.length },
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
                  onClick={() => selectPkg('')}
                >
                  全部
                </button>
                {packages.map((p) => (
                  <button
                    key={p.package_id}
                    type="button"
                    class={`btn btn-sm ${activePkg === p.package_id ? 'btn-primary' : 'btn-secondary'}`}
                    onClick={() => selectPkg(p.package_id)}
                  >
                    {p.name || p.package_id}
                    <span class="mono" style={{ opacity: .7 }}>
                      {p.item_count}
                    </span>
                  </button>
                ))}
              </div>
            )}
            {emoticons.length === 0 ? (
              <EmptyState icon={Smile} text="暂无已归档表情" />
            ) : (
              <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(76px, 1fr))', gap: '10px' }}>
                {emoticons.map((e) => (
                  <div
                    key={e.md5}
                    title={e.caption || e.md5}
                    style={{
                      padding: '8px',
                      borderRadius: '12px',
                      background: 'var(--paper)',
                      display: 'flex',
                      flexDirection: 'column',
                      alignItems: 'center',
                      gap: '4px',
                    }}
                  >
                    {e.blob_sha256 ? (
                      <img
                        src={blobUrl(e.blob_sha256)}
                        alt={e.caption || ''}
                        loading="lazy"
                        style={{ width: '56px', height: '56px', objectFit: 'contain' }}
                      />
                    ) : (
                      <div class="subtle" style={{ width: '56px', height: '56px', display: 'flex', alignItems: 'center', justifyContent: 'center', fontSize: '11px' }}>
                        未离线
                      </div>
                    )}
                    {e.caption && (
                      <span class="subtle truncate" style={{ maxWidth: '100%', fontSize: '11px' }}>
                        {e.caption}
                      </span>
                    )}
                  </div>
                ))}
              </div>
            )}
          </div>
        )}

        {tab === 'requests' && (
          <div class="card" style={{ padding: '16px 20px' }}>
            {requests.length === 0 ? (
              <EmptyState icon={UserPlus} text="暂无好友申请记录" />
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: '10px' }}>
                {requests.map((r) => (
                  <div
                    key={r.id}
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: '12px',
                      padding: '10px 12px',
                      borderRadius: '12px',
                      background: 'var(--paper)',
                    }}
                  >
                    <Avatar id={r.username} name={r.display_name} sha256={r.avatar_sha256} size={36} />
                    <div style={{ flex: 1, minWidth: 0 }}>
                      <div style={{ fontWeight: 600 }}>{r.display_name}</div>
                      <div class="muted" style={{ fontSize: 'var(--fs-meta)' }}>
                        {r.content || '请求添加好友'}
                      </div>
                    </div>
                    <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                      {fmtShortDate(r.ts)}
                    </span>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}

        {tab === 'solitaires' && (
          <div class="card" style={{ padding: '16px 20px' }}>
            {solitaires.length === 0 ? (
              <EmptyState icon={ListOrdered} text="暂无群接龙记录" />
            ) : (
              <div style={{ display: 'flex', flexDirection: 'column', gap: '12px' }}>
                {solitaires.map((s) => (
                  <div
                    key={s.sid}
                    style={{ padding: '12px 14px', borderRadius: '12px', background: 'var(--paper)' }}
                  >
                    <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '6px' }}>
                      <strong>{s.title || s.room_title || '群接龙'}</strong>
                      <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                        {fmtShortDate(s.active_ts)}
                      </span>
                    </div>
                    <div class="msg-text" style={{ fontSize: 'var(--fs-small)' }}>
                      {s.content}
                    </div>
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
