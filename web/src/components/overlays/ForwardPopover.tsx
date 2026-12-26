import { useRef, useState } from 'preact/hooks';
import { ChevronLeft, Download, ExternalLink, Link2 } from 'lucide-preact';
import { blobUrl, extractUrlHost, fmtBytes, safeHttpUrl } from '../../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
} from '../../lib/ui-types';
import { Popover } from './Primitives';

interface ForwardStackFrame {
  title: string;
  items: ForwardItem[];
}

export interface ForwardPopoverProps {
  title: string;
  items: ForwardItem[];
  attachments?: AttachmentRow[];
  messageId?: number | null;
  roomId?: string | null;
  anchorRect: AnchorRect | null;
  onClose: () => void;
  onOpenLightbox?: (media: LightboxMedia) => void;
}

export function ForwardPopover({
  title,
  items,
  attachments = [],
  messageId,
  roomId,
  anchorRect,
  onClose,
  onOpenLightbox,
}: ForwardPopoverProps) {
  const [stack, setStack] = useState<ForwardStackFrame[]>([
    { title: title || '合并转发', items: items || [] },
  ]);
  const [minHeight, setMinHeight] = useState(0);
  const contentRef = useRef<HTMLDivElement>(null);

  const current = stack[stack.length - 1] || { title: '合并转发', items: [] };
  const depth = stack.length;

  const pushFrame = (frame: ForwardStackFrame) => {
    const h = contentRef.current?.offsetHeight || 0;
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
    <Popover anchorRect={anchorRect} onClose={onClose} ariaLabel={current.title} width={360}>
      <div
        ref={contentRef}
        style={depth > 1 && minHeight > 0 ? { minHeight: `${minHeight}px` } : undefined}
      >
        <div class="fwd-crumb" style={{ paddingBottom: 0, marginBottom: '12px' }}>
          {depth > 1 && (
            <button type="button" class="fwd-back" onClick={popFrame}>
              <ChevronLeft size={14} aria-hidden="true" />
              <span>返回</span>
            </button>
          )}
          <b
            class="grow truncate"
            style={{ fontSize: '15.5px', fontWeight: 600, color: 'var(--ink)' }}
          >
            {current.title}
          </b>
          {depth > 1 && (
            <span class="micro mono" style={{ flexShrink: 0 }}>
              {current.items.length} 条
            </span>
          )}
        </div>

        <div class="fwd-list">
        {current.items.map((it, i) => {
          const nested = Array.isArray(it.items) && it.items.length > 0 ? it.items : null;
          const isNestedRecord = Boolean(nested || it.datatype === '17');
          const safeUrl = safeHttpUrl(it.url);
          const att = findItemAtt(it);
          const imgSha = att?.blob_sha256 || att?.thumb_sha256;
          const isLink = Boolean(safeUrl || it.datatype === '5' || (it.title && it.desc));

          return (
            <div key={i} class="fwd-row">
              <div class="fwd-row-head">
                <span class="fwd-who">{it.sender || '群成员'}</span>
                {it.time && <span class="fwd-time">{it.time}</span>}
              </div>

              {isNestedRecord ? (
                <button
                  type="button"
                  class="fwd-nested-card"
                  disabled={!nested}
                  onClick={() => {
                    if (nested) {
                      pushFrame({ title: it.title || '嵌套转发', items: nested });
                    }
                  }}
                >
                  <div class="fwd-nested-top">
                    <span class="fwd-nested-title">{it.title || '聊天记录'}</span>
                    {nested && <span class="fwd-nested-cnt mono">{nested.length} 条</span>}
                  </div>
                  {it.desc && <div class="fwd-nested-previews">{it.desc}</div>}
                </button>
              ) : isLink ? (
                safeUrl ? (
                  <a
                    class="fwd-link-card"
                    href={safeUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    <span class="fwd-link-ico" aria-hidden="true">
                      <Link2 size={14} />
                    </span>
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div class="fwd-link-title">{it.title || it.text || safeUrl}</div>
                      {it.desc && <div class="fwd-link-desc t2">{it.desc}</div>}
                      <div class="fwd-link-host">{extractUrlHost(safeUrl)}</div>
                    </div>
                    <ExternalLink size={13} class="subtle" style={{ flexShrink: 0, marginTop: '3px' }} />
                  </a>
                ) : (
                  <div class="fwd-link-card static">
                    <span class="fwd-link-ico" aria-hidden="true">
                      <Link2 size={14} />
                    </span>
                    <div style={{ minWidth: 0, flex: 1 }}>
                      <div class="fwd-link-title">{it.title || it.text || '[链接]'}</div>
                      {it.desc && <div class="fwd-link-desc t2">{it.desc}</div>}
                    </div>
                  </div>
                )
              ) : att && att.role === 'image' && imgSha ? (
                <button
                  type="button"
                  class="fwd-inline-img"
                  onClick={(e) =>
                    onOpenLightbox?.({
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
                  class="fwd-inline-file"
                  href={blobUrl(att.blob_sha256, { raw: true })}
                  download={att.filename || 'file'}
                >
                  <Download size={14} aria-hidden="true" />
                  <span class="truncate">{att.filename || it.text || '[文件]'}</span>
                  {att.bytes ? <span class="micro mono">{fmtBytes(att.bytes)}</span> : null}
                </a>
              ) : (
                <div class="fwd-text">{it.text || it.title || '[无文字内容]'}</div>
              )}
            </div>
          );
        })}

        {extraMedia.length > 0 && (
          <div class="fwd-extra-media">
            <div class="micro" style={{ marginBottom: '8px' }}>
              附带媒体 ({extraMedia.length})
            </div>
            <div class="fwd-extra-grid">
              {extraMedia.map((a, idx) => {
                const sha = a.blob_sha256 || a.thumb_sha256;
                if (!sha) return null;
                if (a.role === 'file') {
                  return (
                    <a
                      key={a.slot || idx}
                      class="fwd-inline-file"
                      href={blobUrl(sha, { raw: true })}
                      download={a.filename || 'file'}
                    >
                      <Download size={13} />
                      <span class="truncate">{a.filename || '文件'}</span>
                    </a>
                  );
                }
                return (
                  <button
                    key={a.slot || idx}
                    type="button"
                    class="fwd-extra-thumb"
                    onClick={(e) =>
                      onOpenLightbox?.({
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
      </div>
    </Popover>
  );
}
