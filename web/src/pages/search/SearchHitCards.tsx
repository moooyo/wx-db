import { FileText, Image as ImageIcon, Layers, Sparkles } from 'lucide-preact';
import {
  blobUrl,
  fmtBytes,
  fmtFullDateTime,
  fmtOffset,
  fmtShortDate,
  navigate,
} from '../../lib/api';
import type {
  ArticleSearchResponse,
  DirectoryResponse,
  LightboxMedia,
  MomentSearchResponse,
  SearchLedgerBundle,
  WebSearchHit,
  WebSearchResponse,
} from '../../lib/ui-types';
import {
  Avatar,
  EmptyState,
  HighlightText,
  InfiniteScrollFooter,
  KindChip,
  SheenCard,
} from '../../components/Motion';
import type { LoupeMonthDatum } from './GlassLoupeBars';
import { SearchFacetsSidebar, SearchHistogramCard } from './SearchFacetsSidebar';

export function FallbackNotice({
  onSwitchExact,
}: {
  onSwitchExact: () => void;
}) {
  return (
    <div class="search-fallback-banner">
      <span style={{ display: 'inline-flex', alignItems: 'center', gap: '6px' }}>
        <Sparkles size={14} aria-hidden="true" />
        <span>未找到完全一致的记录，已自动容错匹配近似结果</span>
      </span>
      <button type="button" class="btn btn-ghost btn-sm" onClick={onSwitchExact}>
        改用精确模式
      </button>
    </div>
  );
}

export function MessageHitRow({
  hit: h,
  idx,
  urlQ,
  onOpenContext,
}: {
  hit: WebSearchHit;
  idx: number;
  urlQ: string;
  onOpenContext: (hit: WebSearchHit) => void;
}) {
  const primary = h.snippets?.[0];
  return (
    <button
      key={h.id}
      type="button"
      class={`hit-row press ${idx < 10 ? 'rise' : ''}`}
      style={idx < 10 ? { animationDelay: `${idx * 28}ms` } : undefined}
      onClick={() => onOpenContext(h)}
    >
      <Avatar id={h.room_id} name={h.room_title} sha256={h.room_avatar} size={40} />
      <div style={{ flex: 1, minWidth: 0 }}>
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            gap: '8px',
            flexWrap: 'wrap',
            marginBottom: '4px',
          }}
        >
          <strong style={{ color: 'var(--ink)' }}>{h.room_title}</strong>
          {h.room_id !== h.sender && (
            <span class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
              {h.sender_name}
            </span>
          )}
          <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
            {fmtFullDateTime(h.sent_ts)}
          </span>
          {primary && <KindChip kind={primary.kind} />}
          {h.semantic && <span class="chip kind-semantic">语义</span>}
          {h.recalled && <KindChip kind="recalled" />}
        </div>
        {h.forward_title && (
          <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginBottom: '3px' }}>
            {h.forward_title}
          </div>
        )}
        <div class="msg-text" style={{ fontSize: 'var(--fs-body)' }}>
          {primary?.offset_ms != null && (
            <span class="chip kind-voice mono" style={{ marginRight: '6px' }}>
              {fmtOffset(primary.offset_ms)}
            </span>
          )}
          {primary ? (
            <HighlightText text={primary.text} byteSpans={primary.spans} query={urlQ} />
          ) : (
            '—'
          )}
        </div>
      </div>
      {h.attachment?.blob_sha256 && primary?.kind === 'ocr' && (
        <img
          src={blobUrl(h.attachment.thumb_sha256 || h.attachment.blob_sha256, { thumb: 240 })}
          alt=""
          style={{
            width: '56px',
            height: '56px',
            borderRadius: '10px',
            objectFit: 'cover',
            flexShrink: 0,
          }}
        />
      )}
    </button>
  );
}

export type PaginatedScope = 'messages' | 'images' | 'files' | 'moments' | 'articles';

