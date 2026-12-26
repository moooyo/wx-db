import { Download, Play } from 'lucide-preact';
import { blobUrl, fmtBytes, fmtDuration, isPlayableVideo } from '../../lib/api';
import type { AttachmentRow, LightboxMedia, WebMessageRow } from '../../lib/ui-types';
import { VoicePlayer } from '../Overlays';

export function StickerCard({ sha256, alt }: { sha256: string; alt: string }) {
  return <img src={blobUrl(sha256)} alt={alt} loading="lazy" class="stkr" />;
}

function fitPicStyle(
  width: number | null | undefined,
  height: number | null | undefined,
  maxWidth: number
): { width: string; maxWidth: string; aspectRatio: string } {
  const ratio = width && height && width > 0 && height > 0 ? width / height : 1.4;
  const clamped = Math.max(0.45, Math.min(2.4, ratio));
  const w = clamped >= 1 ? maxWidth : Math.round(maxWidth * 1.1 * clamped);
  return {
    width: `${Math.max(120, Math.min(maxWidth, w))}px`,
    maxWidth: '100%',
    aspectRatio: String(clamped),
  };
}

export function LivePhotoCard({
  imageSha,
  liveVideoSha,
  width,
  height,
  onOpenLightbox,
}: {
  imageSha: string;
  liveVideoSha: string | null;
  width?: number | null;
  height?: number | null;
  onOpenLightbox: (rect: DOMRect) => void;
}) {
  return (
    <button
      type="button"
      class="pic"
      data-thumb-sha={imageSha}
      aria-label="查看实况照片"
      style={fitPicStyle(width, height, 280)}
      onClick={(e) => onOpenLightbox(e.currentTarget.getBoundingClientRect())}
    >
      <img src={blobUrl(imageSha, { thumb: 480 })} alt="实况照片" loading="lazy" />
      {liveVideoSha && <span class="tagc">实况</span>}
    </button>
  );
}

