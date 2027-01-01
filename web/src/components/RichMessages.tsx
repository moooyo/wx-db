import { useMemo } from 'react';
import type { At } from '../glass/ui';
import { parseJsonSafe } from '../lib/api';
import type {
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../lib/ui-types';
import { ArticleLinkCard, MusicCard } from './rich/ArticleLinkCards';
import { RedPacketCard, TransferCard } from './rich/FinanceCards';
import {
  GoneMediaCard,
  MessageAttachments,
  StickerCard,
  UnsavedFileCard,
} from './rich/MediaAttachments';
import {
  ChannelsCard,
  ContactCard,
  ForwardedRecordCard,
  GiftCard,
  GroupNoticeCard,
  LocationCard,
  MiniProgramCard,
  QuoteReplyCard,
  SolitaireCard,
  VoipCallPill,
  findCardCoverAttachment,
  parseSolitaireText,
} from './rich/SocialCards';

export {
  ArticleLinkCard,
  ChannelsCard,
  ContactCard,
  ForwardedRecordCard,
  GiftCard,
  GroupNoticeCard,
  LocationCard,
  MessageAttachments,
  MiniProgramCard,
  MusicCard,
  QuoteReplyCard,
  RedPacketCard,
  SolitaireCard,
  StickerCard,
  TransferCard,
  VoipCallPill,
  parseSolitaireText,
};

export const MEDIA_PLACEHOLDERS = new Set([
  '[图片]',
  '[视频]',
  '[语音]',
  '[文件]',
  '[动画表情]',
  '[表情]',
  '[实况照片]',
]);

export interface RichMessageBodyProps {
  message: WebMessageRow;
  roomId: string;
  roomKind?: string;
  isOcrOpen: boolean;
  onToggleOcr: (key: string) => void;
  onOpenViewer: (media: LightboxMedia) => void;
  onOpenForward: (
    title: string,
    items: ForwardItem[],
    anchor: At,
    attachments: AttachmentRow[],
    messageId: number
  ) => void;
  onOpenProfile?: (
    handle: string,
    anchor: At,
    fallbackName?: string,
    knownMember?: boolean
  ) => void;
  onJumpToMessage?: (msgId: number) => void;
}

/**
 * Dispatcher covering all WeChat message variants from `wx-protocol::RichPayload`.
 */
export function RichMessageBody({
  message: m,
  roomId,
  roomKind,
  isOcrOpen,
  onToggleOcr,
  onOpenViewer,
  onOpenForward,
  onOpenProfile,
  onJumpToMessage,
}: RichMessageBodyProps) {
  const rich = m.rich || null;
  const fwdItems = useMemo<ForwardItem[]>(() => {
    const fwd = parseJsonSafe<ForwardItem[] | { items?: ForwardItem[] } | null>(
      m.forwarded_json,
      null
    );
    return Array.isArray(fwd) ? fwd : fwd?.items || [];
  }, [m.forwarded_json]);

  const hasRenderableAttachment = (m.attachments || []).some(
    (a) => a.role !== 'live_video' && a.slot !== 'main_live_video'
  );

  const isChannels =
    !m.sticker_sha256 &&
    fwdItems.length === 0 &&
    (rich?.kind === 'channels' || (m.msg_type === 49 && (m.sub_type === 51 || m.sub_type === 63)));
  const isMiniProgram =
    !m.sticker_sha256 &&
    fwdItems.length === 0 &&
    !isChannels &&
    (rich?.kind === 'mini_program' ||
      (m.msg_type === 49 && (m.sub_type === 33 || m.sub_type === 36)));

  const consumedCoverAtt =
    isChannels || isMiniProgram ? findCardCoverAttachment(m.attachments) : null;
  const consumedCoverSha = consumedCoverAtt
    ? consumedCoverAtt.thumb_sha256 || consumedCoverAtt.blob_sha256 || null
    : null;

  const renderPrimary = () => {
    if (m.sticker_sha256) {
      const stickerAlt = (rich?.kind === 'sticker' && rich.caption) || m.text || '表情';
      return <StickerCard sha256={m.sticker_sha256} alt={stickerAlt} />;
    }
    if (fwdItems.length > 0) {
      return <ForwardedRecordCard message={m} items={fwdItems} onOpenForward={onOpenForward} />;
    }
    if (rich?.kind === 'transfer' || (m.msg_type === 49 && m.sub_type === 2000)) {
      return <TransferCard message={m} />;
    }
    if (
      rich?.kind === 'red_packet' ||
      (m.msg_type === 49 && (m.sub_type === 2001 || m.sub_type === 2003))
    ) {
      return <RedPacketCard message={m} />;
    }
    if (
      rich?.kind === 'location' ||
      m.msg_type === 48 ||
      (m.msg_type === 49 && m.sub_type === 17)
    ) {
      return <LocationCard message={m} />;
    }
    if (
      rich?.kind === 'contact_card' ||
      m.msg_type === 42 ||
      m.msg_type === 66 ||
      m.msg_type === 67
    ) {
      return <ContactCard message={m} onOpenProfile={onOpenProfile} />;
    }
    if (rich?.kind === 'voip_call' || m.msg_type === 50) {
      return <VoipCallPill message={m} />;
    }
    if (isChannels) {
      return <ChannelsCard message={m} coverSha={consumedCoverSha} />;
    }
    if (isMiniProgram) {
      return <MiniProgramCard message={m} coverSha={consumedCoverSha} />;
    }
    if (rich?.kind === 'music' || (m.msg_type === 49 && m.sub_type === 3)) {
      return <MusicCard message={m} />;
    }
    if (rich?.kind === 'announcement' || (m.msg_type === 49 && m.sub_type === 87)) {
      return <GroupNoticeCard message={m} />;
    }
    if (rich?.kind === 'gift' || (m.msg_type === 49 && m.sub_type === 124)) {
      return <GiftCard message={m} />;
    }
    if (
      (m.articles && m.articles.length > 0) ||
      rich?.kind === 'link_card' ||
      (m.msg_type === 49 && [4, 5, 24, 44, 53, 68, 92, 135].includes(m.sub_type))
    ) {
      return <ArticleLinkCard message={m} roomKind={roomKind} />;
    }

    if (m.msg_type === 3 && !hasRenderableAttachment) {
      return <GoneMediaCard label="图片未保存" />;
    }
    if (m.msg_type === 43 && !hasRenderableAttachment) {
      return <GoneMediaCard label="视频未保存" />;
    }
    if (m.msg_type === 49 && m.sub_type === 6) {
      if (hasRenderableAttachment) return null;
      const fname = (m.text || '').trim().replace(/^\[文件\]\s*/, '') || '文件';
      return <UnsavedFileCard filename={fname} />;
    }

    const trimmed = (m.text || '').trim();
    if (trimmed && !(hasRenderableAttachment && MEDIA_PLACEHOLDERS.has(trimmed))) {
      const solitaire = parseSolitaireText(trimmed);
      if (solitaire) {
        return <SolitaireCard title={solitaire.title} rows={solitaire.rows} />;
      }
      return <div className="msg-bubble">{m.text}</div>;
    }
    return null;
  };

  return (
    <>
      {m.recalled && <span className="chip">已撤回</span>}
      {m.reply_preview && (
        <QuoteReplyCard reply={m.reply_preview} onJumpToMessage={onJumpToMessage} />
      )}
      {renderPrimary()}
      <MessageAttachments
        message={m}
        roomId={roomId}
        hasForwardItems={fwdItems.length > 0}
        consumedSlot={consumedCoverAtt?.slot ?? null}
        isOcrOpen={isOcrOpen}
        onToggleOcr={onToggleOcr}
        onOpenViewer={onOpenViewer}
      />
    </>
  );
}
