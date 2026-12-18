/**
 * Clean-room Dinggao-archetype rich message renderers covering every WeChat
 * message variant supported by `wx-protocol::RichPayload`.
 */
import { useRef, useState } from 'preact/hooks';
import {
  BookOpen,
  Gift,
  Layers,
  MapPin,
  Radio,
  Play,
  Phone,
  Megaphone,
  AppWindow,
  UserSquare2,
  Building2,
  Music2,
  Package,
  ArrowUpRight,
  ScanText,
  CornerUpLeft,
  CircleDot,
  Film,
} from 'lucide-preact';
import {
  blobUrl,
  extractUrlHost,
  fmtBytes,
  isPlayableVideo,
  navigate,
  parseJsonSafe,
  safeHttpUrl,
  stripLinkCardPrefix,
} from '../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageArticleRef,
  WebMessageRow,
} from '../lib/ui-types';
import { Avatar, SheenCard, type SheenCardProps } from './Motion';
import { VoicePlayer } from './Overlays';

const ARTICLE_STATE_CHIP: Record<string, { label: string; cls: string }> = {
  complete: { label: '已离线', cls: 'jade' },
  pending: { label: '待抓取', cls: 'warn' },
  partial: { label: '部分保存', cls: 'warn' },
  blocked: { label: '被拦截', cls: 'danger' },
  failed: { label: '抓取失败', cls: 'danger' },
  deleted: { label: '已删除', cls: 'kind-recalled' },
};

function LivePhotoCard({
  imageSha,
  liveVideoSha,
  onOpenLightbox,
}: {
  imageSha: string;
  liveVideoSha: string | null;
  onOpenLightbox: () => void;
}) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const [liveActive, setLiveActive] = useState(false);
  const [withSound, setWithSound] = useState(false);

  const startLive = (unmuted = false) => {
    setWithSound(unmuted);
    setLiveActive(true);
    requestAnimationFrame(() => {
      const v = videoRef.current;
      if (!v) return;
      v.muted = !unmuted;
      v.currentTime = 0;
      v.play().catch(() => {
        v.muted = true;
        v.play().catch(() => {});
      });
    });
  };

  const stopLive = () => {
    const v = videoRef.current;
    if (v) {
      v.pause();
      v.currentTime = 0;
    }
    setLiveActive(false);
    setWithSound(false);
  };

  return (
    <SheenCard
      className={`msg-img-card rm-live-card ${liveActive ? 'playing' : ''}`}
      onMouseEnter={() => liveVideoSha && startLive(false)}
      onMouseLeave={() => liveVideoSha && stopLive()}
      onClick={onOpenLightbox}
    >
      <img src={blobUrl(imageSha, { thumb: 480 })} alt="实况照片" loading="lazy" />
      {liveVideoSha && (
        <>
          <video
            ref={videoRef}
            class={`rm-live-video ${liveActive ? 'visible' : ''}`}
            src={blobUrl(liveVideoSha)}
            muted={!withSound}
            playsInline
            loop
            preload="metadata"
          />
          <button
            type="button"
            class={`rm-live-badge ${liveActive ? 'active' : ''}`}
            aria-label={liveActive ? '停止播放实况' : '播放实况照片'}
            title="悬停或点击播放实况"
            onClick={(e) => {
              e.stopPropagation();
              if (liveActive) stopLive();
              else startLive(true);
            }}
          >
            <CircleDot size={12} aria-hidden="true" />
            <span>实况</span>
          </button>
        </>
      )}
    </SheenCard>
  );
}

export interface RichMessageBodyProps {
  message: WebMessageRow;
  roomId: string;
  ocrOpen: Record<string, boolean>;
  onToggleOcr: (key: string) => void;
  onOpenLightbox: (media: LightboxMedia) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    rect: AnchorRect,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onJumpToMessage?: (msgId: number) => void;
}

