import {
  blobUrl,
  extractUrlHost,
  navigate,
  safeHttpUrl,
  stripLinkCardPrefix,
} from '../../lib/api';
import type { MessageArticleRef, WebMessageRow } from '../../lib/ui-types';
import { ARTICLE_STATE_CHIP } from '../Common';

export function MusicCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const title = (rich?.kind === 'music' && rich.title) || m.text || '音乐';
  const artist = (rich?.kind === 'music' && rich.artist) || m.link_source || '音频';
  const musicUrl = safeHttpUrl((rich?.kind === 'music' && rich.url) || m.link_url);

  const inner = (
    <>
      <span className="rm-vinyl-disc" aria-hidden="true" />
      <span className="grow">
        <b className="truncate">{title}</b>
        <span className="meta truncate">{artist}</span>
      </span>
    </>
  );

  if (musicUrl) {
    return (
      <a href={musicUrl} target="_blank" rel="noopener noreferrer" className="rm rm-vinyl">
        {inner}
      </a>
    );
  }
  return <div className="rm rm-vinyl">{inner}</div>;
}

export function ArticleLinkCard({
  message: m,
  roomKind,
}: {
  message: WebMessageRow;
  roomKind?: string;
}) {
  const rich = m.rich || null;
  const arts: MessageArticleRef[] = m.articles || [];

  if (arts.length > 1 || (roomKind === 'biz' && arts.length === 1)) {
    const hero = arts[0];
    const rest = arts.slice(1);
    return (
      <div className="rm rm-digest">
        <button
          type="button"
          className="bare"
          onClick={() => navigate(`/articles/${hero.article_id}`)}
        >
          {hero.cover_sha256 && (
            <img src={blobUrl(hero.cover_sha256, { thumb: 480 })} alt="" loading="lazy" />
          )}
          <b>{hero.title || '头条文章'}</b>
        </button>
        {rest.map((art) => (
          <button
            key={`${art.article_id}-${art.item_index}`}
            type="button"
            className="bare rm-digest-item"
            onClick={() => navigate(`/articles/${art.article_id}`)}
          >
            <span className="grow">{art.title || art.canonical_url}</span>
            {art.cover_sha256 && (
              <img
                className="thumb"
                src={blobUrl(art.cover_sha256, { thumb: 240 })}
                alt=""
                loading="lazy"
              />
            )}
          </button>
        ))}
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
      <span className="row top">
        <span className="grow">
          <b className="t2">{cardTitle}</b>
          {cardDigest && <span className="meta t2">{cardDigest}</span>}
        </span>
        {single?.cover_sha256 && (
          <img
            src={blobUrl(single.cover_sha256, { thumb: 240 })}
            alt=""
            loading="lazy"
            className="thumb"
          />
        )}
      </span>
      <span className="row micro ends">
        <span className="truncate">{cardSource}</span>
        {st ? (
          <span className={st.cls}>{st.label}</span>
        ) : single && single.capture_state === 'complete' ? (
          <span>已保存</span>
        ) : null}
      </span>
    </>
  );

  if (single) {
    return (
      <button
        type="button"
        className="rm rm-article"
        onClick={() => navigate(`/articles/${single.article_id}`)}
      >
        {body}
      </button>
    );
  }
  if (externalUrl) {
    return (
      <a href={externalUrl} target="_blank" rel="noopener noreferrer" className="rm rm-article">
        {body}
      </a>
    );
  }
  return <div className="rm rm-article">{body}</div>;
}
