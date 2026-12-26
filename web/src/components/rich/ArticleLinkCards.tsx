import { Music2 } from 'lucide-preact';
import {
  blobUrl,
  extractUrlHost,
  navigate,
  safeHttpUrl,
  stripLinkCardPrefix,
} from '../../lib/api';
import type { MessageArticleRef, WebMessageRow } from '../../lib/ui-types';
import { ARTICLE_STATE_CHIP } from '../Motion';

export function MusicCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const title = (rich?.kind === 'music' && rich.title) || m.text || '音乐';
  const artist = (rich?.kind === 'music' && rich.artist) || m.link_source || '音频';
  const musicUrl = safeHttpUrl((rich?.kind === 'music' && rich.url) || m.link_url);

  const inner = (
    <>
      <span class="rm-vinyl-disc" aria-hidden="true">
        <Music2 size={18} />
      </span>
      <span class="grow">
        <b class="truncate" style={{ display: 'block', fontWeight: 600, color: 'var(--ink)' }}>
          {title}
        </b>
        <span class="meta truncate" style={{ display: 'block' }}>
          {artist}
        </span>
      </span>
    </>
  );

  if (musicUrl) {
    return (
      <a href={musicUrl} target="_blank" rel="noopener noreferrer" class="rm-vinyl">
        {inner}
      </a>
    );
  }
  return (
    <div class="rm-vinyl" style={{ cursor: 'default' }}>
      {inner}
    </div>
  );
}

export function ArticleLinkCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const arts: MessageArticleRef[] = m.articles || [];
  if (arts.length > 1) {
    const hero = arts[0];
    const rest = arts.slice(1);
    const heroSt = ARTICLE_STATE_CHIP[hero.capture_state] || null;
    return (
      <div class="rm-digest">
        <button
          type="button"
          class="rm-digest-hero"
          onClick={() => navigate(`/articles/${hero.article_id}`)}
        >
          {hero.cover_sha256 && (
            <img
              class="rm-digest-cover"
              src={blobUrl(hero.cover_sha256, { thumb: 480 })}
              alt=""
              loading="lazy"
            />
          )}
          <div class="rm-digest-hero-body">
            {(!hero.cover_sha256 || heroSt) && (
              <div class="row" style={{ justifyContent: 'space-between' }}>
                {!hero.cover_sha256 && (
                  <span class="rm-digest-pub">
                    {hero.publisher_name || '公众号'} · {arts.length} 篇
                  </span>
                )}
                {heroSt && <span class={heroSt.cls}>{heroSt.label}</span>}
              </div>
            )}
            <span class="rm-digest-title">{hero.title || '头条文章'}</span>
          </div>
        </button>
        <div class="rm-digest-list">
          {rest.map((art) => {
            const st = ARTICLE_STATE_CHIP[art.capture_state] || null;
            return (
              <button
                key={`${art.article_id}-${art.item_index}`}
                type="button"
                class="rm-digest-item"
                onClick={() => navigate(`/articles/${art.article_id}`)}
              >
                <span class="rm-digest-item-title">
                  {art.title || art.canonical_url}
                  {st && (
                    <span class={st.cls} style={{ marginLeft: '6px', fontSize: '12px' }}>
                      {st.label}
                    </span>
                  )}
                </span>
                {art.cover_sha256 && (
                  <img
                    class="rm-digest-thumb"
                    src={blobUrl(art.cover_sha256, { thumb: 240 })}
                    alt=""
                    loading="lazy"
                  />
                )}
              </button>
            );
          })}
        </div>
      </div>
    );
  }

  const single = arts[0];
  const st = single ? ARTICLE_STATE_CHIP[single.capture_state] || null : null;
  const linkRich = rich?.kind === 'link_card' ? rich : null;
  const externalUrl = !single ? safeHttpUrl(linkRich?.url || m.link_url) : null;
  const cardTitle = single?.title || linkRich?.title || stripLinkCardPrefix(m.text) || '链接';
  const cardDigest = linkRich?.desc || '';
  const cardSource =
    single?.publisher_name ||
    linkRich?.source ||
    m.link_source ||
    (externalUrl ? extractUrlHost(externalUrl) : '链接');

  const body = (
    <>
      <span class="row" style={{ alignItems: 'flex-start', gap: '12px' }}>
        <span class="grow" style={{ display: 'flex', flexDirection: 'column', gap: '4px' }}>
          <b class="t2" style={{ fontWeight: 600, lineHeight: 1.45, color: 'var(--ink)' }}>
            {cardTitle}
          </b>
          {cardDigest && (
            <span class="meta t2" style={{ display: '-webkit-box' }}>
              {cardDigest}
            </span>
          )}
        </span>
        {single?.cover_sha256 && (
          <img
            src={blobUrl(single.cover_sha256, { thumb: 240 })}
            alt=""
            loading="lazy"
            style={{
              width: '52px',
              height: '52px',
              borderRadius: '6px',
              objectFit: 'cover',
              flex: 'none',
              background: 'var(--fill)',
            }}
          />
        )}
      </span>
      <span class="row micro" style={{ justifyContent: 'space-between' }}>
        <span class="truncate">{cardSource}</span>
        {st ? (
          <span class={st.cls}>{st.label}</span>
        ) : single && single.capture_state === 'complete' ? (
          <span class="chip">已离线</span>
        ) : null}
      </span>
    </>
  );

  if (single) {
    return (
      <button
        type="button"
        class="rm-article"
        onClick={() => navigate(`/articles/${single.article_id}`)}
      >
        {body}
      </button>
    );
  }
  if (externalUrl) {
    return (
      <a href={externalUrl} target="_blank" rel="noopener noreferrer" class="rm-article">
        {body}
      </a>
    );
  }
  return (
    <div class="rm-article" style={{ cursor: 'default' }}>
      {body}
    </div>
  );
}