export interface SearchScopeResultsProps {
  scope: string;
  urlQ: string;
  urlRoom: string;
  urlSender: string;
  urlMonth: string;
  urlKind: string;
  urlHasImage: boolean;
  urlRel: boolean;
  msgRes: WebSearchResponse | null;
  dirRes: DirectoryResponse;
  imgRes: WebSearchResponse | null;
  fileRes: WebSearchResponse | null;
  momRes: MomentSearchResponse | null;
  artRes: ArticleSearchResponse | null;
  ledRes: SearchLedgerBundle | null;
  availYears: string[];
  histYear: string;
  monthsOfYear: LoupeMonthDatum[];
  topRooms: Array<[string, number]>;
  topSenders: Array<[string, number]>;
  facetTitles: Record<string, string>;
  loadingMoreScope: PaginatedScope | null;
  moreErrorScope: PaginatedScope | null;
  onSelectYear: (year: string) => void;
  onUpdateUrl: (patch: Record<string, string | number>) => void;
  onLoadMore: (scope: PaginatedScope) => void;
  onOpenContext: (hit: WebSearchHit) => void;
  onOpenSameImage: (sha256: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
}

export function SearchScopeResults({
  scope,
  urlQ,
  urlRoom,
  urlSender,
  urlMonth,
  urlKind,
  urlHasImage,
  urlRel,
  msgRes,
  dirRes,
  imgRes,
  fileRes,
  momRes,
  artRes,
  ledRes,
  availYears,
  histYear,
  monthsOfYear,
  topRooms,
  topSenders,
  facetTitles,
  loadingMoreScope,
  moreErrorScope,
  onSelectYear,
  onUpdateUrl,
  onLoadMore,
  onOpenContext,
  onOpenSameImage,
  onOpenLightbox,
}: SearchScopeResultsProps) {
  if (scope === 'messages') {
    return (
      <div class="search-msg-grid">
        <div>
          <SearchHistogramCard
            availYears={availYears}
            histYear={histYear}
            onSelectYear={onSelectYear}
            urlRel={urlRel}
            onChangeRelevance={(rel) => onUpdateUrl({ relevance: rel ? '1' : '0' })}
            monthsOfYear={monthsOfYear}
            activeMonth={urlMonth}
            onSelectMonth={(ym) => onUpdateUrl({ month: ym })}
          />

          {msgRes?.fallback && (
            <FallbackNotice
              onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })}
            />
          )}

          {!msgRes?.hits?.length ? (
            <div class="card">
              <EmptyState
                text="没有结果"
                action={
                  <button
                    type="button"
                    class="btn btn-secondary btn-sm"
                    onClick={() => navigate('/search')}
                  >
                    清除条件
                  </button>
                }
              />
            </div>
          ) : (
            <>
              {msgRes.hits.map((h, idx) => (
                <MessageHitRow
                  key={h.id}
                  hit={h}
                  idx={idx}
                  urlQ={urlQ}
                  onOpenContext={onOpenContext}
                />
              ))}
              <InfiniteScrollFooter
                hasMore={Boolean(msgRes.next_cursor)}
                loading={loadingMoreScope === 'messages'}
                error={moreErrorScope === 'messages'}
                cursor={msgRes.next_cursor}
                onLoadMore={() => onLoadMore('messages')}
                endText={`已加载全部 ${(msgRes.total ?? msgRes.hits.length).toLocaleString('en-US')} 条`}
              />
            </>
          )}
        </div>

