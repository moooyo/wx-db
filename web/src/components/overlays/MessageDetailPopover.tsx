import { useCallback, useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { apiJson, apiPost, fmtFullDateTime, parseJsonSafe } from '../../lib/api';
import { queryClient, useQuery } from '../../lib/query';
import type { AnchorRect, TagCountRow, WebMessageRow } from '../../lib/ui-types';
import { Popover } from './Primitives';

const DEFAULT_TAGS = ['旅行', '凭证', '待办', '菜谱', '城市'];

export interface MessageDetailPopoverProps {
  /** Message entity (when annotating a chat message). */
  message?: WebMessageRow | null;
  /** Article entity (when annotating an article). */
  article?: { id: number; note: string | null; tags_json: string | null } | null;
  anchorRect: AnchorRect | null;
  placement?: 'side' | 'below';
  onClose: () => void;
  onSaved?: (res: { note: string | null; tags: string[] }) => void;
}

/**
 * Auto-saving "备注与标签" popover (no title bar, no Save/Cancel buttons).
 * - Note auto-saves 400ms after the user pauses typing, and flushes on unmount.
 * - Tag chips stay in a frozen, stable order while open (unchecking never drops or reorders a chip).
 * - Pressing Enter in the tag input creates/selects a new tag immediately.
 * - Message technical metadata is collapsed inside `<details class="msg-tech-details">`.
 */
export function MessageDetailPopover({
  message,
  article,
  anchorRect,
  placement = 'side',
  onClose,
  onSaved,
}: MessageDetailPopoverProps) {
  const entityKind = message ? 'message' : 'article';
  const entityId = message ? message.id : (article?.id ?? 0);
  const initialNote = (message ? message.note : article?.note) || '';
  const initialTags = useMemo(
    () => parseJsonSafe<string[]>(message ? message.tags_json : article?.tags_json, []),
    [message?.tags_json, article?.tags_json]
  );

  const [note, setNote] = useState(initialNote);
  const [tags, setTags] = useState<string[]>(initialTags);
  const [tagDraft, setTagDraft] = useState('');
  const [customTags, setCustomTags] = useState<string[]>([]);
  // Freeze the base tag list captured when this popover opens so invalidating `/api/tags`
  // after unchecking a unique tag never removes or shuffles chips in place.
  const [frozenBase, setFrozenBase] = useState<string[] | null>(null);
  const timerRef = useRef<number | null>(null);
  const noteRef = useRef(note);
  noteRef.current = note;
  const tagsRef = useRef(tags);
  tagsRef.current = tags;
  const dirtyNoteRef = useRef(false);

  const { data: allTags } = useQuery<TagCountRow[]>(
    '/api/tags',
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }),
    { staleTimeMs: 30_000 }
  );

  useEffect(() => {
    setNote(initialNote);
    setTags(initialTags);
    setCustomTags([]);
    setFrozenBase(null);
  }, [entityKind, entityId]);

  useEffect(() => {
    if (frozenBase !== null || !allTags) return;
    const out: string[] = [];
    const seen = new Set<string>();
    for (const t of DEFAULT_TAGS) {
      if (!seen.has(t)) {
        seen.add(t);
        out.push(t);
      }
    }
    for (const row of allTags) {
      if (!seen.has(row.tag)) {
        seen.add(row.tag);
        out.push(row.tag);
      }
    }
    for (const t of initialTags) {
      if (!seen.has(t)) {
        seen.add(t);
        out.push(t);
      }
    }
    setFrozenBase(out);
  }, [allTags, frozenBase, initialTags]);

  const orderedCatalog = useMemo(() => {
    const base = frozenBase ?? [...DEFAULT_TAGS, ...initialTags];
    const out: string[] = [];
    const seen = new Set<string>();
    for (const t of [...base, ...customTags]) {
      if (!seen.has(t)) {
        seen.add(t);
        out.push(t);
      }
    }
    return out;
  }, [frozenBase, initialTags, customTags]);

  const commit = useCallback(
    async (nextNote: string, nextTags: string[]) => {
      if (!entityId) return;
      const trimmedNote = nextNote.trim() || null;
      try {
        await apiPost('/api/annotate', {
          kind: entityKind,
          id: entityId,
          note: trimmedNote,
          tags: nextTags,
        });
        queryClient.invalidate('/api/tags');
        onSaved?.({ note: trimmedNote, tags: nextTags });
      } catch {
        // silent retry on next edit
      }
    },
    [entityKind, entityId, onSaved]
  );

  // Flush pending debounced note save on unmount
  useEffect(() => {
    return () => {
      if (timerRef.current) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
        if (dirtyNoteRef.current) {
          void commit(noteRef.current, tagsRef.current);
        }
      }
    };
  }, [commit]);

  const cancelPendingNoteTimer = () => {
    if (timerRef.current) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
      dirtyNoteRef.current = false;
    }
  };

  const handleNoteChange = (val: string) => {
    setNote(val);
    dirtyNoteRef.current = true;
    if (timerRef.current) window.clearTimeout(timerRef.current);
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      dirtyNoteRef.current = false;
      void commit(val, tagsRef.current);
    }, 400);
  };

  const toggleTag = (t: string) => {
    const next = tags.includes(t) ? tags.filter((x) => x !== t) : [...tags, t];
    setTags(next);
    cancelPendingNoteTimer();
    void commit(noteRef.current, next);
  };

  const addDraftTag = () => {
    const clean = tagDraft.trim().replace(/^#/, '');
    if (!clean) return;
    setTagDraft('');
    if (!orderedCatalog.includes(clean)) {
      setCustomTags((prev) => [...prev, clean]);
    }
    if (!tags.includes(clean)) {
      const next = [...tags, clean];
      setTags(next);
      cancelPendingNoteTimer();
      void commit(noteRef.current, next);
    }
  };

  return (
    <Popover
      anchorRect={anchorRect}
      onClose={onClose}
      placement={placement}
      reserveHeight={message ? 480 : undefined}
      ariaLabel="备注与标签"
      width={320}
    >
      <div style={{ display: 'flex', flexDirection: 'column', gap: '11px' }}>
        <label style={{ display: 'block' }}>
          <span class="micro" style={{ display: 'block', marginBottom: '5px' }}>
            备注
          </span>
          <textarea
            class="fld"
            rows={2}
            value={note}
            aria-label="备注"
            onInput={(e) => handleNoteChange(e.currentTarget.value)}
          />
        </label>

        <label style={{ display: 'block' }}>
          <span class="micro" style={{ display: 'block', marginBottom: '5px' }}>
            标签
          </span>
          <input
            type="text"
            class="fld"
            value={tagDraft}
            placeholder="回车添加"
            aria-label="标签"
            onInput={(e) => setTagDraft(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                addDraftTag();
              }
            }}
          />
        </label>

        <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
          {orderedCatalog.map((t) => {
            const on = tags.includes(t);
            return (
              <button
                key={t}
                type="button"
                class={`chip ${on ? 'active' : ''}`}
                aria-pressed={on}
                onClick={() => toggleTag(t)}
              >
                #{t}
              </button>
            );
          })}
        </div>

        {message && (
          <details class="msg-tech-details" style={{ marginTop: '3px' }}>
            <summary>消息详情</summary>
            <dl class="kv" style={{ marginTop: '10px' }}>
              <dt>发送人</dt>
              <dd>{message.sender_name || message.sender}</dd>
              <dt>时间</dt>
              <dd class="mono">{fmtFullDateTime(message.sent_ts, { compactThisYear: true })}</dd>
              <dt>类型</dt>
              <dd>
                {({
                  1: '文本',
                  3: '图片',
                  34: '语音',
                  42: '名片',
                  43: '视频',
                  47: '表情',
                  48: '位置',
                  49: '卡片 / 链接',
                  50: '通话',
                  10000: '系统消息',
                  10002: '系统提示',
                } as Record<number, string>)[message.msg_type] || '消息'}
              </dd>
              <dt>消息 ID</dt>
              <dd class="mono">{message.id}</dd>
              <dt>协议类型</dt>
              <dd class="mono">
                {message.msg_type}
                {message.sub_type ? ` / ${message.sub_type}` : ''}
              </dd>
            </dl>
          </details>
        )}
      </div>
    </Popover>
  );
}