export function MessageAttachments({
  message: m,
  roomId,
  hasForwardItems,
  isOcrOpen,
  onToggleOcr,
  onOpenLightbox,
}: {
  message: WebMessageRow;
  roomId: string;
  hasForwardItems: boolean;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
}) {
  const attachments: AttachmentRow[] = m.attachments || [];
  if (attachments.length === 0) return null;

  const liveVideo = attachments.find(
    (x) => x.role === 'live_video' || x.slot === 'main_live_video'
  );
  const ocrKey = String(m.id);

  return (
    <>
      {attachments.map((a) => {
        if (a.role === 'live_video' || a.slot === 'main_live_video') return null;
        if (
          m.msg_type === 49 &&
          m.sub_type === 19 &&
          hasForwardItems &&
          a.slot?.startsWith('fwd_')
        ) {
          return null;
        }

        if (a.role === 'image') {
          const sha = a.blob_sha256 || a.thumb_sha256;
          const pairedLiveSha = liveVideo?.blob_sha256 || null;
          return (
            <div key={a.slot} style={{ display: 'flex', flexDirection: 'column', gap: '4px', alignItems: m.outgoing ? 'flex-end' : 'flex-start' }}>
              {sha ? (
                <button
                  type="button"
                  class="pic"
                  data-thumb-sha={a.blob_sha256 || sha}
                  aria-label={`查看${m.sender_name || ''}发的${pairedLiveSha ? '实况照片' : '图片'}`}
                  style={fitPicStyle(a.width, a.height, pairedLiveSha ? 280 : 260)}
                  onClick={(e) =>
                    onOpenLightbox({
                      sha256: a.blob_sha256 || sha,
                      thumbSha256: a.thumb_sha256,
                      liveVideoSha256: pairedLiveSha,
                      kind: 'image',
                      roomId,
                      messageId: m.id,
                      senderName: m.sender_name,
                      senderAvatar: m.sender_avatar,
                      sentTs: m.sent_ts,
                      width: a.width,
                      height: a.height,
                      originRect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                >
                  <img
                    src={blobUrl(a.thumb_sha256 || sha, { thumb: 480 })}
                    alt={pairedLiveSha ? '实况照片' : '图片'}
                    loading="lazy"
                  />
                  {pairedLiveSha && <span class="tagc">实况</span>}
                </button>
              ) : (
                <span class="chip">图片未离线</span>
              )}

              {a.ocr_text && (
                <>
                  <button
                    type="button"
                    class="txb"
                    style={{ marginTop: '4px', padding: '2px 2px', fontSize: '13px' }}
                    aria-expanded={isOcrOpen}
                    onClick={() => onToggleOcr(ocrKey)}
                  >
                    {isOcrOpen ? '收起图中文字' : '查看图中文字'}
                  </button>
                  <div class={`exp ${isOcrOpen ? 'on' : ''}`}>
                    <div>
                      <div class="msg-bubble" style={{ fontSize: '13.5px', background: 'var(--bub)', color: 'var(--ink)' }}>
                        {a.ocr_text}
                      </div>
                    </div>
                  </div>
                </>
              )}
            </div>
          );
        }

        if (a.role === 'voice') {
          return (
            <VoicePlayer
              key={a.slot}
              sha256={a.blob_sha256}
              durationMs={a.duration_ms}
              transcriptText={a.transcript_text}
              segmentsJson={a.transcript_segments_json}
            />
          );
        }

        if (a.role === 'video') {
          const playable = isPlayableVideo(a);
          const poster = a.thumb_sha256 || (!playable ? a.blob_sha256 : null);
          const openSha = playable ? a.blob_sha256 : poster;
          const canOpen = Boolean(openSha);
          return canOpen && openSha ? (
            <button
              key={a.slot}
              type="button"
              class="pic"
              data-thumb-sha={openSha}
              aria-label={playable ? '播放视频' : '查看视频封面'}
              style={fitPicStyle(a.width, a.height, 280)}
              onClick={(e) =>
                onOpenLightbox({
                  sha256: openSha,
                  thumbSha256: poster,
                  kind: 'video',
                  coverOnly: !playable,
                  notice: playable ? undefined : '视频没有存下来，只有封面',
                  durationMs: a.duration_ms,
                  roomId,
                  messageId: m.id,
                  senderName: m.sender_name,
                  senderAvatar: m.sender_avatar,
                  sentTs: m.sent_ts,
                  width: a.width,
                  height: a.height,
                  originRect: e.currentTarget.getBoundingClientRect(),
                })
              }
            >
              {poster ? (
                <img src={blobUrl(poster, { thumb: 480 })} alt="视频封面" loading="lazy" />
              ) : (
                <div style={{ width: '100%', height: '100%', background: '#1D1D1F' }} />
              )}
              {playable && (
                <span class="play" aria-hidden="true">
                  <Play size={18} fill="currentColor" strokeWidth={1.5} style={{ marginLeft: '2px' }} />
                </span>
              )}
              <span class="tagc">
                {playable
                  ? a.duration_ms
                    ? fmtDuration(a.duration_ms)
                    : '视频'
                  : '仅封面'}
              </span>
            </button>
          ) : (
            <span key={a.slot} class="chip">
              视频未离线
            </span>
          );
        }

        const fname = a.filename || '文件';
        const ext = fname.includes('.')
          ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
          : 'FILE';
        const downloadable =
          Boolean(a.blob_sha256) && a.blob_status !== 'missing' && a.blob_status !== 'purged';
        const inner = (
          <>
            <span class="rm-file-badge">{ext}</span>
            <span class="grow">
              <b
                class="t2"
                style={{
                  fontWeight: 600,
                  color: 'var(--ink)',
                  lineHeight: 1.4,
                  overflowWrap: 'anywhere',
                }}
              >
                {fname}
              </b>
              <span class="mono micro" style={{ display: 'block', marginTop: '2px' }}>
                {a.bytes != null ? fmtBytes(a.bytes) : '离线文件'}
              </span>
            </span>
          </>
        );
        if (!downloadable) {
          return (
            <div key={a.slot} class="rm-file unavailable">
              {inner}
              <span class="chip">{a.blob_status === 'purged' ? '已清理' : '缺失'}</span>
            </div>
          );
        }
        return (
          <a
            key={a.slot}
            href={blobUrl(a.blob_sha256, { raw: true })}
            download={fname}
            target="_blank"
            rel="noopener noreferrer"
            class="rm-file"
          >
            {inner}
            <span class="rm-file-action" aria-hidden="true">
              <Download size={15} />
            </span>
          </a>
        );
      })}
    </>
  );
}
