import type { JSX } from 'preact';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { Check, ChevronDown, Search, User, Users, X } from 'lucide-preact';
import type { MediaSenderFilterValue, RoomMediaSender } from '../../lib/ui-types';
import { Avatar } from '../../components/Motion';

type PickerOption =
  | { key: string; isAll: true; display_name: string; count: number }
  | (RoomMediaSender & { key: string; isAll?: false });

export interface MediaSenderFilterProps {
  roomKind: string;
  roomTitle?: string | null;
  value: MediaSenderFilterValue;
  onChange: (next: MediaSenderFilterValue) => void;
  senders: RoomMediaSender[];
  loading: boolean;
}

export function MediaSenderFilter({
  roomKind,
  roomTitle,
  value,
  onChange,
  senders,
  loading,
}: MediaSenderFilterProps) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [hiIdx, setHiIdx] = useState(0);
  const pickerRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  const nonSelfSenders = useMemo(() => senders.filter((s) => !s.is_self), [senders]);
  const allCount = useMemo(() => senders.reduce((sum, s) => sum + (s.count || 0), 0), [senders]);
  const isMultiSender = roomKind === 'group' || nonSelfSenders.length > 1;
  const hasDistinctRoomNick = useMemo(
    () =>
      senders.some(
        (s) => !s.is_self && s.room_nickname && s.room_nickname !== s.display_name
      ),
    [senders]
  );
  const showSearch = senders.length > 3 || hasDistinctRoomNick;

  const filteredOptions = useMemo<PickerOption[]>(() => {
    const q = query.trim().toLowerCase();
    const list: PickerOption[] = [];
    if (!q) {
      list.push({
        key: '__all__',
        isAll: true,
        display_name: '全部成员',
        count: allCount,
      });
    }
    senders.forEach((s) => {
      const label = s.is_self ? '我' : s.display_name || s.handle;
      if (
        !q ||
        label.toLowerCase().includes(q) ||
        String(s.display_name || '').toLowerCase().includes(q) ||
        String(s.room_nickname || '').toLowerCase().includes(q) ||
        String(s.handle || '').toLowerCase().includes(q)
      ) {
        list.push({ ...s, key: s.is_self ? '__self__' : s.handle });
      }
    });
    return list;
  }, [senders, query, allCount]);

  useEffect(() => {
    if (!open) {
      setQuery('');
      return;
    }
    if (showSearch) {
      requestAnimationFrame(() => inputRef.current?.focus());
    }
    const onDown = (e: PointerEvent) => {
      if (pickerRef.current && e.target instanceof Node && !pickerRef.current.contains(e.target)) {
        setOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    window.addEventListener('pointerdown', onDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [open, showSearch]);

  useEffect(() => {
    if (!open) return;
    setHiIdx(0);
  }, [open, query]);

  const selectOption = (opt: PickerOption | undefined) => {
    if (!opt) return;
    if (opt.isAll) {
      onChange({ mode: 'all', handle: null, name: null, avatar: null });
    } else if (opt.is_self) {
      onChange({ mode: 'self', handle: null, name: null, avatar: null });
    } else {
      onChange({
        mode: 'handle',
        handle: opt.handle,
        name: opt.display_name || opt.handle,
        avatar: opt.avatar_sha256 || null,
      });
    }
    setOpen(false);
  };

  const handlePickerKeyDown = (e: JSX.TargetedKeyboardEvent<HTMLElement>) => {
    if (!open) {
      if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        setOpen(true);
      }
      return;
    }
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      setHiIdx((i) => Math.min(filteredOptions.length - 1, i + 1));
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      setHiIdx((i) => Math.max(0, i - 1));
    } else if (e.key === 'Enter') {
      e.preventDefault();
      selectOption(filteredOptions[hiIdx]);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      setOpen(false);
    }
  };

  if (!isMultiSender) {
    return (
      <div class="media-filter-bar" role="group" aria-label="按发送者筛选">
        <div class="media-filter-pills is-full">
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'all' ? 'active' : ''}`}
            aria-pressed={value.mode === 'all'}
            onClick={() => onChange({ mode: 'all', handle: null, name: null, avatar: null })}
          >
            全部
          </button>
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'self' ? 'active' : ''}`}
            aria-pressed={value.mode === 'self'}
            title="只看我发送的"
            onClick={() => onChange({ mode: 'self', handle: null, name: null, avatar: null })}
          >
            我
          </button>
          <button
            type="button"
            class={`media-filter-pill press ${value.mode === 'other' ? 'active' : ''}`}
            aria-pressed={value.mode === 'other'}
            title={roomTitle ? `只看 ${roomTitle} 发送的` : '只看对方发送的'}
            onClick={() => onChange({ mode: 'other', handle: null, name: null, avatar: null })}
          >
            对方
          </button>
        </div>
      </div>
    );
  }

  const hasHandle = value.mode === 'handle' && Boolean(value.handle);

  return (
    <div class="media-filter-bar" role="group" aria-label="按发送者筛选">
      <div class="media-filter-pills">
        <button
          type="button"
          class={`media-filter-pill press ${value.mode === 'all' ? 'active' : ''}`}
          aria-pressed={value.mode === 'all'}
          onClick={() => onChange({ mode: 'all', handle: null, name: null, avatar: null })}
        >
          全部
        </button>
        <button
          type="button"
          class={`media-filter-pill press ${value.mode === 'self' ? 'active' : ''}`}
          aria-pressed={value.mode === 'self'}
          title="只看我发送的"
          onClick={() => onChange({ mode: 'self', handle: null, name: null, avatar: null })}
        >
          我
        </button>
      </div>

      <div ref={pickerRef} class={`media-picker-wrap ${open ? 'open' : ''}`}>
        <div class={`media-picker-box ${hasHandle ? 'has-value' : ''}`}>
          <button
            type="button"
            class="media-picker-trigger press"
            role="combobox"
            aria-label="按发送者筛选"
            aria-expanded={open}
            aria-haspopup="listbox"
            title={hasHandle ? `只看 ${value.name || value.handle} 发送的` : '选择群成员筛选'}
            onClick={() => setOpen((v) => !v)}
            onKeyDown={handlePickerKeyDown}
          >
            {hasHandle ? (
              <>
                <Avatar
                  id={value.handle}
                  name={value.name || value.handle}
                  sha256={value.avatar}
                  size={18}
                />
                <span class="media-picker-label truncate">{value.name || value.handle}</span>
              </>
            ) : (
              <>
                <User size={13} class="media-picker-ico" aria-hidden="true" />
                <span class="media-picker-label truncate">按成员筛选</span>
                <ChevronDown size={13} class="media-picker-chev" aria-hidden="true" />
              </>
            )}
          </button>
          {hasHandle && (
            <button
              type="button"
              class="media-picker-clear"
              aria-label="清除成员筛选"
              title="清除筛选"
              onClick={() => {
                setOpen(false);
                onChange({ mode: 'all', handle: null, name: null, avatar: null });
              }}
            >
              <X size={12} aria-hidden="true" />
            </button>
          )}
        </div>

        {open && (
          <div class="media-picker-sheet pop-in" role="listbox" aria-label="选择发送者">
            {showSearch && (
              <div class="pc-search">
                <Search size={13} class="subtle" aria-hidden="true" />
                <input
                  ref={inputRef}
                  type="text"
                  value={query}
                  placeholder="搜索昵称或群昵称…"
                  aria-label="搜索昵称或群昵称"
                  onInput={(e) => setQuery(e.currentTarget.value)}
                  onKeyDown={handlePickerKeyDown}
                />
                {query && (
                  <button
                    type="button"
                    class="pc-clear"
                    aria-label="清空搜索"
                    onClick={() => setQuery('')}
                  >
                    <X size={12} aria-hidden="true" />
                  </button>
                )}
              </div>
            )}
            <div class="media-picker-list">
              {loading && senders.length === 0 ? (
                <div class="pc-empty">载入中…</div>
              ) : filteredOptions.length === 0 ? (
                <div class="pc-empty">无匹配成员</div>
              ) : (
                filteredOptions.map((opt, idx) => {
                  const isSel = opt.isAll
                    ? value.mode === 'all'
                    : opt.is_self
                      ? value.mode === 'self'
                      : value.mode === 'handle' && value.handle === opt.handle;
                  const showRoomNick =
                    !opt.isAll &&
                    !opt.is_self &&
                    Boolean(opt.room_nickname) &&
                    opt.room_nickname !== opt.display_name;
                  return (
                    <button
                      key={opt.key}
                      type="button"
                      role="option"
                      aria-selected={isSel}
                      class={`media-picker-opt ${isSel ? 'selected' : ''} ${
                        idx === hiIdx ? 'hovered' : ''
                      }`}
                      onMouseEnter={() => setHiIdx(idx)}
                      onClick={() => selectOption(opt)}
                    >
                      {opt.isAll ? (
                        <span class="media-picker-all-ico" aria-hidden="true">
                          <Users size={13} />
                        </span>
                      ) : (
                        <Avatar
                          id={opt.handle}
                          name={opt.is_self ? '我' : opt.display_name || opt.handle}
                          sha256={opt.avatar_sha256}
                          size={22}
                        />
                      )}
                      <span class="media-picker-opt-text">
                        <span class="media-picker-opt-name truncate">
                          {opt.isAll
                            ? opt.display_name
                            : opt.is_self
                              ? '我'
                              : opt.display_name || opt.handle}
                        </span>
                        {showRoomNick && !opt.isAll && (
                          <span class="media-picker-opt-sub truncate">
                            群昵称：{opt.room_nickname}
                          </span>
                        )}
                      </span>
                      <span class="media-picker-cnt mono">
                        {(opt.count || 0).toLocaleString('en-US')}
                      </span>
                      {isSel && <Check size={13} class="pc-check" aria-hidden="true" />}
                    </button>
                  );
                })
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
