/**
 * Slim rich message dispatcher covering every WeChat message variant
 * supported by `wx-protocol::RichPayload`.
 */
import { useMemo } from 'preact/hooks';
import { parseJsonSafe } from '../lib/api';
import type {
  AnchorRect,
  AttachmentRow,
  ForwardItem,
  LightboxMedia,
  WebMessageRow,
} from '../lib/ui-types';
import { ArticleLinkCard, MusicCard } from './rich/ArticleLinkCards';
import { RedPacketCard, TransferCard } from './rich/FinanceCards';
import { LivePhotoCard, MessageAttachments, StickerCard } from './rich/MediaAttachments';
import {
  ChannelsCard,
  ContactCard,
  ForwardedRecordCard,
  GiftCard,
  GroupNoticeCard,
  LocationCard,
  MiniProgramCard,
  QuoteReplyCard,
  VoipCallPill,
} from './rich/SocialCards';

export {
  ArticleLinkCard,
  ChannelsCard,
  ContactCard,
  ForwardedRecordCard,
  GiftCard,
  GroupNoticeCard,
  LivePhotoCard,
  LocationCard,
  MessageAttachments,
  MiniProgramCard,
  MusicCard,
  QuoteReplyCard,
  RedPacketCard,
  StickerCard,
  TransferCard,
  VoipCallPill,
};

export interface RichMessageBodyProps {
  message: WebMessageRow;
  roomId: string;
  isOcrOpen: boolean;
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
  message: m,
  roomId,
  isOcrOpen,
  onToggleOcr,
  onOpenLightbox,
  onOpenForward,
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

  const renderPrimary = () => {
    // 1. Sticker / Emoticon (47, _) | (49, 8)
    if (m.sticker_sha256) {
      const stickerAlt = (rich?.kind === 'sticker' && rich.caption) || m.text || '表情';
      return <StickerCard sha256={m.sticker_sha256} alt={stickerAlt} />;
    }

    // 2. Merged Forward -> 3-Card Liquid Glass Stack (49, 19)
    if (fwdItems.length > 0) {
      return <ForwardedRecordCard message={m} items={fwdItems} onOpenForward={onOpenForward} />;
    }

    // 3. Transfer -> Apple Cash / Wire Transfer Flow Card (49, 2000)
    if (rich?.kind === 'transfer' || (m.msg_type === 49 && m.sub_type === 2000)) {
      return <TransferCard message={m} />;
    }

    // 4. Red Packet & Group Split Bill (49, 2001/2003)
    if (
      rich?.kind === 'red_packet' ||
      (m.msg_type === 49 && (m.sub_type === 2001 || m.sub_type === 2003))
    ) {
      return <RedPacketCard message={m} />;
    }

    // 5. Location (48, 0) & Live Location Share (49, 17)
    if (
      rich?.kind === 'location' ||
      m.msg_type === 48 ||
      (m.msg_type === 49 && m.sub_type === 17)
    ) {
      return <LocationCard message={m} />;
    }

    // 6. Personal Contact Card (42, 0) & WeCom / Kefu Contact Card (66|67, 0)
    if (
      rich?.kind === 'contact_card' ||
      m.msg_type === 42 ||
      m.msg_type === 66 ||
      m.msg_type === 67
    ) {
      return <ContactCard message={m} />;
    }

    // 7. VoIP Call (50, 0)
    if (rich?.kind === 'voip_call' || m.msg_type === 50) {
      return <VoipCallPill message={m} />;
    }

    // 8. Channels Video (49, 51) & Channels Live (49, 63)
    if (
      rich?.kind === 'channels' ||
      (m.msg_type === 49 && (m.sub_type === 51 || m.sub_type === 63))
    ) {
      return <ChannelsCard message={m} />;
    }

    // 9. Mini-Program (49, 33 | 36)
    if (
      rich?.kind === 'mini_program' ||
      (m.msg_type === 49 && (m.sub_type === 33 || m.sub_type === 36))
    ) {
      return <MiniProgramCard message={m} />;
    }

    // 10. Music Card (49, 3)
    if (rich?.kind === 'music' || (m.msg_type === 49 && m.sub_type === 3)) {
      return <MusicCard message={m} />;
    }

    // 11. Group Announcement Card (49, 87)
    if (rich?.kind === 'announcement' || (m.msg_type === 49 && m.sub_type === 87)) {
      return <GroupNoticeCard message={m} />;
    }

    // 12. WeChat Gift (49, 124)
    if (rich?.kind === 'gift' || (m.msg_type === 49 && m.sub_type === 124)) {
      return <GiftCard message={m} />;
    }

    // 13. Article / Subscription Feed Push
    if (
      (m.articles && m.articles.length > 0) ||
      rich?.kind === 'link_card' ||
      (m.msg_type === 49 && [4, 5, 24, 44, 53, 68, 92, 135].includes(m.sub_type))
    ) {
      return <ArticleLinkCard message={m} />;
    }

    // 14. Plain text (with frosted veil when recalled)
    if (m.text) {
      return (
        <div class={`msg-text msg-bubble ${m.recalled ? 'rm-recalled-veil' : ''}`}>{m.text}</div>
      );
    }
    return null;
  };

  return (
    <>
      {m.reply_preview && (
        <QuoteReplyCard reply={m.reply_preview} onJumpToMessage={onJumpToMessage} />
      )}
      {renderPrimary()}
      <MessageAttachments
        message={m}
        roomId={roomId}
        hasForwardItems={fwdItems.length > 0}
        isOcrOpen={isOcrOpen}
        onToggleOcr={onToggleOcr}
        onOpenLightbox={onOpenLightbox}
      />
    </>
  );
}
