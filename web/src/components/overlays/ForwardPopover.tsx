import { useEffect, useState } from 'preact/hooks';
import {
  ExternalLink,
  ChevronLeft,
  ChevronRight,
  Link2,
  Layers,
  FileText,
} from 'lucide-preact';
import { blobUrl, fmtBytes } from '../../lib/api';
import type { AnchorRect, AttachmentRow, ForwardItem, LightboxMedia } from '../../lib/ui-types';
import { Popover } from './Primitives';

function isSafeHttpUrl(url: string | undefined | null): url is string {
  if (!url || typeof url !== 'string') return false;
  return /^https?:\/\//i.test(url.trim());
}

function hostFromUrl(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch {
    return '';
  }
}

export function ForwardPopover({
  title,
  items,
  attachments = [],
  roomId,
  messageId,
  anchorRect,
  onClose,
  onOpenLightbox,
}: {
  title: string;
  items: ForwardItem[];
  attachments?: AttachmentRow[];
  roomId: string;
  messageId: number;
  anchorRect: AnchorRect;
  onClose: () => void;
  onOpenLightbox?: (media: LightboxMedia) => void;
}) {
  const [stack, setStack] = useState<Array<{ title: string; items: ForwardItem[] }>>([
    { title: title || '聊天记录', items: items || [] },
  ]);

  useEffect(() => {
    setStack([{ title: title || '聊天记录', items: items || [] }]);
  }, [title, items]);

  const current = stack[stack.length - 1];
  const depth = stack.length;
  const fwdAtts = (attachments || []).filter((a) => a.slot?.startsWith('fwd_'));

  const matchedSlots = new Set<string>();
  const findAttForItem = (it: ForwardItem): AttachmentRow | null => {
    if (!it.dataid || fwdAtts.length === 0) return null;
    const found = fwdAtts.find(
      (a) =>
        !matchedSlots.has(a.slot) &&
        a.filename &&
        (a.filename === it.dataid || a.filename.includes(it.dataid!))
    );
    if (found) matchedSlots.add(found.slot);
    return found || null;
  };

  const renderSubItems = (list: ForwardItem[]) =>
    (list || []).map((it, i) => {
      const isNested = (Array.isArray(it.items) && it.items.length > 0) || it.datatype === '17';
      const isLink = (it.datatype === '5' || Boolean(it.url)) && !isNested;
      const safeUrl = isSafeHttpUrl(it.url) ? it.url.trim() : null;
      const att = findAttForItem(it);
      const imageSha = att?.blob_sha256 || att?.thumb_sha256 || null;

      return (
        <div key={`${depth}-${i}`} class="fwd-row">
          <div class="fwd-row-head">
            <strong class="fwd-who">{it.sender || '成员'}</strong>
            {it.time && <span class="mono subtle fwd-time">{it.time}</span>}
          </div>

          {isNested ? (
            <button
              type="button"
              class="fwd-nested-card press"
              disabled={!it.items?.length}
              onClick={() => {
                if (it.items?.length) {
                  setStack((prev) => [
                    ...prev,
                    { title: it.title || '聊天记录', items: it.items! },
                  ]);
                }
              }}
            >
              <div class="fwd-nested-top">
                <span class="fwd-nested-title">
                  <Layers size={13} aria-hidden="true" />
                  <span>{it.title || '聊天记录'}</span>
                </span>
                {it.items && it.items.length > 0 && (
                  <span class="fwd-nested-cnt mono">
                    {it.items.length} 条
                    <ChevronRight size={13} aria-hidden="true" />
                  </span>
                )}
              </div>
              {it.items && it.items.length > 0 ? (
                <div class="fwd-nested-previews">
                  {it.items.slice(0, 2).map((sub, si) => (
                    <div key={si} class="subtle truncate">
                      {sub.sender ? `${sub.sender}：` : ''}
                      {sub.datatype === '5' || sub.url
                        ? `[链接] ${sub.text || sub.title}`
                        : sub.text || sub.title}
                    </div>
                  ))}
                </div>
              ) : (
                <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                  {it.text || '[嵌套聊天记录]'}
                </div>
              )}
            </button>
          ) : isLink ? (
            safeUrl ? (
              <a
                href={safeUrl}
                target="_blank"
                rel="noopener noreferrer"
                class="fwd-link-card"
              >
                <span class="fwd-link-ico" aria-hidden="true">
                  <Link2 size={14} />
                </span>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div class="fwd-link-title">{it.title || it.text || '网页链接'}</div>
                  {it.desc && <div class="fwd-link-desc">{it.desc}</div>}
                  <div class="fwd-link-host mono">{hostFromUrl(safeUrl) || safeUrl}</div>
                </div>
                <ExternalLink
                  size={13}
                  class="subtle"
                  style={{ flexShrink: 0 }}
                  aria-hidden="true"
                />
              </a>
            ) : (
              <div class="fwd-link-card static">
                <span class="fwd-link-ico" aria-hidden="true">
                  <Link2 size={14} />
                </span>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div class="fwd-link-title">{it.title || it.text || '[链接]'}</div>
                  {it.desc && <div class="fwd-link-desc">{it.desc}</div>}
                </div>
              </div>
            )
          ) : att && att.role === 'image' && imageSha ? (
            <button
              type="button"
              class="fwd-inline-img"
              onClick={() =>
                onOpenLightbox?.({
                  sha256: imageSha,
                  kind: 'image',
                  roomId,
                  messageId,
                })
              }
            >
              <img
                src={blobUrl(att.thumb_sha256 || att.blob_sha256, { thumb: 480 })}
                alt={it.text || '转发图片'}
                loading="lazy"
              />
            </button>
          ) : att && att.blob_sha256 ? (
            <a
              href={blobUrl(att.blob_sha256, { raw: true })}
              target="_blank"
              rel="noopener noreferrer"
              class="fwd-inline-file"
            >
              <FileText size={14} aria-hidden="true" />
              <span class="truncate">{it.title || att.filename || it.text || '文件'}</span>
              {att.bytes != null && <span class="mono subtle">{fmtBytes(att.bytes)}</span>}
            </a>
          ) : (
            <div class="fwd-text">{it.text || it.title || ''}</div>
          )}
        </div>
      );
    });

  const renderedRows = renderSubItems(current.items);
  const unmatchedAtts = depth === 1 ? fwdAtts.filter((a) => !matchedSlots.has(a.slot)) : [];

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} title={current.title} width={450}>
      {depth > 1 && (
        <div class="fwd-crumb">
          <button
            type="button"
            class="fwd-back press"
            onClick={() => setStack((prev) => prev.slice(0, -1))}
          >
            <ChevronLeft size={14} aria-hidden="true" />
            <span>返回「{stack[depth - 2].title}」</span>
          </button>
          <span class="mono subtle" style={{ fontSize: '11px' }}>
            第 {depth} 层
          </span>
        </div>
      )}

      <div class="fwd-list">
        {renderedRows}

        {unmatchedAtts.length > 0 && (
          <div class="fwd-extra-media">
            <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
              附带媒体（{unmatchedAtts.length}）
            </div>
            <div class="fwd-extra-grid">
              {unmatchedAtts.map((a) => {
                const extraSha = a.blob_sha256 || a.thumb_sha256;
                return a.role === 'image' && extraSha ? (
                  <button
                    key={a.slot}
                    type="button"
                    class="fwd-extra-thumb"
                    onClick={() =>
                      onOpenLightbox?.({
                        sha256: extraSha,
                        kind: 'image',
                        roomId,
                        messageId,
                      })
                    }
                  >
                    <img
                      src={blobUrl(a.thumb_sha256 || a.blob_sha256, { thumb: 240 })}
                      alt=""
                      loading="lazy"
                    />
                  </button>
                ) : (
                  <a
                    key={a.slot}
                    href={a.blob_sha256 ? blobUrl(a.blob_sha256, { raw: true }) : '#'}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="fwd-inline-file"
                  >
                    <FileText size={13} aria-hidden="true" />
                    <span class="truncate">{a.filename || a.slot}</span>
                  </a>
                );
              })}
            </div>
          </div>
        )}
      </div>
    </Popover>
  );
}
