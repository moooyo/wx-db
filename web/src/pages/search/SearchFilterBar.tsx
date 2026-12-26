import type { RefObject } from 'preact';
import { Clock, Search, SlidersHorizontal, Star, X } from 'lucide-preact';
import { navigate } from '../../lib/api';
import type {
  DateRangeValue,
  DirectoryResponse,
  RecentSearchEntry,
  SearchCountsResponse,
  SearchModeValue,
  WebSavedSearchRow,
} from '../../lib/ui-types';
import { Avatar, EmptyState, SegmentedControl } from '../../components/Motion';
import { DateRangePillPicker } from '../../components/DateRangePicker';

const KIND_LABELS: Record<string, string> = {
  body: '正文',
  ocr: '图片文字',
  voice: '语音转写',
  file: '文件',
  forward: '合并转发',
};

function fmtKindLabel(kind?: string | null): string {
  if (!kind) return '';
  return KIND_LABELS[kind] || kind;
}

export const SEARCH_SCOPES = [
  { value: 'all', label: '全部' },
  { value: 'messages', label: '消息' },
  { value: 'contacts', label: '联系人' },
  { value: 'images', label: '图片' },
  { value: 'files', label: '文件' },
  { value: 'moments', label: '朋友圈' },
  { value: 'articles', label: '文章' },
  { value: 'ledger', label: '账单' },
] as const;

export interface ActiveFilterToken {
  key: string;
  label: string;
  value: string;
}

export interface SearchFilterBarProps {
  inputRef: RefObject<HTMLInputElement>;
  inputVal: string;
  isComposing: boolean;
  focused: boolean;
  hasCriteria: boolean;
  showScopeTabs: boolean;
  isSaved: boolean;
  urlAfter: number | null;
  urlBefore: number | null;
  urlScope: string;
  urlMode: SearchModeValue;
  counts: SearchCountsResponse | null;
  tokens: ActiveFilterToken[];
  dirRes: DirectoryResponse;
  topRooms: Array<[string, number]>;
  facetTitles: Record<string, string>;
  recent: RecentSearchEntry[];
  onChangeInput: (val: string) => void;
  onChangeComposing: (composing: boolean) => void;
  onChangeFocused: (focused: boolean) => void;
  onChangeDateRange: (range: DateRangeValue) => void;
  onRemoveToken: (key: string) => void;
  onClearAll: () => void;
  onSaveSearch: () => void;
  onCommitRecent: () => void;
  onUpdateUrl: (patch: Record<string, string | number>) => void;
  showMobileFilterBtn?: boolean;
  mobileFilterCount?: number;
  onOpenMobileFilters?: () => void;
}

