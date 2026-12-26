import { ArrowRight } from 'lucide-preact';
import { blobUrl, fmtShortDate, navigate } from '../../lib/api';
import type {
  ArticleSearchResponse,
  DirectoryResponse,
  MomentSearchResponse,
  SearchLedgerBundle,
  WebSearchHit,
  WebSearchResponse,
} from '../../lib/ui-types';
import { Avatar, EmptyState, SheenCard } from '../../components/Motion';
import { FallbackNotice, MessageHitRow } from './SearchHitCards';

export interface SearchOverviewProps {
  loading: boolean;
  urlQ: string;
  dirRes: DirectoryResponse;
  msgRes: WebSearchResponse | null;
  imgRes: WebSearchResponse | null;
  fileRes: WebSearchResponse | null;
  artRes: ArticleSearchResponse | null;
  momRes: MomentSearchResponse | null;
  ledRes: SearchLedgerBundle | null;
  ledgerTotal?: number;
  onUpdateUrl: (patch: Record<string, string | number>) => void;
  onOpenContext: (hit: WebSearchHit) => void;
}

export function SearchOverview({
  loading,
  urlQ,
  dirRes,
  msgRes,
  imgRes,
  fileRes,
  artRes,
  momRes,
  ledRes,
  ledgerTotal,
  onUpdateUrl,
  onOpenContext,
}: SearchOverviewProps) {
  const ledgerCount = (ledRes?.entries?.length || 0) + (ledRes?.transfers?.length || 0);
  const isEmpty =
    !loading &&
    !msgRes?.hits?.length &&
    !dirRes.rooms.length &&
    !dirRes.people.length &&
    !imgRes?.hits?.length &&
    !fileRes?.hits?.length &&
    !artRes?.hits?.length &&
    !momRes?.hits?.length &&
    ledgerCount === 0;

  const anyFallback = Boolean(
    msgRes?.fallback ||
      imgRes?.fallback ||
      fileRes?.fallback ||
      artRes?.fallback ||
      momRes?.fallback
  );

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: '24px' }}>
      {anyFallback && (
        <FallbackNotice onSwitchExact={() => onUpdateUrl({ mode: 'exact', relevance: '' })} />
      )}
      {(dirRes.rooms.length > 0 || dirRes.people.length > 0) && (
        <section>
          <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '10px' }}>
            <strong>联系人与群聊</strong>
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              onClick={() => onUpdateUrl({ scope: 'contacts' })}
            >
              全部 <ArrowRight size={13} aria-hidden="true" />
            </button>
          </div>
          <div class="card-grid-3">
            {dirRes.rooms.slice(0, 2).map((r) => (
              <SheenCard
                key={r.room_id}
                className="card"
                style={{
                  padding: '14px',
                  border: 0,
                  display: 'flex',
                  gap: '12px',
                  alignItems: 'center',
                  textAlign: 'left',
                  cursor: 'pointer',
                }}
                onClick={() => navigate(`/chat/${encodeURIComponent(r.room_id)}`)}
              >
                <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={40} />
                <div style={{ minWidth: 0, flex: 1 }}>
                  <div class="truncate" style={{ fontWeight: 600 }}>
                    {r.title}
                  </div>
                  <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                    {r.matched?.text}
                  </div>
                </div>
                <span class="chip">{r.kind === 'group' ? '群聊' : '公众号'}</span>
              </SheenCard>
            ))}
            {dirRes.people.slice(0, 3 - Math.min(2, dirRes.rooms.length)).map((p) => (
              <SheenCard
                key={p.handle}
                className="card"
                style={{
                  padding: '14px',
                  border: 0,
                  display: 'flex',
                  gap: '12px',
                  alignItems: 'center',
                  textAlign: 'left',
                  cursor: 'pointer',
                }}
                onClick={() => onUpdateUrl({ sender: p.handle, scope: 'messages' })}
              >
                <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={40} />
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
        </section>
      )}

      {msgRes && msgRes.hits.length > 0 && (
        <section>
          <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '10px' }}>
            <strong>消息（{msgRes.total}）</strong>
            <button
              type="button"
              class="btn btn-ghost btn-sm"
              onClick={() => onUpdateUrl({ scope: 'messages' })}
            >
              全部 <ArrowRight size={13} aria-hidden="true" />
            </button>
          </div>
          {msgRes.hits.slice(0, 3).map((h, idx) => (
            <MessageHitRow
              key={h.id}
              hit={h}
              idx={idx}
              urlQ={urlQ}
              onOpenContext={onOpenContext}
            />
          ))}
        </section>
      )}

      <div class="card-grid-2">
        {imgRes && imgRes.hits.length > 0 && (
          <section class="card" style={{ padding: '16px 18px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
              <strong>图片（{imgRes.total}）</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onClick={() => onUpdateUrl({ scope: 'images' })}
              >
                全部 →
              </button>
            </div>
            <div style={{ display: 'grid', gridTemplateColumns: 'repeat(2, 1fr)', gap: '10px' }}>
              {imgRes.hits.slice(0, 4).map((h) => {
                const thumbSha = h.attachment?.thumb_sha256 || h.attachment?.blob_sha256;
                return (
                  <button
                    key={h.id}
                    type="button"
                    class="media-thumb"
                    aria-label={`查看 ${h.sender_name || '联系人'} 的图片上下文`}
                    onClick={() => onOpenContext(h)}
                  >
                    {thumbSha ? (
                      <img src={blobUrl(thumbSha, { thumb: 240 })} alt="" loading="lazy" />
                    ) : (
                      <span class="subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                        暂无缩略图
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          </section>
        )}

        {fileRes && fileRes.hits.length > 0 && (
          <section class="card" style={{ padding: '16px 18px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
              <strong>文件（{fileRes.total}）</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onClick={() => onUpdateUrl({ scope: 'files' })}
              >
                全部 →
              </button>
            </div>
            {fileRes.hits.slice(0, 4).map((h) => (
              <button
                key={h.id}
                type="button"
                class="suggest-row"
                onClick={() => onOpenContext(h)}
              >
                <span class="truncate">
                  {h.attachment?.filename || h.snippets?.[0]?.text || '[未命名文件]'}
                </span>
                <span class="mono subtle">{fmtShortDate(h.sent_ts)}</span>
              </button>
            ))}
          </section>
        )}

        {artRes && artRes.hits.length > 0 && (
          <section class="card" style={{ padding: '16px 18px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
              <strong>文章（{artRes.total}）</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onClick={() => onUpdateUrl({ scope: 'articles' })}
              >
                全部 →
              </button>
            </div>
            {artRes.hits.slice(0, 4).map((a) => (
              <button
                key={a.id}
                type="button"
                class="suggest-row"
                onClick={() => navigate(`/articles/${a.id}`)}
              >
                <span class="truncate">{a.title || a.canonical_key}</span>
                <span class="mono subtle">{fmtShortDate(a.published_ts)}</span>
              </button>
            ))}
          </section>
        )}

        {momRes && momRes.hits.length > 0 && (
          <section class="card" style={{ padding: '16px 18px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
              <strong>朋友圈（{momRes.total}）</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onClick={() => onUpdateUrl({ scope: 'moments' })}
              >
                全部 →
              </button>
            </div>
            {momRes.hits.slice(0, 4).map((m) => (
              <button
                key={m.id}
                type="button"
                class="suggest-row"
                onClick={() => navigate(`/moments?around=${m.id}`)}
              >
                <span class="truncate">
                  {m.author_name}：{m.text}
                </span>
                <span class="mono subtle">{fmtShortDate(m.posted_ts)}</span>
              </button>
            ))}
          </section>
        )}

        {ledRes && ledgerCount > 0 && (
          <section class="card" style={{ padding: '16px 18px' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
              <strong>账单（{ledgerTotal ?? ledgerCount}）</strong>
              <button
                type="button"
                class="btn btn-ghost btn-sm"
                onClick={() => onUpdateUrl({ scope: 'ledger' })}
              >
                全部 →
              </button>
            </div>
            {ledRes.entries.slice(0, 4).map((e) => (
              <button
                key={`e-${e.id}`}
                type="button"
                class="suggest-row"
                onClick={() => onUpdateUrl({ scope: 'ledger' })}
              >
                <span class="truncate">
                  {e.counterparty || e.category || '账单流水'} · {e.amount_formatted}
                  {e.amount?.currency ? ` ${e.amount.currency}` : ''}
                </span>
                <span class="mono subtle">{fmtShortDate(e.occurred_at)}</span>
              </button>
            ))}
            {ledRes.transfers
              .slice(0, Math.max(0, 4 - Math.min(4, ledRes.entries.length)))
              .map((t) => (
                <button
                  key={`t-${t.transfer_id}`}
                  type="button"
                  class="suggest-row"
                  onClick={() => {
                    if (t.room_id) {
                      navigate(
                        `/chat/${encodeURIComponent(t.room_id)}${
                          t.message_id ? `?around=${t.message_id}` : ''
                        }`
                      );
                    } else {
                      onUpdateUrl({ scope: 'ledger' });
                    }
                  }}
                >
                  <span class="truncate">
                    {t.counterpart_name ||
                      t.room_title ||
                      (t.kind === 'red_envelope' ? '红包' : '转账')}
                    {t.amount ? ` · ${t.amount}` : ''}
                  </span>
                  <span class="mono subtle">{fmtShortDate(t.begin_ts)}</span>
                </button>
              ))}
          </section>
        )}
      </div>

      {isEmpty && (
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
      )}
    </div>
  );
}
