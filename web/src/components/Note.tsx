import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent } from 'react';
import { fail } from '../glass/ui';
import { apiJson, apiPost } from '../lib/api';
import { queryClient, useQuery } from '../lib/query';
import type { TagCountRow } from '../lib/ui-types';

const DEFAULT_TAGS = ['旅行', '凭证', '待办', '菜谱', '城市'];

export interface NoteDetails {
  time: string;
  id: number;
  proto: string;
}

export interface NoteProps {
  kind: 'message' | 'article';
  id: number;
  note: string | null;
  tags: string[];
  onSaved?: (note: string | null, tags: string[]) => void;
  details?: NoteDetails | null;
}

/**
 * Shared note & tags editor for messages and articles.
 * Debounces note saves by 600ms, flushes immediately on unmount, saves tag toggles immediately.
 * Mirrors `design/Note.dc.html` and `spec/00-shared.md`.
 */
export function Note({ kind, id, note: initialNote, tags: initialTags, onSaved, details }: NoteProps) {
  const [note, setNote] = useState(initialNote || '');
  const [tags, setTags] = useState<string[]>(initialTags || []);
  const [tagInput, setTagInput] = useState('');

  const noteRef = useRef(note);
  noteRef.current = note;
  const tagsRef = useRef(tags);
  tagsRef.current = tags;
  const dirtyRef = useRef(false);
  const timerRef = useRef<number | null>(null);
  const onSavedRef = useRef(onSaved);
  onSavedRef.current = onSaved;

  // Reset local editor when switching to a different target item.
  const targetKey = `${kind}:${id}`;
  const prevTargetRef = useRef(targetKey);
  useEffect(() => {
    if (prevTargetRef.current !== targetKey) {
      prevTargetRef.current = targetKey;
      setNote(initialNote || '');
      setTags(initialTags || []);
      setTagInput('');
      dirtyRef.current = false;
    }
  }, [targetKey, initialNote, initialTags]);

  const { data: tagResp } = useQuery<{ items?: TagCountRow[] } | TagCountRow[]>(
    '/api/tags',
    (signal) => apiJson('/api/tags', { signal }),
    { staleTimeMs: 30_000 }
  );

  const commonTags = useMemo(() => {
    const rows = Array.isArray(tagResp) ? tagResp : tagResp?.items || [];
    const sorted = [...rows]
      .sort((a, b) => (b.count || 0) - (a.count || 0))
      .slice(0, 12)
      .map((r) => r.tag)
      .filter(Boolean);
    return sorted.length > 0 ? sorted : DEFAULT_TAGS;
  }, [tagResp]);

  const persist = useCallback(
    async (nextNote: string, nextTags: string[]) => {
      const cleaned = nextNote.trim();
      const payloadNote = cleaned ? cleaned : null;
      dirtyRef.current = false;
      try {
        await apiPost('/api/annotate', {
          kind,
          id,
          note: payloadNote,
          tags: nextTags,
        });
        onSavedRef.current?.(payloadNote, nextTags);
        queryClient.invalidate('/api/tags');
        queryClient.invalidate(
          (k) =>
            k.startsWith('/api/search') ||
            k.startsWith('/api/articles/search') ||
            k.startsWith('/api/moments/search')
        );
      } catch {
        dirtyRef.current = true;
        fail('没有保存', () => {
          void persist(noteRef.current, tagsRef.current);
        });
      }
    },
    [kind, id]
  );

  // Flush unsaved note edits immediately when closing the popover.
  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      if (dirtyRef.current) {
        void persist(noteRef.current, tagsRef.current);
      }
    };
  }, [persist]);

  const handleNoteChange = (val: string) => {
    setNote(val);
    dirtyRef.current = true;
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      void persist(noteRef.current, tagsRef.current);
    }, 600);
  };

  const commitTags = (nextTags: string[]) => {
    setTags(nextTags);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
    void persist(noteRef.current, nextTags);
  };

  const handleTagKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key !== 'Enter' || e.nativeEvent.isComposing) return;
    const cleaned = tagInput.trim().replace(/^#+/, '').trim();
    if (!cleaned) return;
    e.preventDefault();
    setTagInput('');
    if (!tags.includes(cleaned)) {
      commitTags([...tags, cleaned]);
    }
  };

  const allPicks = useMemo(() => {
    const out = [...commonTags];
    for (const t of tags) {
      if (!out.includes(t)) out.push(t);
    }
    return out;
  }, [commonTags, tags]);

  return (
    <div>
      <label className="lab">
        <span>备注</span>
        <textarea
          className="fld"
          rows={2}
          value={note}
          onChange={(e) => handleNoteChange(e.target.value)}
        />
      </label>
      <label className="lab">
        <span>标签</span>
        <input
          className="fld"
          type="text"
          placeholder="回车添加"
          value={tagInput}
          onChange={(e) => setTagInput(e.target.value)}
          onKeyDown={handleTagKeyDown}
        />
      </label>
      <div className="picks">
        {allPicks.map((t) => {
          const on = tags.includes(t);
          return (
            <button
              key={t}
              type="button"
              className={`pick${on ? ' on' : ''}`}
              aria-pressed={on}
              onClick={() => commitTags(on ? tags.filter((x) => x !== t) : [...tags, t])}
            >
              #{t}
            </button>
          );
        })}
      </div>
      {details && (
        <details className="details">
          <summary>消息详情</summary>
          <dl className="kv">
            <dt>时间</dt>
            <dd>{details.time}</dd>
            <dt>消息 ID</dt>
            <dd>{details.id}</dd>
            <dt>协议类型</dt>
            <dd>{details.proto}</dd>
          </dl>
        </details>
      )}
    </div>
  );
}