export function SearchFilterBar({
  inputRef,
  inputVal,
  isComposing,
  focused,
  hasCriteria,
  showScopeTabs,
  isSaved,
  urlAfter,
  urlBefore,
  urlScope,
  urlMode,
  counts,
  tokens,
  dirRes,
  topRooms,
  facetTitles,
  recent,
  onChangeInput,
  onChangeComposing,
  onChangeFocused,
  onChangeDateRange,
  onRemoveToken,
  onClearAll,
  onSaveSearch,
  onCommitRecent,
  onUpdateUrl,
  showMobileFilterBtn = false,
  mobileFilterCount = 0,
  onOpenMobileFilters,
}: SearchFilterBarProps) {
  const scopeItems = SEARCH_SCOPES.map((s) => ({
    value: s.value,
    label: s.label,
    count:
      s.value === 'all'
        ? counts
          ? Object.values(counts).reduce<number>((a, b) => a + (b ?? 0), 0)
          : undefined
        : counts?.[s.value],
  }));

  return (
    <>
      <div class="page-head">
        <h1 class="page-title">检索</h1>
        <div style={{ display: 'flex', alignItems: 'center', gap: '12px', flexWrap: 'wrap' }}>
          <div style={{ width: '132px' }}>
            <SegmentedControl
              ariaLabel="匹配模式"
              value={urlMode}
              onChange={(m) =>
                onUpdateUrl({
                  mode: m === 'exact' ? 'exact' : '',
                  relevance: '',
                })
              }
              items={[
                { value: 'smart', label: '智能' },
                { value: 'exact', label: '精确' },
              ]}
            />
          </div>
          <DateRangePillPicker
            align="right"
            after={urlAfter}
            before={urlBefore}
            onChange={onChangeDateRange}
          />
          <span class="mono subtle search-shortcut-hint" style={{ fontSize: 'var(--fs-micro)' }}>
            ⌘K / 聚焦 · &quot;精确短语&quot; · -排除
          </span>
        </div>
      </div>

      {/* TokenField + Dynamic Island SuggestPanel */}
      <div class="token-field-wrap">
        <div class="token-field">
          <Search size={18} class="subtle" aria-hidden="true" />
          {tokens.map((t) => (
            <span key={t.key} class="tok tok-in">
              <b>{t.label}：</b>
              <span>{t.value}</span>
              <button
                type="button"
                aria-label={`移除条件 ${t.label}`}
                onClick={() => onRemoveToken(t.key)}
              >
                <X size={13} aria-hidden="true" />
              </button>
            </span>
          ))}
          <input
            ref={inputRef}
            type="text"
            class="token-input"
            value={inputVal}
            placeholder={
              tokens.length
                ? '继续输入关键词…'
                : '搜索消息、图片文字、语音转写、文件、文章、账单…'
            }
            aria-label="全局检索"
            onFocus={() => onChangeFocused(true)}
            onBlur={() => setTimeout(() => onChangeFocused(false), 160)}
            onCompositionStart={() => onChangeComposing(true)}
            onCompositionEnd={(e) => {
              onChangeComposing(false);
              onChangeInput(e.currentTarget.value);
            }}
            onInput={(e) => onChangeInput(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.isComposing || isComposing) return;
              if (e.key === 'Backspace' && !inputVal && tokens.length > 0) {
                onRemoveToken(tokens[tokens.length - 1].key);
              } else if (e.key === 'Enter') {
                onCommitRecent();
              } else if (e.key === 'Escape') {
                onChangeFocused(false);
              }
            }}
          />
          {hasCriteria && (
            <button
              type="button"
              class="icon-btn"
              aria-label="清空全部条件"
              title="清空"
              onClick={onClearAll}
            >
              <X size={16} aria-hidden="true" />
            </button>
          )}
          {hasCriteria && (
            <button
              type="button"
              class={`icon-btn press ${isSaved ? 'active' : ''}`}
              aria-label="收藏搜索"
              title="收藏此次搜索"
              onClick={onSaveSearch}
            >
              <Star
                size={16}
                fill={isSaved ? 'var(--jade)' : 'none'}
                stroke={isSaved ? 'var(--jade)' : 'currentColor'}
                aria-hidden="true"
              />
            </button>
          )}
          <button type="button" class="btn btn-primary press token-submit-btn" onClick={onCommitRecent}>
            搜索
          </button>
        </div>

        {focused && inputVal.trim() && (
          <div class="suggest-panel island-panel">
            <div class="island-in">
              <div class="suggest-cols">
                <div>
                  <div class="facet-title">直达会话与联系人</div>
                  {dirRes.rooms.slice(0, 3).map((r) => (
                    <button
                      key={r.room_id}
                      type="button"
                      class="suggest-row"
                      onMouseDown={(e) => {
                        e.preventDefault();
                        navigate(`/chat/${encodeURIComponent(r.room_id)}`);
                      }}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                        <Avatar
                          id={r.room_id}
                          name={r.title}
                          sha256={r.avatar_sha256}
                          size={24}
                        />
                        <span>{r.title}</span>
                      </span>
                      <span class="chip">进入会话</span>
                    </button>
                  ))}
                  {dirRes.people.slice(0, 2).map((p) => (
                    <button
                      key={p.handle}
                      type="button"
                      class="suggest-row"
                      onMouseDown={(e) => {
                        e.preventDefault();
                        onUpdateUrl({ sender: p.handle, scope: 'messages' });
                        onChangeFocused(false);
                      }}
                    >
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                        <Avatar
                          id={p.handle}
                          name={p.display_name}
                          sha256={p.avatar_sha256}
                          size={24}
                        />
                        <span>来自：{p.display_name}</span>
                      </span>
                      <span class="chip">缩小范围</span>
                    </button>
                  ))}

                  {topRooms.length > 0 && (
                    <>
                      <div class="facet-title" style={{ marginTop: '10px' }}>
                        缩小范围
                      </div>
                      {topRooms.slice(0, 3).map(([rid, cnt]) => (
                        <button
                          key={rid}
                          type="button"
                          class="suggest-row"
                          onMouseDown={(e) => {
                            e.preventDefault();
                            onUpdateUrl({ room: rid, scope: 'messages' });
                            onChangeFocused(false);
                          }}
                        >
                          <span>在：{facetTitles[rid] || rid}</span>
                          <span class="mono subtle">{cnt}</span>
                        </button>
                      ))}
                    </>
                  )}
                </div>

                <div>
                  <div class="facet-title">最近搜索</div>
                  {recent.length === 0 ? (
                    <div class="subtle" style={{ fontSize: 'var(--fs-meta)', padding: '6px 10px' }}>
                      暂无记录
                    </div>
                  ) : (
                    recent.slice(0, 5).map((r, i) => (
                      <button
                        key={i}
                        type="button"
                        class="suggest-row"
                        onMouseDown={(e) => {
                          e.preventDefault();
                          onUpdateUrl({
                            q: r.q || '',
                            room: r.filters?.room || '',
                            sender: r.filters?.sender || '',
                            month: r.filters?.month || '',
                            kind: r.filters?.kind || '',
                          });
                          onChangeFocused(false);
                        }}
                      >
                        <span class="truncate">{r.q || r.filters?.kind || '筛选搜索'}</span>
                        <Clock size={13} class="subtle" aria-hidden="true" />
                      </button>
                    ))
                  )}
                </div>
              </div>
              <div class="suggest-foot mono">
                <span>Enter 收起建议</span>
                <span>Backspace 删除上一个条件</span>
                <span>Esc 关闭</span>
              </div>
            </div>
          </div>
        )}
      </div>

      {showScopeTabs && (
        <div class="search-scope-row">
          <div style={{ overflowX: 'auto', flex: '1 1 auto', minWidth: 0 }}>
            <SegmentedControl
              ariaLabel="检索范围"
              value={urlScope}
              onChange={(sc) => onUpdateUrl({ scope: sc })}
              items={scopeItems}
            />
          </div>
          {showMobileFilterBtn && onOpenMobileFilters && (
            <button
              type="button"
              class={`btn btn-secondary btn-sm press search-mobile-filter-btn ${
                mobileFilterCount > 0 ? 'has-active' : ''
              }`}
              onClick={onOpenMobileFilters}
            >
              <SlidersHorizontal size={14} aria-hidden="true" />
              <span>筛选</span>
              {mobileFilterCount > 0 && <span class="chip jade mono">{mobileFilterCount}</span>}
            </button>
          )}
        </div>
      )}
    </>
  );
}

