import { Fragment } from 'react';
import { Surface } from '../../glass/ui';
import {
  blobUrl,
  fmtBytes,
  fmtDuration,
  isPlayableVideo,
  sanitizeDownloadFilename,
} from '../../lib/api';
import type { AttachmentRow, LightboxMedia, WebMessageRow } from '../../lib/ui-types';
import { VoicePlayer } from '../VoicePlayer';

export function StickerCard({ sha256, alt }: { sha256: string; alt: string }) {
  return <img src={blobUrl(sha256)} alt={alt} loading="lazy" className="stkr" />;
}

function isBlobUnavailable(status: string | null | undefined): boolean {
  return status === 'missing' || status === 'purged';
}

export function GoneMediaCard({ label }: { label: string }) {
  return (
    <div className="rm rm-gone">
      <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
        <path d="M4 7.500v10A1.500 1.500 0 0 0 5.500 19h11M8 5h10.500A1.500 1.500 0 0 1 20 6.500V17M4 16l4.500-4.500 5 5M4 4l16 16" />
      </svg>
      {label}
    </div>
  );
}

export function UnsavedFileCard({
  filename,
  bytes = null,
  status = '未保存',
}: {
  filename: string;
  bytes?: number | null;
  status?: string;
}) {
  const fname = sanitizeDownloadFilename(filename, '文件');
  const ext = fname.includes('.')
    ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
    : 'FILE';
  return (
    <div className="rm rm-file">
      <span className="rm-file-badge">{ext}</span>
      <span className="grow">
        <b className="t2" title={fname}>
          {fname}
        </b>
        <span className="mono micro">{bytes != null ? fmtBytes(bytes) : '离线文件'}</span>
      </span>
      <span className="chip">{status}</span>
    </div>
  );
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

export function MessageAttachments({
  message: m,
  roomId,
  hasForwardItems,
  consumedSlot = null,
  isOcrOpen,
  onToggleOcr,
  onOpenViewer,
}: {
  message: WebMessageRow;
  roomId: string;
  hasForwardItems: boolean;
  consumedSlot?: string | null;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenViewer: (media: LightboxMedia) => void;
}) {
  const attachments: AttachmentRow[] = m.attachments || [];
  if (attachments.length === 0) return null;

  const liveVideo = attachments.find(
    (x) => x.role === 'live_video' || x.slot === 'main_live_video'
  );
  const ocrKey = String(m.id);

  const visible = attachments.filter((a) => {
    if (a.role === 'live_video' || a.slot === 'main_live_video') return false;
    if (consumedSlot && a.slot === consumedSlot) return false;
    if (
      m.msg_type === 49 &&
      m.sub_type === 19 &&
      hasForwardItems &&
      a.slot?.startsWith('fwd_')
    ) {
      return false;
    }
    return true;
  });

  // Group multi-image messages into `.alb` grid (2/4 -> `.alb.n2`, 3+ -> `.alb`)
  const multiImages = visible.filter(
    (a) =>
      a.role === 'image' &&
      !isBlobUnavailable(a.blob_status) &&
      Boolean(a.blob_sha256 || a.thumb_sha256)
  );
  const renderAsAlbum = multiImages.length > 1;
  const multiOcrText = renderAsAlbum
    ? multiImages
        .map((a) => (a.ocr_text || '').trim())
        .filter(Boolean)
        .join('\n\n')
    : '';
  const nonAlbum = renderAsAlbum ? visible.filter((a) => !multiImages.includes(a)) : visible;

  return (
    <>
      {renderAsAlbum && (
        <>
          <div className={`alb${multiImages.length === 2 || multiImages.length === 4 ? ' n2' : ''}`}>
            {multiImages.map((a) => {
              const sha = (a.blob_sha256 || a.thumb_sha256)!;
              return (
                <button
                  key={a.slot}
                  type="button"
                  className="pic"
                  data-thumb-mid={m.id}
                  data-thumb-sha={a.blob_sha256 || sha}
                  aria-label="查看图片"
                  onClick={(e) =>
                    onOpenViewer({
                      sha256: a.blob_sha256 || sha,
                      thumbSha256: a.thumb_sha256,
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
                    alt=""
                    loading="lazy"
                  />
                </button>
              );
            })}
          </div>
          {multiOcrText && (
            <>
              <button
                type="button"
                className="ocr"
                aria-expanded={isOcrOpen}
                onClick={() => onToggleOcr(ocrKey)}
              >
                {isOcrOpen ? '收起图中文字' : '查看图中文字'}
              </button>
              <div className={`exp${isOcrOpen ? ' on' : ''}`}>
                <div>
                  <div className="msg-bubble">{multiOcrText}</div>
                </div>
              </div>
            </>
          )}
        </>
      )}

      {nonAlbum.map((a) => {
        if (a.role === 'image') {
          const sha = isBlobUnavailable(a.blob_status) ? null : a.blob_sha256 || a.thumb_sha256;
          const pairedLiveSha = liveVideo?.blob_sha256 || null;
          return (
            <Fragment key={a.slot}>
              {sha ? (
                <button
                  type="button"
                  className="pic"
                  data-thumb-mid={m.id}
                  data-thumb-sha={a.blob_sha256 || sha}
                  aria-label={`查看${m.sender_name || ''}发的${pairedLiveSha ? '实况照片' : '图片'}`}
                  style={fitPicStyle(a.width, a.height, pairedLiveSha ? 280 : 260)}
                  onClick={(e) =>
                    onOpenViewer({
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
                    alt=""
                    loading="lazy"
                  />
                  {pairedLiveSha && (
                    <Surface dark className="tagc">
                      实况
                    </Surface>
                  )}
                </button>
              ) : (
                <GoneMediaCard label="图片未保存" />
              )}

              {a.ocr_text && (
                <>
                  <button
                    type="button"
                    className="ocr"
                    aria-expanded={isOcrOpen}
                    onClick={() => onToggleOcr(ocrKey)}
                  >
                    {isOcrOpen ? '收起图中文字' : '查看图中文字'}
                  </button>
                  <div className={`exp${isOcrOpen ? ' on' : ''}`}>
                    <div>
                      <div className="msg-bubble">{a.ocr_text}</div>
                    </div>
                  </div>
                </>
              )}
            </Fragment>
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
          const blobGone = isBlobUnavailable(a.blob_status);
          const playable = isPlayableVideo(a);
          const hasPresentThumb = Boolean(
            a.thumb_sha256 && (!blobGone || a.thumb_sha256 !== a.blob_sha256)
          );
          const poster = hasPresentThumb
            ? a.thumb_sha256
            : !playable && !blobGone
              ? a.blob_sha256
              : null;
          const openSha = playable ? a.blob_sha256 : poster;
          if (!openSha) {
            return <GoneMediaCard key={a.slot} label="视频未保存" />;
          }
          return (
            <button
              key={a.slot}
              type="button"
              className="pic"
              data-thumb-mid={m.id}
              data-thumb-sha={openSha}
              aria-label={playable ? '播放视频' : '查看视频封面'}
              style={fitPicStyle(a.width, a.height, 280)}
              onClick={(e) =>
                onOpenViewer({
                  sha256: openSha,
                  thumbSha256: poster,
                  kind: 'video',
                  coverOnly: !playable,
                  notice: playable ? undefined : '视频未保存，只有封面',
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
                <img src={blobUrl(poster, { thumb: 480 })} alt="" loading="lazy" />
              ) : (
                <div style={{ width: '100%', height: '100%', background: '#1D1D1F' }} />
              )}
              {playable && (
                <Surface dark className="play">
                  <svg viewBox="0 0 24 24" width="26" height="26" aria-hidden="true">
                    <path
                      fill="currentColor"
                      stroke="currentColor"
                      strokeWidth="1.6"
                      strokeLinejoin="round"
                      d="M9.200 6.800v10.400l8-5.200Z"
                    />
                  </svg>
                </Surface>
              )}
              <Surface dark className="tagc">
                {playable ? (a.duration_ms ? fmtDuration(a.duration_ms) : '视频') : '仅封面'}
              </Surface>
            </button>
          );
        }

        const rawFname =
          a.filename || (m.text || '').trim().replace(/^\[文件\]\s*/, '') || '';
        const fname = sanitizeDownloadFilename(rawFname, '文件');
        const downloadName = sanitizeDownloadFilename(rawFname);
        const ext = fname.includes('.')
          ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
          : 'FILE';
        const downloadable = Boolean(a.blob_sha256) && !isBlobUnavailable(a.blob_status);
        const rawHref = downloadable ? blobUrl(a.blob_sha256, { raw: true }) : '';
        if (!rawHref) {
          return (
            <UnsavedFileCard
              key={a.slot}
              filename={fname}
              bytes={a.bytes}
              status={a.blob_status === 'purged' ? '已清理' : '未保存'}
            />
          );
        }
        return (
          <a
            key={a.slot}
            href={rawHref}
            download={downloadName}
            className="rm rm-file"
          >
            <span className="rm-file-badge">{ext}</span>
            <span className="grow">
              <b className="t2" title={fname}>
                {fname}
              </b>
              <span className="mono micro">
                {a.bytes != null ? fmtBytes(a.bytes) : '离线文件'}
              </span>
            </span>
            <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
              <path d="M12 4v11M7 11l5 5 5-5M5 20h14" />
            </svg>
          </a>
        );
      })}
    </>
  );
}