export function RichMessageBody({
  message,
  roomId,
  ocrOpen,
  onToggleOcr,
  onOpenLightbox,
  onOpenForward,
  onJumpToMessage,
}: RichMessageBodyProps) {
  const m = message;
  const rich = m.rich || null;
  const fwd = parseJsonSafe<ForwardItem[] | { items?: ForwardItem[] } | null>(
    m.forwarded_json,
    null
  );
  const fwdItems: ForwardItem[] = Array.isArray(fwd) ? fwd : fwd?.items || [];

  const renderPrimary = () => {
    // 1. Sticker / Emoticon (47, _) | (49, 8)
    if (m.sticker_sha256) {
      const stickerAlt = (rich?.kind === 'sticker' && rich.caption) || m.text || '表情';
      return (
        <div
          style={{
            marginTop: '4px',
            display: 'inline-flex',
            flexDirection: 'column',
            gap: '4px',
          }}
        >
          <img
            src={blobUrl(m.sticker_sha256)}
            alt={stickerAlt}
            loading="lazy"
            style={{
              width: '108px',
              height: '108px',
              objectFit: 'contain',
              borderRadius: '14px',
              background: 'var(--paper-2)',
              padding: '6px',
              boxShadow: 'var(--ring-soft)',
            }}
          />
        </div>
      );
    }

    // 2. Merged Forward -> 3-Card Liquid Glass Stack (49, 19)
    if (fwdItems.length > 0) {
      const title = m.text?.split('\n')[0] || '聊天记录';
      const fmtPreview = (fi: ForwardItem) => {
        const isLink = fi.datatype === '5' || Boolean(fi.url);
        const isNested = fi.datatype === '17' || (Array.isArray(fi.items) && fi.items.length > 0);
        const body = fi.text || fi.title || '';
        if (isLink && !body.startsWith('[链接]')) return `[链接] ${body}`;
        if (isNested && !body.startsWith('[聊天记录]')) return `[聊天记录] ${fi.title || body}`;
        return body;
      };
      return (
        <div class="rm-stack-wrap">
          <span class="rm-stack-back2" aria-hidden="true" />
          <span class="rm-stack-back1" aria-hidden="true" />
          <SheenCard
            className="rm-stack-front"
            onClick={(e) =>
              onOpenForward(
                title,
                fwdItems,
                e.currentTarget.getBoundingClientRect(),
                m.attachments || [],
                m.id
              )
            }
          >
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
                  gap: '6px',
                  fontWeight: 600,
                  color: 'var(--ink)',
                }}
              >
                <Layers size={15} aria-hidden="true" />
                {title}
              </span>
              <span class="chip mono">{fwdItems.length} 条</span>
            </div>
            {fwdItems.slice(0, 2).map((fi, i) => (
              <div key={i} class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                {fi.sender ? `${fi.sender}：` : ''}
                {fmtPreview(fi)}
              </div>
            ))}
          </SheenCard>
        </div>
      );
    }

    // 3. Transfer -> Apple Cash / Wire Transfer Flow Card (49, 2000)
    if (rich?.kind === 'transfer' || (m.msg_type === 49 && m.sub_type === 2000)) {
      const amount = (rich?.kind === 'transfer' && rich.amount) || m.text || '转账';
      const memo = (rich?.kind === 'transfer' && rich.memo) || '';
      const info = m.transfer_info;
      const dir = info?.direction || (m.outgoing ? 'out' : 'in');
      const statusText = info?.status_text || m.transfer_status;
      const payerLabel = info ? (info.payer_is_self ? '我' : info.payer_name) : null;
      const receiverLabel = info ? (info.receiver_is_self ? '我' : info.receiver_name) : null;
      const isReceipt = info?.pay_subtype === '3';
      const isRefund = info?.pay_subtype === '4';
      const isOther = dir === 'other';

      let targetLine = '';
      if (isReceipt) {
        if (isOther && receiverLabel) targetLine = `${receiverLabel} 已收款`;
        else if (payerLabel) targetLine = `来自 ${payerLabel}`;
      } else if (isRefund) {
        if (payerLabel) targetLine = `已退还给 ${payerLabel}`;
      } else if (receiverLabel) {
        targetLine = `转给 ${receiverLabel}`;
      }
      const subline =
        targetLine && memo ? `${targetLine} · ${memo}` : targetLine || memo || '微信转账';

      const roleText = dir === 'out' ? '转出' : dir === 'in' ? '收到' : '群内转账';
      const statusCls =
        statusText === '已收款' ? 'jade' : statusText === '待收款' ? 'warn' : '';
      const hasFlowPair = Boolean(payerLabel && receiverLabel);

      return (
        <SheenCard
          as={isOther ? 'div' : 'button'}
          className={`rm-transfer ${isOther ? 'rm-transfer-other' : ''}`}
          onClick={isOther ? undefined : () => navigate('/ledger/transfers')}
        >
          <div class="rm-transfer-top">
            <span class="rm-transfer-orb">¥</span>
            <div style={{ flex: 1, minWidth: 0 }}>
              <div
                class="mono"
                style={{
                  fontSize: '20px',
                  fontWeight: 600,
                  color: isOther ? 'var(--subtle)' : 'var(--ink)',
                }}
              >
                {amount}
              </div>
              <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                {subline}
              </div>
            </div>
            {statusText && <span class={`chip ${statusCls}`}>{statusText}</span>}
          </div>
          <div class="rm-transfer-flow">
            <span>微信转账 · {roleText}</span>
            {hasFlowPair ? (
              <span class="rm-transfer-parties truncate">
                {payerLabel} → {receiverLabel}
              </span>
            ) : (
              <span class="rm-flow-dots" aria-hidden="true">
                <i />
                <i />
                <i />
              </span>
            )}
          </div>
        </SheenCard>
      );
    }

    // 4. Red Packet & Group Split Bill -> Spatial Tilt Vermilion Foil Pass (49, 2001/2003)
    if (
      rich?.kind === 'red_packet' ||
      (m.msg_type === 49 && (m.sub_type === 2001 || m.sub_type === 2003))
    ) {
      const isGroupSplit = rich?.kind === 'red_packet' ? rich.is_group_split : false;
      const wish =
        (rich?.kind === 'red_packet' && rich.wish) ||
        (isGroupSplit ? '群收款' : '恭喜发财，大吉大利');
      const cardLabel = isGroupSplit ? '群收款' : '微信红包';
      return (
        <SheenCard className="rm-redpacket" onClick={() => navigate('/ledger/red-packets')}>
          <div class="rm-redpacket-body">
            <span class="rm-redpacket-seal">
              <Gift size={19} aria-hidden="true" />
            </span>
            <div style={{ flex: 1, minWidth: 0 }}>
              <div style={{ fontSize: 'var(--fs-h2)', fontWeight: 600 }}>{wish}</div>
              <div style={{ fontSize: 'var(--fs-meta)', opacity: 0.82, marginTop: '2px' }}>
                {m.transfer_status || cardLabel}
              </div>
            </div>
          </div>
          <div class="rm-redpacket-foot">
            <span>{cardLabel}</span>
            <span>{m.outgoing ? '我发出' : '查看详情 ↗'}</span>
          </div>
        </SheenCard>
      );
    }

    // 5. Location (48, 0) & Live Location Share (49, 17)
    if (
      rich?.kind === 'location' ||
      m.msg_type === 48 ||
      (m.msg_type === 49 && m.sub_type === 17)
    ) {
      const isLive = m.msg_type === 49 && m.sub_type === 17;
      const locRich = rich?.kind === 'location' ? rich : null;
      const poi = locRich?.poi || locRich?.label || m.text || '位置信息';
      const addr =
        locRich?.poi && locRich?.label && locRich.label !== locRich.poi ? locRich.label : '';
      return (
        <div class="rm-map">
          <div class="rm-map-canvas">
            <span class={`rm-map-pin ${isLive ? 'live' : ''}`}>
              {isLive ? (
                <Radio size={15} aria-hidden="true" />
              ) : (
                <MapPin size={15} aria-hidden="true" />
              )}
            </span>
          </div>
          <div class="rm-map-info">
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: '8px',
              }}
            >
              <strong style={{ color: 'var(--ink)', fontSize: 'var(--fs-ui)' }}>{poi}</strong>
              <span class={`chip ${isLive ? 'jade' : ''}`}>{isLive ? '实时位置' : '位置'}</span>
            </div>
            {addr && (
              <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                {addr}
              </div>
            )}
          </div>
        </div>
      );
    }

    // 6. Personal Contact Card (42, 0) & WeCom / Kefu Contact Card (66|67, 0)
    if (
      rich?.kind === 'contact_card' ||
      m.msg_type === 42 ||
      m.msg_type === 66 ||
      m.msg_type === 67
    ) {
      const isWecom = m.msg_type === 66 || m.msg_type === 67;
      const cleanName = (rich?.kind === 'contact_card' && rich.nickname) || m.text || '联系人';
      return (
        <SheenCard as="div" className="rm-contact">
          <div class="rm-contact-top">
            <Avatar id={cleanName} name={cleanName} size={40} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div class="truncate" style={{ fontWeight: 600, color: 'var(--ink)' }}>
                {cleanName}
              </div>
              <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                {isWecom ? '企业微信联系人' : '微信联系人'}
              </div>
            </div>
          </div>
          <div class="rm-contact-foot">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: '4px' }}>
              {isWecom ? (
                <Building2 size={12} aria-hidden="true" />
              ) : (
                <UserSquare2 size={12} aria-hidden="true" />
              )}
              {isWecom ? '企业微信名片' : '个人名片'}
            </span>
            <span class="mono">CARD</span>
          </div>
        </SheenCard>
      );
    }

    // 7. VoIP Call (50, 0)
    if (rich?.kind === 'voip_call' || m.msg_type === 50) {
      const label = (rich?.kind === 'voip_call' && rich.text) || m.text || '语音/视频通话';
      return (
        <div class="rm-call-pill">
          <span class="rm-call-icon">
            <Phone size={13} aria-hidden="true" />
          </span>
          <span>{label}</span>
        </div>
      );
    }

    // 8. Channels Video (49, 51) & Channels Live (49, 63)
    if (
      rich?.kind === 'channels' ||
      (m.msg_type === 49 && (m.sub_type === 51 || m.sub_type === 63))
    ) {
      const chRich = rich?.kind === 'channels' ? rich : null;
      const isLive = chRich ? chRich.is_live : m.sub_type === 63;
      const clean =
        chRich && chRich.author && chRich.title
          ? `${chRich.author} · ${chRich.title}`
          : chRich?.title || chRich?.author || m.text || '视频号内容';
      return (
        <SheenCard as="div" className="rm-finder">
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
            <span
              style={{
                display: 'inline-flex',
                alignItems: 'center',
                gap: '6px',
                fontSize: 'var(--fs-micro)',
                padding: '3px 8px',
                borderRadius: '999px',
                background: 'rgba(255, 255, 255, .10)',
              }}
            >
              {isLive ? <span class="rm-live-dot" /> : <Play size={11} aria-hidden="true" />}
              {isLive ? '视频号直播' : '视频号'}
            </span>
            <ArrowUpRight size={14} style={{ opacity: 0.55 }} aria-hidden="true" />
          </div>
          <div style={{ fontSize: 'var(--fs-ui)', fontWeight: 550, lineHeight: 1.45 }}>{clean}</div>
        </SheenCard>
      );
    }

    // 9. Mini-Program (49, 33 | 36)
    if (
      rich?.kind === 'mini_program' ||
      (m.msg_type === 49 && (m.sub_type === 33 || m.sub_type === 36))
    ) {
      const appName = (rich?.kind === 'mini_program' && rich.app_name) || '小程序';
      const desc = (rich?.kind === 'mini_program' && rich.title) || '';
      return (
        <SheenCard as="div" className="rm-miniapp">
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              gap: '7px',
              fontSize: 'var(--fs-meta)',
              color: 'var(--subtle)',
            }}
          >
            <AppWindow size={14} style={{ color: 'var(--jade)' }} aria-hidden="true" />
            <span>{appName}</span>
            <span class="chip" style={{ marginLeft: 'auto' }}>
              小程序
            </span>
          </div>
          <div style={{ fontSize: 'var(--fs-ui)', fontWeight: 550, color: 'var(--ink)' }}>
            {desc || appName}
          </div>
        </SheenCard>
      );
    }

    // 10. Music Card (49, 3)
    if (rich?.kind === 'music' || (m.msg_type === 49 && m.sub_type === 3)) {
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

    // 11. Group Announcement Card (49, 87)
    if (rich?.kind === 'announcement' || (m.msg_type === 49 && m.sub_type === 87)) {
      const clean = (rich?.kind === 'announcement' ? rich.text : m.text) || '';
      return (
        <div class="rm-announce">
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              gap: '6px',
              fontSize: 'var(--fs-micro)',
              fontWeight: 600,
              color: 'var(--jade-ink)',
            }}
          >
            <Megaphone size={13} aria-hidden="true" />
            <span>群公告</span>
          </div>
          <div class="msg-text" style={{ fontSize: 'var(--fs-small)' }}>
            {clean}
          </div>
        </div>
      );
    }

    // 12. WeChat Gift (49, 124)
    if (rich?.kind === 'gift' || (m.msg_type === 49 && m.sub_type === 124)) {
      const clean = (rich?.kind === 'gift' && rich.title) || m.text || '收到一份微信礼物';
      return (
        <SheenCard as="div" className="rm-gift">
          <span class="rm-gift-icon">
            <Package size={18} aria-hidden="true" />
          </span>
          <div style={{ flex: 1, minWidth: 0 }}>
            <div style={{ fontSize: 'var(--fs-micro)', color: 'var(--warn-ink)', fontWeight: 600 }}>
              微信礼物
            </div>
            <div
              style={{
                fontSize: 'var(--fs-ui)',
                fontWeight: 550,
                color: 'var(--ink)',
                marginTop: '2px',
              }}
            >
              {clean}
            </div>
          </div>
        </SheenCard>
      );
    }

    // 13. Article / Subscription Feed Push
    if (
      (m.articles && m.articles.length > 0) ||
      rich?.kind === 'link_card' ||
      (m.msg_type === 49 && [4, 5, 24, 44, 53, 68, 92, 135].includes(m.sub_type))
    ) {
      const arts: WebMessageArticleRef[] = m.articles || [];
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
              {hero.digest && <div class="rm-digest-sub">{hero.digest}</div>}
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
      const cardDigest = single?.digest || linkRich?.desc || '';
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

    // 14. Plain text (with frosted veil when recalled)
    if (m.text) {
      return <div class={`msg-text ${m.recalled ? 'rm-recalled-veil' : ''}`}>{m.text}</div>;
    }
    return null;
  };

  return (
    <>
      {m.reply_preview &&
        (m.reply_preview.msg_id && onJumpToMessage ? (
          <button
            type="button"
            class="rm-quote rm-quote-link press"
            title="跳转到原消息"
            onClick={() => {
              if (m.reply_preview?.msg_id) onJumpToMessage(m.reply_preview.msg_id);
            }}
          >
            <span class="rm-quote-who">{m.reply_preview.sender_name}</span>
            <span class="truncate">{m.reply_preview.text}</span>
            <CornerUpLeft size={12} class="rm-quote-arrow" aria-hidden="true" />
          </button>
        ) : (
          <div class="rm-quote">
            <span class="rm-quote-who">{m.reply_preview.sender_name}</span>
            <span class="truncate">{m.reply_preview.text}</span>
          </div>
        ))}

      {renderPrimary()}

      {/* Attachments: image (+ paired Live Photo video), voice, video, file */}
      {(() => {
        const liveVideo = (m.attachments || []).find(
          (x) => x.role === 'live_video' || x.slot === 'main_live_video'
        );
        return (m.attachments || []).map((a) => {
          if (a.role === 'live_video' || a.slot === 'main_live_video') {
            return null;
          }
          if (
            m.msg_type === 49 &&
            m.sub_type === 19 &&
            fwdItems.length > 0 &&
            a.slot?.startsWith('fwd_')
          ) {
            return null;
          }

          if (a.role === 'image') {
            const sha = a.blob_sha256 || a.thumb_sha256;
            const ocrKey = `${m.id}-${a.slot}`;
            const pairedLiveSha = liveVideo?.blob_sha256 || null;
            return (
              <div key={a.slot} class="msg-img-wrap">
                {sha ? (
                  pairedLiveSha ? (
                    <LivePhotoCard
                      imageSha={sha}
                      liveVideoSha={pairedLiveSha}
                      onOpenLightbox={() =>
                        onOpenLightbox({
                          sha256: a.blob_sha256 || sha,
                          liveVideoSha256: pairedLiveSha,
                          kind: 'image',
                          roomId,
                          messageId: m.id,
                        })
                      }
                    />
                  ) : (
                    <SheenCard
                      className="msg-img-card"
                      onClick={() =>
                        onOpenLightbox({
                          sha256: a.blob_sha256 || sha,
                          kind: 'image',
                          roomId,
                          messageId: m.id,
                        })
                      }
                    >
                      <img src={blobUrl(sha, { thumb: 480 })} alt="图片" loading="lazy" />
                    </SheenCard>
                  )
                ) : (
                  <span class="chip">图片未离线</span>
                )}
                {a.ocr_text && (
                  <div>
                    <button
                      type="button"
                      class="chip kind-ocr press"
                      style={{ border: 0, cursor: 'pointer' }}
                      onClick={() => onToggleOcr(ocrKey)}
                    >
                      <ScanText size={11} aria-hidden="true" />
                      {ocrOpen[ocrKey] ? '收起图片文字' : '图片文字'}
                    </button>
                    {ocrOpen[ocrKey] && <div class="rm-ocr-reveal">{a.ocr_text}</div>}
                  </div>
                )}
              </div>
            );
          }

          if (a.role === 'voice') {
            return <VoicePlayer key={a.slot} attachment={a} />;
          }

          if (a.role === 'video') {
            const playable = isPlayableVideo(a);
            const poster = a.thumb_sha256 || (!playable ? a.blob_sha256 : null);
            const canOpen = playable || Boolean(poster);
            const openSha = playable ? a.blob_sha256 : poster;
            return (
              <SheenCard
                key={a.slot}
                as={canOpen ? 'button' : 'div'}
                className="rm-finder"
                style={{
                  padding: 0,
                  overflow: 'hidden',
                  width: 'min(280px, 100%)',
                  cursor: canOpen ? 'pointer' : 'default',
                }}
                title={
                  playable
                    ? '播放视频'
                    : poster
                      ? '仅封面，原视频未下载（点击查看封面）'
                      : '视频未离线'
                }
                onClick={
                  canOpen && openSha
                    ? () =>
                        onOpenLightbox(
                          playable
                            ? {
                                sha256: openSha,
                                kind: 'video',
                                roomId,
                                messageId: m.id,
                              }
                            : {
                                sha256: openSha,
                                kind: 'image',
                                alt: '视频封面（原视频未下载）',
                                notice: '仅封面 · 原视频未下载',
                                roomId,
                                messageId: m.id,
                              }
                        )
                    : undefined
                }
              >
                <div style={{ position: 'relative', height: '160px', background: '#171716' }}>
                  {poster && (
                    <img
                      src={blobUrl(poster, { thumb: 480 })}
                      alt="视频封面"
                      style={{
                        width: '100%',
                        height: '100%',
                        objectFit: 'cover',
                        display: 'block',
                        opacity: playable ? 0.88 : 0.76,
                      }}
                    />
                  )}
                  {playable ? (
                    <span
                      style={{
                        position: 'absolute',
                        left: '50%',
                        top: '50%',
                        transform: 'translate(-50%, -50%)',
                        width: '44px',
                        height: '44px',
                        borderRadius: '50%',
                        background: 'rgba(255, 255, 255, .24)',
                        backdropFilter: 'blur(12px)',
                        boxShadow: 'inset 0 1px 0 rgba(255,255,255,.55)',
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'center',
                        color: '#fff',
                      }}
                    >
                      <Play size={18} fill="currentColor" aria-hidden="true" />
                    </span>
                  ) : (
                    <span class={`rm-video-badge ${poster ? 'corner' : 'center'}`}>
                      <Film size={12} aria-hidden="true" />
                      <span>{poster ? '仅封面 · 未下载' : '视频未离线'}</span>
                    </span>
                  )}
                  {a.duration_ms != null && a.duration_ms > 0 && (
                    <span
                      class="mono"
                      style={{
                        position: 'absolute',
                        right: '10px',
                        bottom: '8px',
                        fontSize: '11px',
                        padding: '2px 7px',
                        borderRadius: '6px',
                        background: 'rgba(14,14,13,.65)',
                        backdropFilter: 'blur(6px)',
                      }}
                    >
                      {Math.round(a.duration_ms / 1000)}s
                    </span>
                  )}
                </div>
              </SheenCard>
            );
          }

          const fname = a.filename || '文件';
          const ext = fname.includes('.')
            ? (fname.split('.').pop() || 'FILE').slice(0, 4).toUpperCase()
            : 'FILE';
          return (
            <a
              key={a.slot}
              href={a.blob_sha256 ? blobUrl(a.blob_sha256, { raw: true }) : '#'}
              target="_blank"
              rel="noopener noreferrer"
              class="rm-file sheen"
            >
              <span class="rm-file-badge">{ext}</span>
              <div style={{ flex: 1, minWidth: 0 }}>
                <div class="truncate" style={{ color: 'var(--ink)', fontWeight: 550 }}>
                  {fname}
                </div>
                <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)', marginTop: '2px' }}>
                  {a.bytes != null ? fmtBytes(a.bytes) : '离线文件'}
                </div>
                <div class="rm-file-bar" aria-hidden="true">
                  <i />
                </div>
              </div>
            </a>
          );
        });
      })()}
    </>
  );
}
