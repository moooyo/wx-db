import { useEffect, useRef, useState } from 'react';
import { Surface } from '../glass/ui';
import {
  blobUrl,
  extractUrlHost,
  fmtBytes,
  fmtDuration,
  isPlayableVideo,
  safeHttpUrl,
  sanitizeDownloadFilename,
} from '../lib/api';
import type { AttachmentRow, ForwardItem, LightboxMedia } from '../lib/ui-types';

interface ForwardFrame {
  title: string;
  items: ForwardItem[];
}

export interface ForwardContentProps {
  title: string;
  items: ForwardItem[];
  attachments?: AttachmentRow[];
  messageId?: number | null;
  roomId?: string | null;
  onOpenViewer?: (media: LightboxMedia) => void;
}

/**
 * Merged-forward conversation body rendered inside `<Popup>`.
 * Supports recursive drill-down and back navigation.
 */
export function ForwardContent({
  title,
  items,
  attachments = [],
  messageId,
  roomId,
  onOpenViewer,
}: ForwardContentProps) {
  const [stack, setStack] = useState<ForwardFrame[]>([
    { title: title || '合并转发', items: items || [] },
  ]);
  const [minHeight, setMinHeight] = useState(0);
  const wrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    setStack([{ title: title || '合并转发', items: items || [] }]);
    setMinHeight(0);
  }, [messageId, title, items]);

  const current = stack[stack.length - 1] || { title: '合并转发', items: [] };
  const depth = stack.length;

  const pushFrame = (frame: ForwardFrame) => {
    const h = wrapRef.current?.offsetHeight || 0;
    if (h > 0) setMinHeight((prev) => Math.max(prev, h));
    setStack((s) => [...s, frame]);
  };

  const popFrame = () => {
    setStack((s) => {
      const next = s.length > 1 ? s.slice(0, -1) : s;
      if (next.length <= 1) setMinHeight(0);
      return next;
    });
  };

  const matchesDataId = (raw: string | null | undefined, target: string): boolean => {
    if (!raw) return false;
    const s = raw.toLowerCase();
    if (s === target || s === `fwd_${target}` || s.endsWith(`_${target}`)) {
      return true;
    }
    const dot = s.lastIndexOf('.');
    if (dot > 0) {
      const stem = s.slice(0, dot);
      if (stem === target || stem === `fwd_${target}` || stem.endsWith(`_${target}`)) {
        return true;
      }
    }
    return false;
  };

  const findItemAtt = (it: ForwardItem): AttachmentRow | null => {
    if (!attachments.length || !it.dataid) return null;
    const target = String(it.dataid).trim().toLowerCase();
    if (!target) return null;
    return (
      attachments.find(
        (a) => matchesDataId(a.slot, target) || matchesDataId(a.filename, target)
      ) || null
    );
  };

  const matchedSlots = new Set<string>();
  const collectMatchedSlots = (list: ForwardItem[]) => {
    for (const it of list) {
      const a = findItemAtt(it);
      if (a?.slot) matchedSlots.add(a.slot);
      if (Array.isArray(it.items) && it.items.length > 0) {
        collectMatchedSlots(it.items);
      }
    }
  };
  collectMatchedSlots(current.items);

  const extraMedia =
    depth === 1
      ? attachments.filter(
          (a) =>
            (a.blob_sha256 || a.thumb_sha256) &&
            !matchedSlots.has(a.slot) &&
            (a.role === 'image' || a.role === 'video' || a.role === 'file')
        )
      : [];

  return (
    <div
      ref={wrapRef}
      style={depth > 1 && minHeight > 0 ? { minHeight: `${minHeight}px` } : undefined}
    >
      <div className="row fwd-h">
        {depth > 1 && (
          <button type="button" className="icon-btn" aria-label="返回" onClick={popFrame}>
            <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
              <path d="m14 6-6 6 6 6" />
            </svg>
          </button>
        )}
        <b className="grow truncate">{current.title}</b>
      </div>

      {current.items.map((it, i) => {
        const nested = Array.isArray(it.items) && it.items.length > 0 ? it.items : null;
        const isNested = Boolean(nested || it.datatype === '17');
        const safeUrl = safeHttpUrl(it.url);
        const att = findItemAtt(it);
        const imgSha = att?.blob_sha256 || att?.thumb_sha256;
        const isVideoAtt = Boolean(att && att.role === 'video');
        const videoUnavailable = Boolean(
          isVideoAtt && (att!.blob_status === 'missing' || att!.blob_status === 'purged')
        );
        const videoPlayable = isVideoAtt && !videoUnavailable && isPlayableVideo(att);
        const videoDistinctThumb =
          isVideoAtt && att!.thumb_sha256 && (!videoUnavailable || att!.thumb_sha256 !== att!.blob_sha256)
            ? att!.thumb_sha256
            : null;
        const videoPoster = isVideoAtt
          ? videoDistinctThumb || (!videoPlayable && !videoUnavailable ? att!.blob_sha256 : null)
          : null;
        const videoOpenSha = isVideoAtt
          ? videoPlayable
            ? att!.blob_sha256
            : videoPoster
          : null;
        const isLink = Boolean(safeUrl || it.datatype === '5' || (it.title && it.desc));
        const attFilenameMatchesDataId = Boolean(
          att?.filename &&
            it.dataid &&
            att.filename.toLowerCase() === String(it.dataid).trim().toLowerCase()
        );
        // Prefer the attachment's real filename over the untrusted forwarded item title
        // so a spoofed `it.title` cannot override the downloaded file's extension.
        const rawFileName =
          (!attFilenameMatchesDataId && att?.filename ? att.filename : '') ||
          it.title ||
          it.text ||
          att?.filename ||
          '';
        const fileLabel = sanitizeDownloadFilename(rawFileName, '文件');
        const fileDownloadName = sanitizeDownloadFilename(rawFileName);
        const fileHref =
          att && att.role === 'file' && att.blob_sha256
            ? blobUrl(att.blob_sha256, { raw: true })
            : '';

        return (
          <div key={i} className="fwd-row">
            <div className="fwd-row-head">
              <b>{it.sender || '群成员'}</b>
              {it.time && <span className="mono micro">{it.time}</span>}
            </div>

            {isNested ? (
              <button
                type="button"
                className="fwd-nested"
                disabled={!nested}
                onClick={() => {
                  if (nested) pushFrame({ title: it.title || '聊天记录', items: nested });
                }}
              >
                <span className="truncate">{it.title || '聊天记录'}</span>
                {nested && <span className="chip mono">{nested.length} 条</span>}
              </button>
            ) : isLink && safeUrl ? (
              <a
                className="fwd-nested"
                href={safeUrl}
                target="_blank"
                rel="noopener noreferrer"
                style={{ fontWeight: 500 }}
              >
                <span className="grow truncate">{it.title || it.text || safeUrl}</span>
                <span className="micro">{extractUrlHost(safeUrl)}</span>
              </a>
            ) : att && att.role === 'image' && imgSha ? (
              <button
                type="button"
                className="pic"
                aria-label="查看图片"
                style={{ width: 160, marginTop: 4 }}
                onClick={(e) =>
                  onOpenViewer?.({
                    sha256: imgSha,
                    thumbSha256: att.thumb_sha256,
                    kind: 'image',
                    width: att.width,
                    height: att.height,
                    roomId,
                    messageId,
                    originRect: e.currentTarget.getBoundingClientRect(),
                  })
                }
              >
                <img src={blobUrl(att.thumb_sha256 || imgSha, { thumb: 480 })} alt="" loading="lazy" />
              </button>
            ) : att && att.role === 'video' && videoOpenSha ? (
              <button
                type="button"
                className="pic"
                aria-label={videoPlayable ? '播放视频' : '查看视频封面'}
                style={{
                  width: 180,
                  aspectRatio:
                    att.width && att.height && att.width > 0 && att.height > 0
                      ? String(att.width / att.height)
                      : '16 / 10',
                  marginTop: 4,
                }}
                onClick={(e) =>
                  onOpenViewer?.({
                    sha256: videoOpenSha,
                    thumbSha256: att.thumb_sha256,
                    kind: 'video',
                    coverOnly: !videoPlayable,
                    notice: videoPlayable ? undefined : '视频未保存，只有封面',
                    durationMs: att.duration_ms,
                    width: att.width,
                    height: att.height,
                    roomId,
                    messageId,
                    originRect: e.currentTarget.getBoundingClientRect(),
                  })
                }
              >
                {videoPoster ? (
                  <img src={blobUrl(videoPoster, { thumb: 480 })} alt="" loading="lazy" />
                ) : (
                  <div style={{ width: '100%', height: '100%', background: '#1D1D1F' }} />
                )}
                {videoPlayable && (
                  <Surface dark className="play">
                    <svg viewBox="0 0 24 24" width="24" height="24" aria-hidden="true">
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
                  {videoPlayable
                    ? att.duration_ms
                      ? fmtDuration(att.duration_ms)
                      : '视频'
                    : '仅封面'}
                </Surface>
              </button>
            ) : att && att.role === 'file' && fileHref ? (
              <a
                className="fwd-nested"
                href={fileHref}
                download={fileDownloadName}
                style={{ fontWeight: 500 }}
              >
                <span className="grow truncate" title={fileLabel}>
                  {fileLabel}
                </span>
                {att.bytes != null && <span className="micro mono">{fmtBytes(att.bytes)}</span>}
              </a>
            ) : (
              <div className="fwd-text">{it.text || it.title || '[无文字内容]'}</div>
            )}
          </div>
        );
      })}

      {extraMedia.length > 0 && (
        <div className="fwd-row">
          <div className="micro" style={{ marginBottom: 8 }}>
            附带媒体 ({extraMedia.length})
          </div>
          <div className="media-grid">
            {extraMedia.map((a, idx) => {
              const isVid = a.role === 'video';
              const unavailable = a.blob_status === 'missing' || a.blob_status === 'purged';
              const playable = isVid && !unavailable && isPlayableVideo(a);
              const distinctThumb =
                a.thumb_sha256 && (!unavailable || a.thumb_sha256 !== a.blob_sha256)
                  ? a.thumb_sha256
                  : null;
              const posterSha = isVid
                ? distinctThumb || (!playable && !unavailable ? a.blob_sha256 : null)
                : unavailable
                  ? distinctThumb
                  : a.thumb_sha256 || a.blob_sha256;
              const openSha = isVid
                ? playable
                  ? a.blob_sha256
                  : posterSha
                : unavailable
                  ? distinctThumb
                  : a.blob_sha256 || a.thumb_sha256;
              if (!openSha) return null;
              if (a.role === 'file') {
                const extraFileHref = blobUrl(openSha, { raw: true });
                if (!extraFileHref) return null;
                const extraFileLabel = sanitizeDownloadFilename(a.filename, '文件');
                const extraDownloadName = sanitizeDownloadFilename(a.filename);
                return (
                  <a
                    key={a.slot || idx}
                    className="fwd-nested"
                    style={{ gridColumn: '1 / -1', fontWeight: 500 }}
                    href={extraFileHref}
                    download={extraDownloadName}
                  >
                    <span className="grow truncate" title={extraFileLabel}>
                      {extraFileLabel}
                    </span>
                  </a>
                );
              }
              return (
                <button
                  key={a.slot || idx}
                  type="button"
                  className="media-thumb"
                  aria-label={isVid ? (playable ? '播放视频' : '查看视频封面') : '查看图片'}
                  onClick={(e) =>
                    onOpenViewer?.({
                      sha256: openSha,
                      thumbSha256: a.thumb_sha256,
                      kind: isVid ? 'video' : 'image',
                      coverOnly: isVid ? !playable : undefined,
                      notice: isVid && !playable ? '视频未保存，只有封面' : undefined,
                      durationMs: a.duration_ms,
                      width: a.width,
                      height: a.height,
                      roomId,
                      messageId,
                      originRect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                >
                  {posterSha ? (
                    <img src={blobUrl(posterSha, { thumb: 240 })} alt="" loading="lazy" />
                  ) : (
                    <div style={{ width: '100%', height: '100%', background: '#1D1D1F' }} />
                  )}
                  {isVid && (
                    <span className="media-thumb-badge">
                      {playable ? (a.duration_ms ? fmtDuration(a.duration_ms) : '视频') : '仅封面'}
                    </span>
                  )}
                </button>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}