        <div class="search-facets-desktop">
          <SearchFacetsSidebar
            msgRes={msgRes}
            urlKind={urlKind}
            urlRoom={urlRoom}
            urlSender={urlSender}
            urlHasImage={urlHasImage}
            topRooms={topRooms}
            topSenders={topSenders}
            facetTitles={facetTitles}
            onSelectKind={(k) => onUpdateUrl({ kind: k })}
            onToggleRoom={(rid) => onUpdateUrl({ room: rid })}
            onToggleSender={(sid) => onUpdateUrl({ sender: sid })}
            onToggleHasImage={() => onUpdateUrl({ has_image: urlHasImage ? '' : '1' })}
          />
        </div>
      </div>
    );
  }

  if (scope === 'contacts') {
    if (dirRes.rooms.length === 0 && dirRes.people.length === 0) {
      return <EmptyState text="没有结果" />;
    }
    return (
      <div class="card-grid-3">
        {dirRes.rooms.map((r) => (
          <SheenCard
            key={r.room_id}
            className="card"
            style={{
              padding: '16px',
              border: 0,
              display: 'flex',
              gap: '12px',
              alignItems: 'center',
              textAlign: 'left',
              cursor: 'pointer',
            }}
            onClick={() => navigate(`/chat/${encodeURIComponent(r.room_id)}`)}
          >
            <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={42} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div class="truncate" style={{ fontWeight: 600 }}>
                {r.title}
              </div>
              <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                {r.matched?.field} · {r.matched?.text}
              </div>
            </div>
            <span class="chip">{r.kind === 'group' ? '群聊' : '公众号'}</span>
          </SheenCard>
        ))}
        {dirRes.people.map((p) => (
          <SheenCard
            key={p.handle}
            className="card"
            style={{
              padding: '16px',
              border: 0,
              display: 'flex',
              gap: '12px',
              alignItems: 'center',
              textAlign: 'left',
              cursor: 'pointer',
            }}
            onClick={() => onUpdateUrl({ sender: p.handle, scope: 'messages' })}
          >
            <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={42} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div class="truncate" style={{ fontWeight: 600 }}>
                {p.display_name}
              </div>
              <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                {p.matched?.text}
              </div>
            </div>
            <span class="chip">联系人</span>
          </SheenCard>
        ))}
      </div>
    );
  }

  if (scope === 'images') {
    if (!imgRes?.hits?.length) {
      return <EmptyState icon={ImageIcon} text="没有结果" />;
    }
    return (
      <>
        {imgRes.fallback && (
          <FallbackNotice onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })} />
        )}
        <div class="card-grid-3">
          {imgRes.hits.map((h) => {
            const sha = h.attachment?.blob_sha256;
            const refCnt = h.attachment?.blob_ref_count ?? null;
            return (
              <div
                key={h.id}
                class="card"
                style={{ overflow: 'hidden', display: 'flex', flexDirection: 'column' }}
              >
                {sha && (
                  <SheenCard
                    ariaLabel={`预览来自 ${h.room_title || '会话'} 的图片`}
                    style={{
                      border: 0,
                      padding: 0,
                      background: 'var(--sunken)',
                      height: '180px',
                      cursor: 'pointer',
                    }}
                    onClick={() =>
                      onOpenLightbox({
                        sha256: sha,
                        kind: 'image',
                        roomId: h.room_id,
                        messageId: h.id,
                      })
                    }
                  >
                    <img
                      src={blobUrl(sha, { thumb: 480 })}
                      alt=""
                      loading="lazy"
                      style={{ width: '100%', height: '100%', objectFit: 'cover', display: 'block' }}
                    />
                  </SheenCard>
                )}
                <div
                  style={{
                    padding: '12px 14px',
                    display: 'flex',
                    flexDirection: 'column',
                    gap: '6px',
                    flex: 1,
                  }}
                >
                  {h.snippets?.[0] && (
                    <div
                      style={{
                        fontSize: 'var(--fs-meta)',
                        color: 'var(--ink-2)',
                        lineHeight: 1.5,
                        display: '-webkit-box',
                        WebkitLineClamp: 3,
                        WebkitBoxOrient: 'vertical',
                        overflow: 'hidden',
                      }}
                    >
                      <HighlightText
                        text={h.snippets[0].text}
                        byteSpans={h.snippets[0].spans}
                        query={urlQ}
                      />
                    </div>
                  )}
                  <div
                    style={{
                      marginTop: 'auto',
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      fontSize: 'var(--fs-micro)',
                    }}
                  >
                    <span class="subtle truncate">
                      {h.room_title} · {fmtShortDate(h.sent_ts)}
                    </span>
                    {sha && (
                      <button
                        type="button"
                        class="chip press"
                        style={{ border: 0, cursor: 'pointer' }}
                        onClick={() => onOpenSameImage(sha)}
                      >
                        <Layers size={11} aria-hidden="true" />
                        出现 {refCnt ?? '…'} 处
                      </button>
                    )}
                  </div>
                </div>
              </div>
            );
          })}
        </div>
        <InfiniteScrollFooter
          hasMore={Boolean(imgRes.next_cursor)}
          loading={loadingMoreScope === 'images'}
          error={moreErrorScope === 'images'}
          cursor={imgRes.next_cursor}
          onLoadMore={() => onLoadMore('images')}
          endText={`已加载全部 ${(imgRes.total ?? imgRes.hits.length).toLocaleString('en-US')} 张`}
        />
      </>
    );
  }

  if (scope === 'files') {
    if (!fileRes?.hits?.length) {
      return <EmptyState icon={FileText} text="没有结果" />;
    }
    return (
      <>
        {fileRes.fallback && (
          <FallbackNotice onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })} />
        )}
        <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
          {fileRes.hits.map((h) => {
            const snippet = h.snippets?.[0];
            const fname = h.attachment?.filename || snippet?.text || '文件';
            const useSnippetSpans = Boolean(snippet && fname === snippet.text);
            const ext = fname.includes('.')
              ? (fname.split('.').pop() || 'FILE').slice(0, 5).toUpperCase()
              : 'FILE';
            return (
              <div
                key={h.id}
                class="card"
                style={{ padding: '14px 16px', display: 'flex', alignItems: 'center', gap: '14px' }}
              >
                <span class="chip mono" style={{ height: '36px', padding: '0 10px', fontWeight: 600 }}>
                  {ext}
                </span>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div style={{ fontWeight: 550 }}>
                    <HighlightText
                      text={fname}
                      byteSpans={useSnippetSpans ? snippet?.spans : undefined}
                      query={urlQ}
                    />
                  </div>
                  <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                    {h.attachment?.size_bytes != null
                      ? `${fmtBytes(h.attachment.size_bytes)} · `
                      : ''}
                    {h.room_title} · {h.sender_name} · {fmtShortDate(h.sent_ts)}
                  </div>
                </div>
                <button
                  type="button"
                  class="btn btn-secondary btn-sm press"
                  onClick={() => onOpenContext(h)}
                >
                  上下文
                </button>
              </div>
            );
          })}
        </div>
        <InfiniteScrollFooter
          hasMore={Boolean(fileRes.next_cursor)}
          loading={loadingMoreScope === 'files'}
          error={moreErrorScope === 'files'}
          cursor={fileRes.next_cursor}
          onLoadMore={() => onLoadMore('files')}
          endText={`已加载全部 ${(fileRes.total ?? fileRes.hits.length).toLocaleString('en-US')} 个文件`}
        />
      </>
    );
  }

  if (scope === 'moments') {
    if (!momRes?.hits?.length) {
      return <EmptyState text="没有结果" />;
    }
    return (
      <>
        {momRes.fallback && (
          <FallbackNotice onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })} />
        )}
        {momRes.hits.map((m) => (
          <button
            key={m.id}
            type="button"
            class="card moment-card press"
            style={{ width: '100%', textAlign: 'left', border: 0, cursor: 'pointer', display: 'block' }}
            onClick={() => navigate(`/moments?around=${m.id}`)}
          >
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: '8px', marginBottom: '6px' }}>
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: '6px' }}>
                <strong style={{ color: 'var(--ink)' }}>{m.author_name}</strong>
                {m.semantic && <span class="chip kind-semantic">语义</span>}
              </span>
              <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                {fmtFullDateTime(m.posted_ts)} · 定位 →
              </span>
            </div>
            <div class="msg-text">
              <HighlightText text={m.text} query={urlQ} />
            </div>
          </button>
        ))}
        <InfiniteScrollFooter
          hasMore={Boolean(momRes.next_cursor)}
          loading={loadingMoreScope === 'moments'}
          error={moreErrorScope === 'moments'}
          cursor={momRes.next_cursor}
          onLoadMore={() => onLoadMore('moments')}
          endText={`已加载全部 ${(momRes.total ?? momRes.hits.length).toLocaleString('en-US')} 条`}
        />
      </>
    );
  }

  if (scope === 'articles') {
    if (!artRes?.hits?.length) {
      return <EmptyState text="没有结果" />;
    }
    return (
      <>
        {artRes.fallback && (
          <FallbackNotice onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })} />
        )}
        {artRes.hits.map((a) => (
          <button
            key={a.id}
            type="button"
            class="hit-row press"
            onClick={() => navigate(`/articles/${a.id}`)}
          >
            <div style={{ flex: 1, minWidth: 0 }}>
              <div
                class="serif"
                style={{ fontSize: 'var(--fs-article)', fontWeight: 600, color: 'var(--ink)' }}
              >
                <HighlightText text={a.title || a.canonical_key} query={urlQ} />
              </div>
              <div
                class="subtle"
                style={{
                  fontSize: 'var(--fs-meta)',
                  marginTop: '4px',
                  display: 'flex',
                  alignItems: 'center',
                  gap: '6px',
                  flexWrap: 'wrap',
                }}
              >
                <span>
                  {a.publisher_name || a.publisher_id} · {fmtShortDate(a.published_ts)}
                </span>
                {a.semantic && <span class="chip kind-semantic">语义</span>}
              </div>
              {a.snippets?.[0] && (
                <div class="muted" style={{ fontSize: 'var(--fs-small)', marginTop: '6px' }}>
                  <HighlightText text={a.snippets[0].text} byteSpans={a.snippets[0].spans} />
                </div>
              )}
            </div>
          </button>
        ))}
        <InfiniteScrollFooter
          hasMore={Boolean(artRes.next_cursor)}
          loading={loadingMoreScope === 'articles'}
          error={moreErrorScope === 'articles'}
          cursor={artRes.next_cursor}
          onLoadMore={() => onLoadMore('articles')}
          endText={`已加载全部 ${(artRes.total ?? artRes.hits.length).toLocaleString('en-US')} 篇`}
        />
      </>
    );
  }

  // Ledger scope
  if (!ledRes?.transfers?.length && !ledRes?.entries?.length) {
    return <EmptyState text="没有结果" />;
  }
  return (
    <div class="data-table-wrap">
      <table class="data-table">
        <thead>
          <tr>
            <th>时间</th>
            <th>类型</th>
            <th>会话</th>
            <th>对方 / 备注</th>
            <th class="num">金额</th>
          </tr>
        </thead>
        <tbody>
          {(ledRes?.entries || []).map((e) => (
            <tr key={`e-${e.id}`}>
              <td class="mono subtle">{fmtShortDate(e.occurred_at)}</td>
              <td>
                <span class="chip">账单流水</span>
              </td>
              <td class="subtle">—</td>
              <td>{e.counterparty || '—'}</td>
              <td class="num">
                {e.amount_formatted} {e.amount?.currency}
              </td>
            </tr>
          ))}
          {(ledRes?.transfers || []).map((t) => {
            const pLabel = t.payer_is_self ? '我' : t.payer_name;
            const rLabel = t.receiver_is_self ? '我' : t.receiver_name;
            const amtColor =
              t.direction === 'in'
                ? 'var(--jade)'
                : t.direction === 'out'
                  ? 'var(--ink)'
                  : 'var(--subtle)';
            const amtPrefix = t.direction === 'in' ? '+' : t.direction === 'out' ? '-' : '';
            const chatHref = t.room_id
              ? `/chat/${encodeURIComponent(t.room_id)}${t.message_id ? `?around=${t.message_id}` : ''}`
              : null;
            return (
              <tr key={`t-${t.transfer_id}`}>
                <td class="mono subtle">{fmtShortDate(t.begin_ts)}</td>
                <td>
                  <span class="chip">{t.kind === 'red_envelope' ? '红包' : '转账'}</span>
                </td>
                <td>
                  {chatHref ? (
                    <a
                      href={chatHref}
                      onClick={(e) => {
                        e.preventDefault();
                        navigate(chatHref);
                      }}
                    >
                      {t.room_title || t.room_id}
                    </a>
                  ) : (
                    '—'
                  )}
                </td>
                <td>
                  {t.kind === 'transfer' && (pLabel || rLabel) ? (
                    <>
                      <span
                        style={
                          t.payer_is_self ? { fontWeight: 600, color: 'var(--jade)' } : undefined
                        }
                      >
                        {pLabel || '—'}
                      </span>
                      <span class="subtle" style={{ margin: '0 5px' }}>
                        →
                      </span>
                      <span
                        style={
                          t.receiver_is_self
                            ? { fontWeight: 600, color: 'var(--jade)' }
                            : undefined
                        }
                      >
                        {rLabel || '—'}
                      </span>
                    </>
                  ) : (
                    t.counterpart_name || '—'
                  )}
                  {t.memo ? ` · ${t.memo}` : ''}
                </td>
                <td class="num" style={{ color: amtColor, fontWeight: 550 }}>
                  {t.amount ? `${amtPrefix}${t.amount}` : '—'}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}
