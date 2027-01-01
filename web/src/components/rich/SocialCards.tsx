import type { At } from '../../glass/ui';
import { blobUrl } from '../../lib/api';
import type {
  AttachmentRow,
  ForwardItem,
  ReplyPreview,
  WebMessageRow,
} from '../../lib/ui-types';
import { Avatar } from '../Common';

export interface ParsedSolitaire {
  title: string;
  rows: string[];
}

export function parseSolitaireText(raw: string | null | undefined): ParsedSolitaire | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!/^#接龙(?:\r?\n|\s)/.test(trimmed)) return null;
  const lines = trimmed.split(/\r?\n/);
  const firstRest = lines[0].replace(/^#接龙\s*/, '').trim();
  const headerLines: string[] = firstRest ? [firstRest] : [];
  const rows: string[] = [];
  let inRows = false;
  for (let i = 1; i < lines.length; i++) {
    const line = lines[i].trim();
    if (!line) continue;
    const match = /^\d+[.、．]\s*(.+)$/.exec(line);
    if (match) {
      inRows = true;
      rows.push(match[1].trim());
    } else if (!inRows) {
      headerLines.push(line);
    }
  }
  if (rows.length === 0) return null;
  return {
    title: headerLines[0] || '群接龙',
    rows,
  };
}

export function findCardCoverAttachment(
  attachments: AttachmentRow[] | undefined
): AttachmentRow | null {
  if (!attachments || attachments.length === 0) return null;
  return (
    attachments.find(
      (a) =>
        (a.role === 'image' || a.role === 'thumb' || a.slot === 'thumb') &&
        Boolean(a.blob_sha256 || a.thumb_sha256)
    ) || null
  );
}

export function SolitaireCard({ title, rows }: { title: string; rows: string[] }) {
  return (
    <div className="rm rm-sol">
      <span className="row">
        <b className="grow">{title}</b>
        <span className="chip">{rows.length} 人</span>
      </span>
      <ol>
        {rows.map((item, i) => (
          <li key={i} className="row">
            <span className="mono micro">{i + 1}</span>
            <span className="grow">{item}</span>
          </li>
        ))}
      </ol>
    </div>
  );
}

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
        className="rm-quote"
        title="跳转到原消息"
        onClick={() => {
          if (reply.msg_id) onJumpToMessage(reply.msg_id);
        }}
      >
        <b>{reply.sender_name}</b>
        <span className="truncate">{reply.text}</span>
      </button>
    );
  }
  return (
    <div className="rm-quote" style={{ cursor: 'default' }}>
      <b>{reply.sender_name}</b>
      <span className="truncate">{reply.text}</span>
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
    anchor: At,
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
    <button
      type="button"
      className="rm rm-stack"
      onClick={(e) => {
        const r = e.currentTarget.getBoundingClientRect();
        onOpenForward(
          title,
          items,
          { x: r.left, y: r.top, w: r.width, h: r.height },
          m.attachments || [],
          m.id
        );
      }}
    >
      <span className="row">
        <b className="grow truncate">{title}</b>
        <span className="chip mono">{items.length} 条</span>
      </span>
      {items.slice(0, 3).map((fi, i) => (
        <span key={i} className="meta truncate">
          {fi.sender ? `${fi.sender}：` : ''}
          {fmtPreview(fi)}
        </span>
      ))}
    </button>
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
    <div className="rm rm-map">
      <div className="rm-map-canvas">
        <svg viewBox="0 0 270 112" preserveAspectRatio="xMidYMid slice" aria-hidden="true">
          <rect width="270" height="112" fill="#ECEEE6" />
          <path d="M-8 18 L78 -4 L112 52 L16 86 Z" fill="#D5E7CE" />
          <path d="M188 54 L278 24 L278 118 L174 118 Z" fill="#D5E7CE" />
          <path
            d="M0 92 Q 74 74 134 94 T 274 72"
            fill="none"
            stroke="#B6D7F2"
            strokeWidth="11"
            strokeLinecap="round"
          />
          <rect x="114" y="14" width="38" height="22" rx="3" fill="#E1E2DC" />
          <rect x="160" y="10" width="46" height="26" rx="3" fill="#E1E2DC" />
          <rect x="34" y="54" width="34" height="18" rx="3" fill="#E1E2DC" />
          <path d="M-6 46 L276 34" fill="none" stroke="#FFFFFF" strokeWidth="6" />
          <path d="M98 -6 L142 118" fill="none" stroke="#FFFFFF" strokeWidth="5.5" />
          <path d="M196 -6 L168 118" fill="none" stroke="#FFFFFF" strokeWidth="4" />
          <path d="M-6 78 L276 16" fill="none" stroke="#F4CF87" strokeWidth="5" />
        </svg>
        <span className={`rm-map-pin${isLive ? ' live' : ''}`}>
          <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M12 21s-6.500-5.800-6.500-11a6.500 6.500 0 0 1 13 0c0 5.200-6.500 11-6.500 11ZM12 12a2.200 2.200 0 1 0 0-4.400 2.200 2.200 0 0 0 0 4.400Z" />
          </svg>
        </span>
      </div>
      <div className="rm-map-info">
        <b className="truncate">{poi}</b>
        {addr && <span className="meta truncate">{addr}</span>}
      </div>
    </div>
  );
}

