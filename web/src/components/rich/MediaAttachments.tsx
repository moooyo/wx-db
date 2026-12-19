import { useRef, useState } from 'preact/hooks';
import { CircleDot, Download, Film, Play, ScanText } from 'lucide-preact';
import { blobUrl, fmtBytes, isPlayableVideo } from '../../lib/api';
import type { AttachmentRow, LightboxMedia, WebMessageRow } from '../../lib/ui-types';
import { SheenCard } from '../Motion';
import { VoicePlayer } from '../Overlays';

export function StickerCard({ sha256, alt }: { sha256: string; alt: string }) {
  return (
    <div
      style={{
        marginTop: '4px',
        display: 'inline-flex',
        flexDirection: 'column',
        gap: '4px',
      }}
    >
      <img
        src={blobUrl(sha256)}
        alt={alt}
        loading="lazy"
        style={{
          width: '108px',
          height: '108px',
          objectFit: 'contain',
          borderRadius: '14px',
          background: 'var(--paper-2)',
          padding: '6px',
          boxShadow: 'var(--ring-soft)',
        }}
      />
    </div>
  );
}

function fitMessageImageBox(
  width: number | null | undefined,
  height: number | null | undefined
): { width?: number; height?: number } {
  if (!width || !height || width <= 0 || height <= 0) return {};
  const scale = Math.min(1, 320 / width, 260 / height);
  return {
    width: Math.max(1, Math.round(width * scale)),
    height: Math.max(1, Math.round(height * scale)),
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
  onOpenLightbox: () => void;
}) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const [liveActive, setLiveActive] = useState(false);
  const [videoArmed, setVideoArmed] = useState(false);
  const [withSound, setWithSound] = useState(false);

  // Only attach and load the live video blob on hover/click to avoid HEVC transcode storms.
  const startLive = (unmuted = false) => {
    setWithSound(unmuted);
    setVideoArmed(true);
    setLiveActive(true);
    requestAnimationFrame(() => {
      const v = videoRef.current;
      if (!v || !liveVideoSha) return;
      if (!v.getAttribute('src')) {
        v.src = blobUrl(liveVideoSha);
      }
      v.muted = !unmuted;
      if (v.readyState >= 1) v.currentTime = 0;
      v.play().catch(() => {
        v.muted = true;
        v.play().catch(() => {});
      });
    });
  };

  const stopLive = () => {
    const v = videoRef.current;
    if (v) {
      v.pause();
      if (v.readyState >= 1) v.currentTime = 0;
    }
    setLiveActive(false);
    setWithSound(false);
  };

  const imgBox = fitMessageImageBox(width, height);

  return (
    <div
      class={`rm-live-wrap ${liveActive ? 'playing' : ''}`}
      onMouseEnter={() => liveVideoSha && startLive(false)}
      onMouseLeave={() => liveVideoSha && stopLive()}
    >
      <SheenCard
        className={`msg-img-card rm-live-card ${liveActive ? 'playing' : ''}`}
        onClick={onOpenLightbox}
      >
        <img
          src={blobUrl(imageSha, { thumb: 480 })}
          alt="实况照片"
          loading="lazy"
          width={imgBox.width}
          height={imgBox.height}
        />
        {liveVideoSha && (
          <video
            ref={videoRef}
            class={`rm-live-video ${liveActive ? 'visible' : ''}`}
            src={videoArmed ? blobUrl(liveVideoSha) : undefined}
            muted={!withSound}
            playsInline
            loop
            preload="none"
          />
        )}
      </SheenCard>
      {liveVideoSha && (
        <button
          type="button"
          class={`rm-live-badge ${liveActive ? 'active' : ''}`}
          aria-label={liveActive ? '停止播放实况' : '播放实况照片'}
          title="悬停或点击播放实况"
          onClick={() => {
            if (liveActive) stopLive();
            else startLive(true);
          }}
        >
          <CircleDot size={12} aria-hidden="true" />
          <span>实况</span>
        </button>
      )}
    </div>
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
        if (a.role === 'live_video' || a.slot === 'main_live_video') {
          return null;
        }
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
          const imgBox = fitMessageImageBox(a.width, a.height);
          return (
            <div key={a.slot} class="msg-img-wrap">
              {sha ? (
                pairedLiveSha ? (
                  <LivePhotoCard
                    imageSha={sha}
                    liveVideoSha={pairedLiveSha}
                    width={a.width}
                    height={a.height}
                    onOpenLightbox={() =>
                      onOpenLightbox({
                        sha256: a.blob_sha256 || sha,
                        liveVideoSha256: pairedLiveSha,
                        kind: 'image',
                        roomId,
                        messageId: m.id,
                      })
                    }
                  />
                ) : (
                  <SheenCard
                    className="msg-img-card"
                    onClick={() =>
                      onOpenLightbox({
                        sha256: a.blob_sha256 || sha,
                        kind: 'image',
                        roomId,
                        messageId: m.id,
                      })
                    }
                  >
                    <img
                      src={blobUrl(sha, { thumb: 480 })}
                      alt="图片"
                      loading="lazy"
                      width={imgBox.width}
                      height={imgBox.height}
                    />
                  </SheenCard>
                )
              ) : (
                <span class="chip">图片未离线</span>
              )}
              {a.ocr_text && (
                <div>
                  <button
                    type="button"
                    class="chip kind-ocr press"
                    style={{ border: 0, cursor: 'pointer' }}
                    onClick={() => onToggleOcr(ocrKey)}
                  >
                    <ScanText size={11} aria-hidden="true" />
                    {isOcrOpen ? '收起图片文字' : '图片文字'}
                  </button>
                  {isOcrOpen && <div class="rm-ocr-reveal">{a.ocr_text}</div>}
                </div>
              )}
            </div>
          );
        }

        if (a.role === 'voice') {
          return <VoicePlayer key={a.slot} attachment={a} />;
        }

        if (a.role === 'video') {
          const playable = isPlayableVideo(a);
          const poster = a.thumb_sha256 || (!playable ? a.blob_sha256 : null);
          const canOpen = playable || Boolean(poster);
          const openSha = playable ? a.blob_sha256 : poster;
          return (
            <SheenCard
              key={a.slot}
              as={canOpen ? 'button' : 'div'}
              className="rm-finder"
              style={{
                padding: 0,
                overflow: 'hidden',
                width: 'min(280px, 100%)',
                cursor: canOpen ? 'pointer' : 'default',
              }}
              title={
                playable
                  ? '播放视频'
                  : poster
                    ? '仅封面，原视频未下载（点击查看封面）'
                    : '视频未离线'
              }
              onClick={
                canOpen && openSha
                  ? () =>
                      onOpenLightbox(
                        playable
                          ? {
                              sha256: openSha,
                              kind: 'video',
                              roomId,
                              messageId: m.id,
                            }
                          : {
                              sha256: openSha,
                              kind: 'image',
                              alt: '视频封面（原视频未下载）',
                              notice: '仅封面 · 原视频未下载',
                              roomId,
                              messageId: m.id,
                            }
                      )
                  : undefined
              }
            >
              <div style={{ position: 'relative', height: '160px', background: '#171716' }}>
                {poster && (
                  <img
                    src={blobUrl(poster, { thumb: 480 })}
                    alt="视频封面"
                    style={{
                      width: '100%',
                      height: '100%',
                      objectFit: 'cover',
                      display: 'block',
                      opacity: playable ? 0.88 : 0.76,
                    }}
                  />
                )}
                {playable ? (
                  <span
                    style={{
                      position: 'absolute',
                      left: '50%',
                      top: '50%',
                      transform: 'translate(-50%, -50%)',
                      width: '44px',
                      height: '44px',
                      borderRadius: '50%',
                      background: 'rgba(255, 255, 255, .24)',
                      backdropFilter: 'blur(12px)',
                      boxShadow: 'inset 0 1px 0 rgba(255,255,255,.55)',
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'center',
                      color: '#fff',
                    }}
                  >
                    <Play size={18} fill="currentColor" aria-hidden="true" />
                  </span>
                ) : (
                  <span class={`rm-video-badge ${poster ? 'corner' : 'center'}`}>
                    <Film size={12} aria-hidden="true" />
                    <span>{poster ? '仅封面 · 未下载' : '视频未离线'}</span>
                  </span>
                )}
                {a.duration_ms != null && a.duration_ms > 0 && (
                  <span
                    class="mono"
                    style={{
                      position: 'absolute',
                      right: '10px',
                      bottom: '8px',
                      fontSize: '11px',
                      padding: '2px 7px',
                      borderRadius: '6px',
                      background: 'rgba(14,14,13,.65)',
                      backdropFilter: 'blur(6px)',
                    }}
                  >
                    {Math.round(a.duration_ms / 1000)}s
                  </span>
                )}
              </div>
            </SheenCard>
          );
        }

        const fname = a.filename || '文件';
        const ext = fname.includes('.')
          ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
          : 'FILE';
        const downloadable =
          Boolean(a.blob_sha256) && a.blob_status !== 'missing' && a.blob_status !== 'purged';
        const fileMeta = (
          <>
            <span class="rm-file-badge">{ext}</span>
            <div style={{ flex: 1, minWidth: 0 }}>
              <div class="truncate" style={{ color: 'var(--ink)', fontWeight: 550 }}>
                {fname}
              </div>
              <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)', marginTop: '3px' }}>
                {a.bytes != null ? fmtBytes(a.bytes) : '离线文件'}
              </div>
            </div>
          </>
        );
        if (!downloadable) {
          return (
            <div key={a.slot} class="rm-file unavailable">
              {fileMeta}
              <span class="chip" style={{ flexShrink: 0 }}>
                {a.blob_status === 'purged' ? '已清理' : '文件缺失'}
              </span>
            </div>
          );
        }
        return (
          <a
            key={a.slot}
            href={blobUrl(a.blob_sha256, { raw: true })}
            target="_blank"
            rel="noopener noreferrer"
            class="rm-file sheen"
            title={`下载 ${fname}`}
          >
            {fileMeta}
            <span class="rm-file-action" aria-hidden="true">
              <Download size={15} />
            </span>
          </a>
        );
      })}
    </>
  );
}
