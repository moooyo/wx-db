import { useState } from 'preact/hooks';
import { apiPost, blobUrl, fmtBytes, fmtFullDateTime, parseJsonSafe } from '../../lib/api';
import { useMutation } from '../../lib/query';
import type { AnchorRect, ShowToastFn, WebMessageRow } from '../../lib/ui-types';
import { TagAutocomplete } from '../TagAutocomplete';
import { Popover } from './Primitives';

function fmtMessageTypeLabel(msgType: number, subType: number): string {
  switch (msgType) {
    case 1:
      return '文本消息';
    case 3:
      return '图片消息';
    case 34:
      return '语音消息';
    case 42:
      return '名片';
    case 43:
    case 62:
      return '视频消息';
    case 47:
      return '表情';
    case 48:
      return '位置';
    case 49:
      if (subType === 5) return '链接 / 文章';
      if (subType === 6) return '文件';
      if (subType === 19) return '合并转发';
      if (subType === 33 || subType === 36) return '小程序';
      if (subType === 51) return '视频号';
      if (subType === 57) return '引用回复';
      if (subType === 2000) return '转账';
      if (subType === 2001) return '红包';
      return '富媒体卡片';
    case 10000:
    case 10002:
      return '系统通知';
    default:
      return `消息 (${msgType})`;
  }
}

function fmtAttachmentRole(role: string): string {
  const map: Record<string, string> = {
    image: '图片',
    live_video: '实况视频',
    video: '视频',
    audio: '语音',
    voice: '语音',
    file: '文件',
    thumb: '缩略图',
    sticker: '表情',
  };
  return map[role] || role;
}

function fmtBlobStatus(status?: string | null, quality?: string | null): string {
  const map: Record<string, string> = {
    present: '已离线',
    missing: '文件缺失',
    purged: '已清理',
    original: '原图',
    thumb: '缩略图',
  };
  const key = status || quality || '';
  return map[key] || key;
}

function fmtQualityLabel(quality?: string | null): string | null {
  if (!quality) return null;
  if (quality === 'original') return '原文件';
  if (quality === 'thumb') return '缩略图';
  return quality;
}

export function MessageDetailPopover({
  message,
  anchorRect,
  onClose,
  onUpdated,
  showToast,
}: {
  message: WebMessageRow;
  anchorRect: AnchorRect;
  onClose: () => void;
  onUpdated?: (updated: WebMessageRow) => void;
  showToast: ShowToastFn;
}) {
  const [note, setNote] = useState(message.note || '');
  const [tags, setTags] = useState<string[]>(() => parseJsonSafe<string[]>(message.tags_json, []));

  const annotateMut = useMutation(
    (payload: { note: string | null; tags: string[] }) =>
      apiPost('/api/annotate', {
        kind: 'message',
        id: message.id,
        note: payload.note,
        tags: payload.tags,
      }),
    {
      invalidate: ['/api/tags'],
      onSuccess: (_res, payload) => {
        showToast('已保存备注与标签');
        onUpdated?.({
          ...message,
          note: payload.note,
          tags_json: JSON.stringify(payload.tags),
        });
        onClose();
      },
      onError: (err) => {
        showToast(`保存失败：${err.message}`);
      },
    }
  );

  const saveAnnotations = () => {
    void annotateMut
      .mutate({
        note: note.trim() ? note.trim() : null,
        tags,
      })
      .catch(() => {});
  };

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} title="消息详情" width={380}>
      <div
        style={{
          display: 'flex',
          flexDirection: 'column',
          gap: '12px',
          fontSize: 'var(--fs-meta)',
        }}
      >
        <div style={{ display: 'grid', gridTemplateColumns: '72px 1fr', gap: '6px 10px' }}>
          <span class="subtle">发送时间</span>
          <span class="mono">{fmtFullDateTime(message.sent_ts)}</span>
          <span class="subtle">消息类型</span>
          <span>{fmtMessageTypeLabel(message.msg_type, message.sub_type)}</span>
        </div>

        <details class="msg-tech-details">
          <summary class="subtle">技术详情</summary>
          <div
            style={{
              display: 'grid',
              gridTemplateColumns: '72px 1fr',
              gap: '5px 10px',
              marginTop: '8px',
              fontSize: 'var(--fs-micro)',
            }}
          >
            <span class="subtle">协议类型</span>
            <span class="mono">
              type {message.msg_type} / sub {message.sub_type}
            </span>
            {message.server_id != null && (
              <>
                <span class="subtle">Server ID</span>
                <span class="mono">{message.server_id}</span>
              </>
            )}
            <span class="subtle">Msg Key</span>
            <span class="mono truncate" title={message.msg_key}>
              {message.msg_key}
            </span>
          </div>
        </details>

        {(message.attachments || []).length > 0 && (
          <div style={{ borderTop: '1px solid var(--line-inner)', paddingTop: '10px' }}>
            <div class="subtle" style={{ marginBottom: '6px' }}>
              附件（{message.attachments.length}）
            </div>
            {message.attachments.map((a) => (
              <div
                key={a.slot}
                style={{
                  padding: '8px 10px',
                  borderRadius: '10px',
                  background: 'var(--paper)',
                  marginBottom: '6px',
                  display: 'flex',
                  flexDirection: 'column',
                  gap: '4px',
                }}
              >
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    gap: '8px',
                  }}
                >
                  <strong class="truncate">{a.filename || fmtAttachmentRole(a.role)}</strong>
                  <span class="chip">{fmtBlobStatus(a.blob_status, a.quality)}</span>
                </div>
                <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                  {[
                    a.bytes != null ? fmtBytes(a.bytes) : null,
                    a.width && a.height ? `${a.width}×${a.height}` : null,
                    a.mime || null,
                    fmtQualityLabel(a.quality),
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                </div>
                {a.ocr_text && <div class="ocr-box">{a.ocr_text}</div>}
                {a.transcript_text && <div class="ocr-box">{a.transcript_text}</div>}
                {a.blob_sha256 && a.blob_status === 'present' && (
                  <div style={{ display: 'flex', gap: '8px', marginTop: '4px' }}>
                    <a
                      href={blobUrl(a.blob_sha256, { raw: true })}
                      target="_blank"
                      rel="noopener noreferrer"
                      class="btn btn-secondary btn-sm"
                    >
                      下载原文件
                    </a>
                  </div>
                )}
              </div>
            ))}
          </div>
        )}

        <div style={{ borderTop: '1px solid var(--line-inner)', paddingTop: '10px' }}>
          <label class="subtle" style={{ display: 'block', marginBottom: '4px' }}>
            备注
          </label>
          <textarea
            rows={2}
            value={note}
            onInput={(e) => setNote(e.currentTarget.value)}
            placeholder="添加备注…"
            style={{
              width: '100%',
              padding: '8px 10px',
              borderRadius: '10px',
              border: 0,
              background: 'var(--paper)',
              boxShadow: 'var(--ring)',
              resize: 'vertical',
            }}
          />
        </div>

        <div>
          <div class="subtle" style={{ marginBottom: '6px' }}>
            标签
          </div>
          <TagAutocomplete tags={tags} onChange={setTags} />
        </div>

        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: '8px', paddingTop: '6px' }}>
          <button type="button" class="btn btn-ghost btn-sm" onClick={onClose}>
            取消
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm press"
            disabled={annotateMut.loading}
            onClick={saveAnnotations}
          >
            {annotateMut.loading ? '保存中…' : '保存'}
          </button>
        </div>
      </div>
    </Popover>
  );
}
