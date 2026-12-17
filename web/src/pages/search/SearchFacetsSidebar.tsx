import type { WebSearchResponse } from '../../lib/ui-types';
import { SegmentedControl } from '../../components/Motion';
import { GlassLoupeBars, type LoupeMonthDatum } from '../../components/Controls';

export const SEARCH_KINDS = [
  { value: '', label: '全部类型' },
  { value: 'body', label: '正文' },
  { value: 'ocr', label: '图片文字' },
  { value: 'voice', label: '语音转写' },
  { value: 'forward', label: '合并转发' },
  { value: 'file', label: '文件名' },
] as const;

export interface SearchHistogramCardProps {
  availYears: string[];
  histYear: string;
  onSelectYear: (year: string) => void;
  urlRel: boolean;
  onChangeRelevance: (rel: boolean) => void;
  monthsOfYear: LoupeMonthDatum[];
  activeMonth: string;
  onSelectMonth: (ym: string) => void;
}

export function SearchHistogramCard({
  availYears,
  histYear,
  onSelectYear,
  urlRel,
  onChangeRelevance,
  monthsOfYear,
  activeMonth,
  onSelectMonth,
}: SearchHistogramCardProps) {
  return (
    <div class="card histogram-card">
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: '12px',
          flexWrap: 'wrap',
        }}
      >
        <div style={{ display: 'flex', gap: '6px', flexWrap: 'wrap' }}>
          {(availYears.length ? availYears : [histYear]).map((y) => (
            <button
              key={y}
              type="button"
              class={`btn btn-sm mono ${histYear === y ? 'btn-primary' : 'btn-ghost'}`}
              onClick={() => onSelectYear(y)}
            >
              {y}
            </button>
          ))}
        </div>
        <div style={{ width: '210px' }}>
          <SegmentedControl
            ariaLabel="排序方式"
            value={urlRel ? 'rel' : 'time'}
            onChange={(v) => onChangeRelevance(v === 'rel')}
            items={[
              { value: 'time', label: '按时间' },
              { value: 'rel', label: '按相关度' },
            ]}
          />
        </div>
      </div>
      <GlassLoupeBars
        months={monthsOfYear}
        activeMonth={activeMonth}
        onSelectMonth={onSelectMonth}
      />
    </div>
  );
}

export interface SearchFacetsSidebarProps {
  msgRes: WebSearchResponse | null;
  urlKind: string;
  urlRoom: string;
  urlSender: string;
  urlHasImage: boolean;
  topRooms: Array<[string, number]>;
  topSenders: Array<[string, number]>;
  facetTitles: Record<string, string>;
  onSelectKind: (kind: string) => void;
  onToggleRoom: (roomId: string) => void;
  onToggleSender: (senderId: string) => void;
  onToggleHasImage: () => void;
}

export function SearchFacetsSidebar({
  msgRes,
  urlKind,
  urlRoom,
  urlSender,
  urlHasImage,
  topRooms,
  topSenders,
  facetTitles,
  onSelectKind,
  onToggleRoom,
  onToggleSender,
  onToggleHasImage,
}: SearchFacetsSidebarProps) {
  const maxRoomCount = Math.max(1, topRooms[0]?.[1] || 1);
  const maxSenderCount = Math.max(1, topSenders[0]?.[1] || 1);

  return (
    <aside class="card" style={{ padding: '16px' }}>
      <div class="facet-group">
        <h3 class="facet-title">内容类型</h3>
        <SegmentedControl
          vertical
          ariaLabel="内容类型"
          value={urlKind}
          onChange={onSelectKind}
          items={SEARCH_KINDS.map((k) => ({
            value: k.value,
            label: k.label,
            count:
              k.value === ''
                ? Object.values(msgRes?.facets?.kind || {}).reduce((a, b) => a + b, 0) ||
                  msgRes?.total
                : msgRes?.facets?.kind?.[k.value] || 0,
          }))}
        />
      </div>

      {topRooms.length > 0 && (
        <div class="facet-group">
          <h3 class="facet-title">会话</h3>
          {topRooms.map(([rid, cnt]) => {
            const active = urlRoom === rid;
            return (
              <button
                key={rid}
                type="button"
                class={`facet-btn ${active ? 'active' : ''}`}
                onClick={() => onToggleRoom(active ? '' : rid)}
              >
                <div class="facet-row">
                  <span class="truncate">{facetTitles[rid] || rid}</span>
                  <span class="mono subtle">{cnt}</span>
                </div>
                <div class="facet-bar">
                  <i style={{ width: `${Math.round((cnt / maxRoomCount) * 100)}%` }} />
                </div>
              </button>
            );
          })}
        </div>
      )}

      {topSenders.length > 0 && (
        <div class="facet-group">
          <h3 class="facet-title">发送人</h3>
          {topSenders.map(([sid, cnt]) => {
            const active = urlSender === sid;
            return (
              <button
                key={sid}
                type="button"
                class={`facet-btn ${active ? 'active' : ''}`}
                onClick={() => onToggleSender(active ? '' : sid)}
              >
                <div class="facet-row">
                  <span class="truncate">{facetTitles[sid] || sid}</span>
                  <span class="mono subtle">{cnt}</span>
                </div>
                <div class="facet-bar">
                  <i style={{ width: `${Math.round((cnt / maxSenderCount) * 100)}%` }} />
                </div>
              </button>
            );
          })}
        </div>
      )}

      <div class="switch-row" onClick={onToggleHasImage}>
        <span style={{ fontSize: 'var(--fs-small)' }}>仅含图片</span>
        <button
          type="button"
          role="switch"
          aria-checked={urlHasImage}
          class="switch-pill"
        />
      </div>
    </aside>
  );
}
