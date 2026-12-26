import { Gift, MapPin, Megaphone, Phone, Radio } from 'lucide-preact';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  ReplyPreview,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar } from '../Motion';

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
        class="rm-quote rm-quote-link"
        title="跳转到原消息"
        onClick={() => {
          if (reply.msg_id) onJumpToMessage(reply.msg_id);
        }}
      >
        <b class="rm-quote-who">{reply.sender_name}</b>
        <span class="truncate">{reply.text}</span>
      </button>
    );
  }
  return (
    <div class="rm-quote">
      <b class="rm-quote-who">{reply.sender_name}</b>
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
      <button
        type="button"
        class="rm-stack-front"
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
        <span class="row">
          <b class="grow truncate" style={{ fontWeight: 600, color: 'var(--ink)' }}>
            {title}
          </b>
          <span class="chip mono">{items.length} 条</span>
        </span>
        {items.slice(0, 3).map((fi, i) => (
          <span key={i} class="meta truncate" style={{ display: 'block' }}>
            {fi.sender ? `${fi.sender}：` : ''}
            {fmtPreview(fi)}
          </span>
        ))}
      </button>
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
        <svg class="rm-map-svg" viewBox="0 0 270 112" preserveAspectRatio="xMidYMid slice" aria-hidden="true">
          <rect width="270" height="112" fill="#ECEEE6" />
          <path d="M-8 18 L78 -4 L112 52 L16 86 Z" fill="#D5E7CE" />
          <path d="M188 54 L278 24 L278 118 L174 118 Z" fill="#D5E7CE" />
          <path d="M0 92 Q 74 74 134 94 T 274 72" fill="none" stroke="#B6D7F2" stroke-width="11" stroke-linecap="round" />
          <rect x="114" y="14" width="38" height="22" rx="3" fill="#E1E2DC" />
          <rect x="160" y="10" width="46" height="26" rx="3" fill="#E1E2DC" />
          <rect x="34" y="54" width="34" height="18" rx="3" fill="#E1E2DC" />
          <path d="M-6 46 L276 34" fill="none" stroke="#FFFFFF" stroke-width="6" />
          <path d="M98 -6 L142 118" fill="none" stroke="#FFFFFF" stroke-width="5.5" />
          <path d="M196 -6 L168 118" fill="none" stroke="#FFFFFF" stroke-width="4" />
          <path d="M-6 78 L276 16" fill="none" stroke="#F4CF87" stroke-width="5" />
        </svg>
        <span class={`rm-map-pin ${isLive ? 'live' : ''}`}>
          {isLive ? <Radio size={15} aria-hidden="true" /> : <MapPin size={15} aria-hidden="true" />}
        </span>
      </div>
      <div class="rm-map-info">
        <b class="truncate" style={{ fontWeight: 600, color: 'var(--ink)' }}>
          {poi}
        </b>
        {addr && <span class="meta truncate">{addr}</span>}
      </div>
    </div>
  );
}

export function ContactCard({
  message: m,
  onOpenProfile,
}: {
  message: WebMessageRow;
  onOpenProfile?: (handle: string, rect: AnchorRect) => void;
}) {
  const rich = m.rich || null;
  const isWecom = m.msg_type === 66 || m.msg_type === 67;
  const cleanName = (rich?.kind === 'contact_card' && rich.nickname) || m.text || '联系人';
  const username = rich?.kind === 'contact_card' ? rich.username : null;

  const inner = (
    <>
      <span class="rm-contact-top">
        <Avatar id={username || cleanName} name={cleanName} size={40} />
        <b class="truncate" style={{ fontWeight: 600, color: 'var(--ink)', flex: 1 }}>
          {cleanName}
        </b>
      </span>
      <span class="rm-contact-foot">{isWecom ? '企业微信名片' : '个人名片'}</span>
    </>
  );

  if (username && onOpenProfile) {
    return (
      <button
        type="button"
        class="rm-contact"
        onClick={(e) => onOpenProfile(username, e.currentTarget.getBoundingClientRect())}
      >
        {inner}
      </button>
    );
  }
  return <div class="rm-contact" style={{ cursor: 'default' }}>{inner}</div>;
}

export function VoipCallPill({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const label = (rich?.kind === 'voip_call' && rich.text) || m.text || '语音/视频通话';
  return (
    <div class="rm-call-pill">
      <span class="rm-call-icon">
        <Phone size={15} aria-hidden="true" />
      </span>
      <span>{label}</span>
    </div>
  );
}

export function ChannelsCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const chRich = rich?.kind === 'channels' ? rich : null;
  const isLive = chRich ? chRich.is_live : m.sub_type === 63;
  const author = chRich?.author || '';
  const title = chRich?.title || m.text || '视频号内容';
  return (
    <div class="rm-miniapp" style={{ cursor: 'default' }}>
      {author && <span class="micro">{author}</span>}
      <b class="t2" style={{ fontWeight: 600, color: 'var(--ink)', lineHeight: 1.45 }}>
        {title}
      </b>
      <span class="micro">{isLive ? '视频号直播' : '视频号'}</span>
    </div>
  );
}

export function MiniProgramCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const appName = (rich?.kind === 'mini_program' && rich.app_name) || '小程序';
  const desc = (rich?.kind === 'mini_program' && rich.title) || '';
  return (
    <div class="rm-miniapp" style={{ cursor: 'default' }}>
      <span class="micro">{appName}</span>
      <b class="t2" style={{ fontWeight: 600, color: 'var(--ink)', lineHeight: 1.45 }}>
        {desc || appName}
      </b>
      <span class="micro">小程序</span>
    </div>
  );
}

export function GroupNoticeCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const clean = (rich?.kind === 'announcement' ? rich.text : m.text) || '';
  return (
    <div class="rm-announce">
      <span class="row" style={{ gap: '6px', fontSize: '12.5px', color: 'var(--subtle)' }}>
        <Megaphone size={14} aria-hidden="true" />
        群公告
      </span>
      <p style={{ fontSize: '15px', lineHeight: 1.65, color: 'var(--ink)', whiteSpace: 'pre-wrap' }}>
        {clean}
      </p>
    </div>
  );
}

export function GiftCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const clean = (rich?.kind === 'gift' && rich.title) || m.text || '微信礼物';
  return (
    <div class="rm-transfer rm-transfer-other">
      <span class="rm-transfer-top">
        <span class="rm-transfer-orb">
          <Gift size={17} aria-hidden="true" />
        </span>
        <span class="grow">
          <b class="mny g">{clean}</b>
          <span class="meta truncate" style={{ display: 'block' }}>
            微信礼物
          </span>
        </span>
      </span>
      <span class="rm-transfer-flow">
        <span>{m.outgoing ? '送出' : '收到'}</span>
        <span class="chip">已收下</span>
      </span>
    </div>
  );
}