export function SearchLanding({
  recent,
  saved,
  roomTitleMap = {},
  onSelectRecent,
  onRemoveRecent,
  onOpenSaved,
  onDeleteSaved,
}: {
  recent: RecentSearchEntry[];
  saved: WebSavedSearchRow[];
  roomTitleMap?: Record<string, string>;
  onSelectRecent: (entry: RecentSearchEntry) => void;
  onRemoveRecent: (idx: number) => void;
  onOpenSaved: (entry: WebSavedSearchRow) => void;
  onDeleteSaved: (id: number) => void;
}) {
  return (
    <div class="card-grid-2">
      <section class="card" style={{ padding: '20px 22px' }}>
        <div class="facet-title">最近搜索</div>
        {recent.length === 0 ? (
          <EmptyState icon={Clock} text="暂无最近搜索" />
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: '4px' }}>
            {recent.map((r, idx) => (
              <div
                key={idx}
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: '8px',
                }}
              >
                <button
                  type="button"
                  class="suggest-row"
                  style={{ flex: 1 }}
                  onClick={() => onSelectRecent(r)}
                >
                  <span class="truncate">
                    {r.q ||
                      (r.filters?.kind ? fmtKindLabel(r.filters.kind) : '') ||
                      (r.filters?.room
                        ? `在：${roomTitleMap[r.filters.room] || r.filters.room}`
                        : '') ||
                      '筛选条件'}
                  </span>
                </button>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="删除最近搜索"
                  onClick={() => onRemoveRecent(idx)}
                >
                  <X size={14} aria-hidden="true" />
                </button>
              </div>
            ))}
          </div>
        )}
      </section>

      <section class="card" style={{ padding: '20px 22px' }}>
        <div class="facet-title">已保存的搜索</div>
        {saved.length === 0 ? (
          <EmptyState icon={Star} text="搜索后可点星标收藏" />
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: '10px' }}>
            {saved.map((s) => (
              <div
                key={s.id}
                class="card"
                style={{
                  padding: '12px 14px',
                  background: 'var(--card-inset)',
                  display: 'flex',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: '10px',
                }}
              >
                <button
                  type="button"
                  style={{
                    flex: 1,
                    border: 0,
                    background: 'transparent',
                    textAlign: 'left',
                    cursor: 'pointer',
                    minWidth: 0,
                  }}
                  onClick={() => onOpenSaved(s)}
                >
                  <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                    <strong style={{ color: 'var(--ink)' }}>{s.name}</strong>
                    {(s.new_count ?? 0) > 0 && (
                      <span class="chip jade mono">+{s.new_count}</span>
                    )}
                  </div>
                  <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)', marginTop: '3px' }}>
                    {[
                      s.q,
                      s.filters?.kind && `类型：${fmtKindLabel(s.filters.kind)}`,
                      s.filters?.room &&
                        `在：${roomTitleMap[s.filters.room] || s.filters.room}`,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  </div>
                </button>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label="删除收藏搜索"
                  onClick={() => onDeleteSaved(s.id)}
                >
                  <X size={14} aria-hidden="true" />
                </button>
              </div>
            ))}
          </div>
        )}
      </section>
    </div>
  );
}
