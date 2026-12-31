import { useRef, useState } from 'react';
import { blobUrl, extractUrlHost, fmtBytes, safeHttpUrl } from '../lib/api';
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

  const findItemAtt = (it: ForwardItem): AttachmentRow | null => {
    if (!attachments.length || !it.dataid) return null;
    const target = String(it.dataid).toLowerCase();
    return (
      attachments.find((a) => {
        const slot = (a.slot || '').toLowerCase();
        return slot === `fwd_${target}` || slot === target || slot.endsWith(`_${target}`);
      }) || null
    );
  };

  const matchedSlots = new Set<string>();
  current.items.forEach((it) => {
    const a = findItemAtt(it);
    if (a?.slot) matchedSlots.add(a.slot);
  });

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
        const isLink = Boolean(safeUrl || it.datatype === '5' || (it.title && it.desc));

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
                style={{ width: 160, marginTop: 4 }}
                onClick={(e) =>
                  onOpenViewer?.({
                    sha256: imgSha,
                    kind: 'image',
                    roomId,
                    messageId,
                    originRect: e.currentTarget.getBoundingClientRect(),
                  })
                }
              >
                <img src={blobUrl(imgSha, { thumb: 480 })} alt="" loading="lazy" />
              </button>
            ) : att && att.role === 'file' && att.blob_sha256 ? (
              <a
                className="fwd-nested"
                href={blobUrl(att.blob_sha256, { raw: true })}
                download={att.filename || 'file'}
                style={{ fontWeight: 500 }}
              >
                <span className="grow truncate">{att.filename || it.text || '[文件]'}</span>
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
              const sha = a.blob_sha256 || a.thumb_sha256;
              if (!sha) return null;
              if (a.role === 'file') {
                return (
                  <a
                    key={a.slot || idx}
                    className="fwd-nested"
                    style={{ gridColumn: '1 / -1', fontWeight: 500 }}
                    href={blobUrl(sha, { raw: true })}
                    download={a.filename || 'file'}
                  >
                    <span className="grow truncate">{a.filename || '文件'}</span>
                  </a>
                );
              }
              return (
                <button
                  key={a.slot || idx}
                  type="button"
                  className="media-thumb"
                  onClick={(e) =>
                    onOpenViewer?.({
                      sha256: sha,
                      thumbSha256: a.thumb_sha256,
                      kind: a.role === 'video' ? 'video' : 'image',
                      roomId,
                      messageId,
                      originRect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                >
                  <img src={blobUrl(a.thumb_sha256 || sha, { thumb: 240 })} alt="" loading="lazy" />
                </button>
              );
            })}
          </div>
        </div>
      )}
    </div>
  );
}
