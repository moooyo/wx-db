import { ArrowUpRight, BookOpen, Music2, Play } from 'lucide-preact';
import {
  extractUrlHost,
  navigate,
  safeHttpUrl,
  stripLinkCardPrefix,
} from '../../lib/api';
import type { MessageArticleRef, WebMessageRow } from '../../lib/ui-types';
import { ARTICLE_STATE_CHIP, SheenCard, type SheenCardProps } from '../Motion';

export function MusicCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const title = (rich?.kind === 'music' && rich.title) || m.text || '音乐';
  const artist = (rich?.kind === 'music' && rich.artist) || '音频分享';
  const musicUrl = safeHttpUrl((rich?.kind === 'music' && rich.url) || m.link_url);
  const musicSource = m.link_source || null;
  const musicCardProps: SheenCardProps = musicUrl
    ? {
        as: 'a',
        href: musicUrl,
        target: '_blank',
        rel: 'noopener noreferrer',
        title: musicUrl,
        className: 'rm-vinyl',
      }
    : {
        as: 'div',
        className: 'rm-vinyl',
        style: { cursor: 'default' },
      };
  return (
    <SheenCard {...musicCardProps}>
      <span class="rm-vinyl-disc" aria-hidden="true" />
      <div style={{ flex: 1, minWidth: 0 }}>
        <div class="truncate" style={{ fontWeight: 600, color: 'var(--ink)' }}>
          {title}
        </div>
        <div
          class="subtle truncate"
          style={{
            fontSize: 'var(--fs-meta)',
            display: 'flex',
            alignItems: 'center',
            gap: '4px',
          }}
        >
          <Music2 size={12} aria-hidden="true" />
          {artist}
          {musicSource && artist !== musicSource ? ` · ${musicSource}` : ''}
        </div>
      </div>
      {musicUrl && (
        <ArrowUpRight size={14} class="subtle" style={{ flex: '0 0 auto' }} aria-hidden="true" />
      )}
    </SheenCard>
  );
}

export function ArticleLinkCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const arts: MessageArticleRef[] = m.articles || [];
  if (arts.length > 1) {
    const hero = arts[0];
    const rest = arts.slice(1);
    const heroSt = ARTICLE_STATE_CHIP[hero.capture_state] || {
      label: hero.capture_state,
      cls: '',
    };
    return (
      <div class="rm-digest">
        <button
          type="button"
          class="rm-digest-hero press"
          onClick={() => navigate(`/articles/${hero.article_id}`)}
        >
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'space-between',
              gap: '8px',
            }}
          >
            <span class="rm-digest-pub">
              <BookOpen size={13} aria-hidden="true" />
              {hero.publisher_name || '订阅号推送'}
              <span class="mono subtle">· {arts.length} 篇</span>
            </span>
            <span class={`chip ${heroSt.cls}`}>{heroSt.label}</span>
          </div>
          <div class="serif rm-digest-title">{hero.title || '头条文章'}</div>
        </button>
        <div class="rm-digest-list">
          {rest.map((art) => {
            const st = ARTICLE_STATE_CHIP[art.capture_state] || {
              label: art.capture_state,
              cls: '',
            };
            return (
              <button
                key={`${art.article_id}-${art.item_index}`}
                type="button"
                class="rm-digest-item"
                onClick={() => navigate(`/articles/${art.article_id}`)}
              >
                <span class="rm-digest-item-title">{art.title || art.canonical_url}</span>
                <span class={`chip ${st.cls}`}>{st.label}</span>
              </button>
            );
          })}
        </div>
      </div>
    );
  }

  const single = arts[0];
  const st = single
    ? ARTICLE_STATE_CHIP[single.capture_state] || { label: single.capture_state, cls: '' }
    : null;
  const linkRich = rich?.kind === 'link_card' ? rich : null;
  const externalUrl = !single ? safeHttpUrl(linkRich?.url || m.link_url) : null;
  const isServiceNotice = !single && Boolean(linkRich?.is_service_notice);
  const cardTitle = single?.title || linkRich?.title || stripLinkCardPrefix(m.text) || '链接';
  const cardDigest = linkRich?.desc || '';
  const fallbackSource =
    m.sub_type === 4
      ? '视频链接'
      : m.sub_type === 92
        ? '音乐'
        : m.sub_type === 24
          ? '笔记'
          : isServiceNotice
            ? '服务通知'
            : '链接卡片';
  const cardSource =
    single?.publisher_name || linkRich?.source || m.link_source || fallbackSource;
  const externalHost = externalUrl ? extractUrlHost(externalUrl) : '';
  const cardProps: SheenCardProps = single
    ? {
        as: 'button',
        className: 'rm-article',
        onClick: () => navigate(`/articles/${single.article_id}`),
      }
    : externalUrl
      ? {
          as: 'a',
          href: externalUrl,
          target: '_blank',
          rel: 'noopener noreferrer',
          title: externalUrl,
          className: 'rm-article',
        }
      : {
          as: 'div',
          className: 'rm-article',
          style: { cursor: 'default' },
        };

  return (
    <SheenCard {...cardProps}>
      <div
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          gap: '8px',
        }}
      >
        <span
          style={{
            display: 'inline-flex',
            alignItems: 'center',
            gap: '5px',
            fontSize: 'var(--fs-micro)',
            color: 'var(--subtle)',
            minWidth: 0,
          }}
        >
          {m.sub_type === 4 && !single ? (
            <Play size={12} style={{ flex: '0 0 auto' }} aria-hidden="true" />
          ) : m.sub_type === 92 && !single ? (
            <Music2 size={13} style={{ flex: '0 0 auto' }} aria-hidden="true" />
          ) : (
            <BookOpen size={13} style={{ flex: '0 0 auto' }} aria-hidden="true" />
          )}
          <span class="truncate">{cardSource}</span>
        </span>
        {st ? (
          <span class={`chip ${st.cls}`}>{st.label}</span>
        ) : externalUrl ? (
          <span
            class="mono subtle"
            style={{
              display: 'inline-flex',
              alignItems: 'center',
              gap: '3px',
              fontSize: 'var(--fs-micro)',
              flex: '0 0 auto',
              maxWidth: '55%',
            }}
          >
            {externalHost && <span class="truncate">{externalHost}</span>}
            <ArrowUpRight size={13} style={{ flex: '0 0 auto' }} aria-hidden="true" />
          </span>
        ) : null}
      </div>
      <div
        class="serif"
        style={{
          fontSize: 'var(--fs-article)',
          fontWeight: 600,
          color: 'var(--ink)',
          lineHeight: 1.4,
        }}
      >
        {cardTitle}
      </div>
      {cardDigest && (
        <div
          class="subtle"
          style={{
            fontSize: 'var(--fs-meta)',
            lineHeight: 1.55,
            whiteSpace: 'pre-line',
          }}
        >
          {cardDigest}
        </div>
      )}
    </SheenCard>
  );
}
