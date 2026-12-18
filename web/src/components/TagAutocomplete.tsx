import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Plus, Tag, X } from 'lucide-preact';
import { apiJson } from '../lib/api';
import { useQuery } from '../lib/query';
import type { TagCountRow } from '../lib/ui-types';

export function TagAutocomplete({
  tags = [],
  onChange,
  placeholder = '添加标签，回车确认…',
  availableTags,
}: {
  tags?: string[];
  onChange: (next: string[]) => void;
  placeholder?: string;
  availableTags?: TagCountRow[];
}) {
  const [input, setInput] = useState('');
  const [open, setOpen] = useState(false);
  const [hiIdx, setHiIdx] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  const tagsQuery = useQuery<TagCountRow[]>(
    availableTags ? null : '/api/tags',
    (signal) => apiJson<TagCountRow[]>('/api/tags', { signal }).catch(() => []),
    { staleTimeMs: 60_000, enabled: !availableTags }
  );

  const pool = availableTags ?? tagsQuery.data ?? [];

  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      if (rootRef.current && e.target instanceof Node && !rootRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    window.addEventListener('pointerdown', onDown);
    return () => window.removeEventListener('pointerdown', onDown);
  }, [open]);

  const cleanInput = input.trim();
  const suggestions = useMemo(() => {
    const q = cleanInput.toLowerCase();
    const list: Array<{ tag: string; count: number | null; isCreate: boolean }> = pool
      .filter((t) => !tags.includes(t.tag) && (!q || t.tag.toLowerCase().includes(q)))
      .slice(0, 6)
      .map((t) => ({ tag: t.tag, count: t.count, isCreate: false }));

    if (cleanInput && !tags.includes(cleanInput) && !list.some((x) => x.tag === cleanInput)) {
      list.unshift({ tag: cleanInput, count: null, isCreate: true });
    }
    return list;
  }, [pool, tags, cleanInput]);

  useEffect(() => {
    setHiIdx(0);
  }, [cleanInput, tags.length]);

  const addTag = (raw: string) => {
    const val = raw.trim();
    if (!val) return;
    if (!tags.includes(val)) {
      onChange([...tags, val]);
    }
    setInput('');
    inputRef.current?.focus();
  };

  const removeTag = (t: string) => {
    onChange(tags.filter((x) => x !== t));
    inputRef.current?.focus();
  };

  return (
    <div ref={rootRef} class={`ta-root ${open ? 'focused' : ''}`}>
      <div class="ta-shell" onClick={() => inputRef.current?.focus()}>
        {tags.map((t) => (
          <span key={t} class="ta-chip tok-in">
            <Tag size={11} aria-hidden="true" />
            <span>{t}</span>
            <button
              type="button"
              class="ta-chip-x"
              aria-label={`移除标签 ${t}`}
              onClick={(e) => {
                e.stopPropagation();
                removeTag(t);
              }}
            >
              <X size={11} aria-hidden="true" />
            </button>
          </span>
        ))}
        <input
          ref={inputRef}
          type="text"
          class="ta-input"
          value={input}
          placeholder={tags.length ? '继续添加…' : placeholder}
          aria-label="标签输入"
          onFocus={() => setOpen(true)}
          onInput={(e) => {
            const v = e.currentTarget.value;
            if (v.endsWith(',') || v.endsWith('，')) {
              addTag(v.slice(0, -1));
            } else {
              setInput(v);
              setOpen(true);
            }
          }}
          onKeyDown={(e) => {
            if (e.key === 'Backspace' && !input && tags.length > 0) {
              removeTag(tags[tags.length - 1]);
            } else if (e.key === 'ArrowDown' && suggestions.length > 0) {
              e.preventDefault();
              setOpen(true);
              setHiIdx((i) => Math.min(suggestions.length - 1, i + 1));
            } else if (e.key === 'ArrowUp' && suggestions.length > 0) {
              e.preventDefault();
              setHiIdx((i) => Math.max(0, i - 1));
            } else if (e.key === 'Enter') {
              e.preventDefault();
              if (open && suggestions[hiIdx]) {
                addTag(suggestions[hiIdx].tag);
              } else if (cleanInput) {
                addTag(cleanInput);
              }
            } else if (e.key === 'Escape') {
              setOpen(false);
            }
          }}
        />
      </div>

      {open && suggestions.length > 0 && (
        <div class="ta-menu pop-in" role="listbox" aria-label="标签建议">
          {suggestions.map((s, idx) => (
            <button
              key={s.tag}
              type="button"
              role="option"
              aria-selected={idx === hiIdx}
              class={`ta-opt ${idx === hiIdx ? 'hi' : ''}`}
              onMouseEnter={() => setHiIdx(idx)}
              onMouseDown={(e) => {
                e.preventDefault();
                addTag(s.tag);
              }}
            >
              <span class="ta-opt-left">
                {s.isCreate ? (
                  <Plus size={13} class="ta-create-ico" aria-hidden="true" />
                ) : (
                  <Tag size={12} class="subtle" aria-hidden="true" />
                )}
                <span>{s.isCreate ? `创建标签「${s.tag}」` : s.tag}</span>
              </span>
              {s.count != null && (
                <span class="mono subtle" style={{ fontSize: '11px' }}>
                  {s.count}
                </span>
              )}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
