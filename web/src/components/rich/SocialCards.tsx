import {
  AppWindow,
  ArrowUpRight,
  Building2,
  CornerUpLeft,
  Layers,
  MapPin,
  Megaphone,
  Package,
  Phone,
  Play,
  Radio,
  UserSquare2,
} from 'lucide-preact';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  ReplyPreview,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar, SheenCard } from '../Motion';

export function QuoteReplyCard({
  reply,
  onJumpToMessage,
}: {
  reply: ReplyPreview;
  onJumpToMessage?: (msgId: number) => void;
}) {
  if (reply.msg_id && onJumpToMessage) {
    return (
      <button
        type="button"
        class="rm-quote rm-quote-link press"
        title="跳转到原消息"
        onClick={() => {
          if (reply.msg_id) onJumpToMessage(reply.msg_id);
        }}
      >
        <span class="rm-quote-who">{reply.sender_name}</span>
        <span class="truncate">{reply.text}</span>
        <CornerUpLeft size={12} class="rm-quote-arrow" aria-hidden="true" />
      </button>
    );
  }
  return (
    <div class="rm-quote">
      <span class="rm-quote-who">{reply.sender_name}</span>
      <span class="truncate">{reply.text}</span>
    </div>
  );
}

export function ForwardedRecordCard({
  message: m,
  items,
  onOpenForward,
}: {
  message: WebMessageRow;
  items: ForwardItem[];
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    rect: AnchorRect,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
}) {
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
            items,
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
          <span class="chip mono">{items.length} 条</span>
        </div>
        {items.slice(0, 2).map((fi, i) => (
          <div key={i} class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
            {fi.sender ? `${fi.sender}：` : ''}
            {fmtPreview(fi)}
          </div>
        ))}
      </SheenCard>
    </div>
  );
}

export function LocationCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function ContactCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function VoipCallPill({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function ChannelsCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function MiniProgramCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function GroupNoticeCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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

export function GiftCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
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