export function ContactCard({
  message: m,
  onOpenProfile,
}: {
  message: WebMessageRow;
  onOpenProfile?: (handle: string, anchor: At, fallbackName?: string, knownMember?: boolean) => void;
}) {
  const rich = m.rich || null;
  const isWecom = m.msg_type === 66 || m.msg_type === 67;
  const cleanName = (rich?.kind === 'contact_card' && rich.nickname) || m.text || '联系人';
  const alias =
    rich?.kind === 'contact_card' &&
    rich.alias &&
    rich.alias.trim() &&
    rich.alias.trim() !== cleanName
      ? rich.alias.trim()
      : null;
  const username = rich?.kind === 'contact_card' ? rich.username : null;

  const inner = (
    <>
      <span className="row">
        <Avatar id={username || cleanName} name={cleanName} size={44} />
        <span className="grow">
          <b className="truncate">{cleanName}</b>
          {alias && <span className="meta truncate">{alias}</span>}
        </span>
      </span>
      <span className="rm-foot">{isWecom ? '企业微信名片' : '个人名片'}</span>
    </>
  );

  if (username && onOpenProfile) {
    return (
      <button
        type="button"
        className="rm rm-contact"
        onClick={(e) => {
          const r = e.currentTarget.getBoundingClientRect();
          onOpenProfile(
            username,
            { x: r.left, y: r.top, w: r.width, h: r.height },
            cleanName,
            false
          );
        }}
      >
        {inner}
      </button>
    );
  }
  return <div className="rm rm-contact">{inner}</div>;
}

export function VoipCallPill({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const isVideo = rich?.kind === 'voip_call' && rich.media_type === 'video';
  const label = (rich?.kind === 'voip_call' && rich.text) || m.text || '语音/视频通话';
  return (
    <div className="rm rm-call-pill">
      <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
        {isVideo ? (
          <path d="M4 7.5A1.5 1.5 0 0 1 5.5 6h9A1.5 1.5 0 0 1 16 7.5v9a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 4 16.5ZM16 10.5l4-2.5v8l-4-2.5" />
        ) : (
          <path d="M6.5 4h3l1.5 4-2 1.500a11 11 0 0 0 5.500 5.500l1.500-2 4 1.500v3a2 2 0 0 1-2 2A15.500 15.500 0 0 1 4.500 6a2 2 0 0 1 2-2Z" />
        )}
      </svg>
      <span>{label}</span>
    </div>
  );
}

export function ChannelsCard({
  message: m,
  coverSha,
}: {
  message: WebMessageRow;
  coverSha?: string | null;
}) {
  const rich = m.rich || null;
  const chRich = rich?.kind === 'channels' ? rich : null;
  const isLive = chRich ? chRich.is_live : m.sub_type === 63;
  const author = chRich?.author || '';
  const title = chRich?.title || m.text || '视频号内容';
  const fallbackCover = findCardCoverAttachment(m.attachments);
  const resolvedCover =
    coverSha !== undefined
      ? coverSha
      : fallbackCover?.thumb_sha256 || fallbackCover?.blob_sha256 || null;
  return (
    <div className="rm rm-miniapp">
      {author && <span className="micro">{author}</span>}
      <b className="t2">{title}</b>
      {resolvedCover && (
        <img src={blobUrl(resolvedCover, { thumb: 480 })} alt="" loading="lazy" />
      )}
      <span className="micro">{isLive ? '视频号直播' : '视频号'}</span>
    </div>
  );
}

export function MiniProgramCard({
  message: m,
  coverSha,
}: {
  message: WebMessageRow;
  coverSha?: string | null;
}) {
  const rich = m.rich || null;
  const appName = (rich?.kind === 'mini_program' && rich.app_name?.trim()) || '';
  const desc = (rich?.kind === 'mini_program' && rich.title?.trim()) || '';
  const fallbackCover = findCardCoverAttachment(m.attachments);
  const resolvedCover =
    coverSha !== undefined
      ? coverSha
      : fallbackCover?.thumb_sha256 || fallbackCover?.blob_sha256 || null;
  return (
    <div className="rm rm-miniapp">
      {appName && <span className="micro">{appName}</span>}
      <b className="t2">{desc || appName || '小程序'}</b>
      {resolvedCover && (
        <img src={blobUrl(resolvedCover, { thumb: 480 })} alt="" loading="lazy" />
      )}
      <span className="micro">小程序</span>
    </div>
  );
}

export function GroupNoticeCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const clean = (rich?.kind === 'announcement' ? rich.text : m.text) || '';
  return (
    <div className="rm rm-announce">
      <span className="chip">
        <svg className="i s" viewBox="0 0 24 24" aria-hidden="true">
          <path d="M4 10v4h3l7 4V6L7 10ZM18 9.5a4 4 0 0 1 0 5" />
        </svg>
        群公告
      </span>
      <p style={{ whiteSpace: 'pre-wrap' }}>{clean}</p>
    </div>
  );
}

export function GiftCard({ message: m }: { message: WebMessageRow }) {
  const rich = m.rich || null;
  const clean = (rich?.kind === 'gift' && rich.title) || m.text || '微信礼物';
  return (
    <button type="button" className="rm rm-transfer" disabled>
      <span className="row">
        <span className="rm-transfer-orb">
          <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
            <path d="M4 9h16v4H4ZM5.5 13v7h13v-7M12 9v11M12 9c-2 0-4.5-.8-4.5-2.7C7.5 4 10.5 4 12 9c1.5-5 4.5-5 4.5-2.7C16.500 8.200 14 9 12 9Z" />
          </svg>
        </span>
        <span className="grow">
          <b className="mny g">{clean}</b>
        </span>
      </span>
      <span className="rm-foot">
        <span>微信礼物</span>
        <span className="chip">{m.outgoing ? '已送出' : '已收到'}</span>
      </span>
    </button>
  );
}
