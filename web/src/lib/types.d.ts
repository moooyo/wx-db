// AUTO-GENERATED from Rust Web API DTOs via `ts-rs`.
// Do not hand-edit. Regenerate with:
//   UPDATE_TS_BINDINGS=1 cargo test -p wx-server --features ts --lib export_ts_types

export type RichPayload = { "kind": "transfer", amount?: string | null, memo?: string | null, pay_subtype?: string | null, transfer_id?: string | null, payer?: string | null, receiver?: string | null, } | { "kind": "red_packet", wish?: string | null, is_group_split: boolean, } | { "kind": "location", poi?: string | null, label?: string | null, lat?: string | null, lng?: string | null, } | { "kind": "contact_card", nickname: string, alias?: string | null, username?: string | null, } | { "kind": "voip_call", 
/**
 * `"video"` or `"voice"`.
 */
media_type: string, text: string, } | { "kind": "channels", author?: string | null, title?: string | null, is_live: boolean, } | { "kind": "mini_program", app_name?: string | null, title?: string | null, } | { "kind": "music", title: string, artist?: string | null, url?: string | null, } | { "kind": "announcement", text: string, } | { "kind": "gift", title: string, } | { "kind": "link_card", title: string, desc?: string | null, url?: string | null, source?: string | null, is_service_notice: boolean, } | { "kind": "sticker", md5?: string | null, caption?: string | null, } | { "kind": "system", text: string, };

export type AttachmentRow = { slot: string, role: string, quality: string, blob_sha256: string | null, thumb_sha256: string | null, filename: string | null, duration_ms: number | null, width: number | null, height: number | null, blob_status: string | null, mime: string | null, bytes: number | null, enrich_model: string | null, ocr_text: string | null, transcript_text: string | null, transcript_segments_json: string | null, };

export type ReplyPreview = { msg_id: number | null, sender_name: string, text: string, };

export type MessageArticleRef = { article_id: number, item_index: number, title: string, author: string | null, publisher_name: string | null, canonical_url: string, capture_state: string, cover_sha256: string | null, };

export type MessageRow = { id: number, msg_key: string, room_id: string, sender: string, server_id: number | null, msg_type: number, sub_type: number, sent_ts: number, sort_seq: number, outgoing: boolean, recalled: boolean, text: string, reply_to_key: string | null, forwarded_json: string | null, note: string | null, tags_json: string | null, attachments: Array<AttachmentRow>, };

export type WebMessageTransferInfo = { payer_name: string | null, receiver_name: string | null, payer_is_self: boolean, receiver_is_self: boolean, direction: string, status_text: string, pay_subtype: string | null, };

export type WebMessageRow = { sender_name: string, sender_avatar: string | null, transfer_status: string | null, transfer_info: WebMessageTransferInfo | null, sticker_sha256: string | null, reply_preview: ReplyPreview | null, articles: Array<MessageArticleRef>, link_url: string | null, link_source: string | null, rich: RichPayload | null, id: number, msg_key: string, room_id: string, sender: string, server_id: number | null, msg_type: number, sub_type: number, sent_ts: number, sort_seq: number, outgoing: boolean, recalled: boolean, text: string, reply_to_key: string | null, forwarded_json: string | null, note: string | null, tags_json: string | null, attachments: Array<AttachmentRow>, };

export type RoomLastMessage = { sender_name: string, preview: string, msg_type: number, sent_ts: number, };

export type RoomMatchInfo = { field: string, text: string, };

export type RoomSummary = { room_id: string, title: string, kind: string, avatar_sha256: string | null, announcement: string | null, announcement_editor: string | null, announcement_ts: number | null, owner: string | null, signature: string | null, region: string | null, labels_json: string | null, pinned_ts: number | null, is_hidden: boolean, draft: string | null, member_count: number, message_count: number, first_ts: number | null, last_ts: number, last_preview: string | null, last_message: RoomLastMessage | null, match: RoomMatchInfo | null, };

export type RoomMediaItem = { message_id: number, sent_ts: number, sender: string, outgoing: boolean, sender_name: string, sender_avatar: string | null, blob_sha256: string | null, thumb_sha256: string | null, live_video_sha256: string | null, filename: string | null, size_bytes: number | null, duration_ms: number | null, width: number | null, height: number | null, link_title: string | null, link_url: string | null, link_source: string | null, article_id: number | null, capture_state: string | null, quality: string | null, mime: string | null, blob_status: string | null, };

export type RoomMediaSender = { handle: string, display_name: string, room_nickname: string | null, avatar_sha256: string | null, is_self: boolean, count: number, };

export type RoomMediaSendersPage = { total: number, senders: Array<RoomMediaSender>, };

export type RoomMediaPage = { total: number | null, items: Array<RoomMediaItem>, next_cursor: string | null, };

export type RoomCalendarResponse = { years: Array<number>, months: { [key in string]: number }, days: { [key in string]: number }, };

export type MomentAuthorStat = { handle: string, display_name: string, avatar_sha256: string | null, count: number, is_self: boolean, };

export type MomentStatsResponse = { years: Array<number>, months: { [key in string]: number }, authors: Array<MomentAuthorStat>, };

export type RoomMemberRow = { member_id: string, display_name: string, room_nickname: string | null, avatar_sha256: string | null, is_owner: boolean, };

export type ContactProfile = { handle: string, kind: string, alias_id: string | null, nickname: string | null, remark: string | null, avatar_sha256: string | null, signature: string | null, region: string | null, labels_json: string | null, extra_json: string | null, dm_room_id: string | null, first_ts: number | null, last_ts: number | null, shared_rooms: Array<[string, string]>, };

export type BlobRefItem = { kind: string, id: number, room_id: string | null, room_title: string | null, sender_name: string, ts: number, role: string, };

export type TagCountRow = { tag: string, count: number, };

export type SavedSearchRow = { id: number, name: string, q: string, filters_json: string, last_seen_ts: number, created_ms: number, updated_ms: number, };

export type MomentNotificationRow = { id: number, local_id: number, feed_id: string | null, notif_type: number | null, ts: number, from_user: string | null, from_nick: string | null, to_user: string | null, to_nick: string | null, content: string | null, from_avatar: string | null, moment_id: number | null, moment_text: string | null, moment_thumb_sha256: string | null, };

export type MomentNotificationPage = { total: number, items: Array<MomentNotificationRow>, next_cursor: string | null, };

export type MomentRow = { id: number, tid: string, author: string, author_name: string, author_avatar: string | null, posted_ts: number, text: string, location: string | null, link_title: string | null, link_url: string | null, media_json: string | null, likes_json: string | null, comments_json: string | null, note: string | null, tags_json: string | null, article_id: number | null, cover_sha256: string | null, };

export type SolitaireRow = { sid: string, room_id: string | null, room_title: string | null, title: string | null, header: string | null, footer: string | null, content: string, active_ts: number | null, message_id: number | null, };

export type Snippet = { kind: string, text: string, spans: Array<[number, number]>, offset_ms: number | null, };

export type SearchHitAttachment = { blob_sha256: string | null, thumb_sha256: string | null, filename: string | null, size_bytes: number | null, mime: string | null, width: number | null, height: number | null, blob_ref_count: number | null, };

export type MessageHit = { id: number, msg_key: string, room_id: string, sender: string, sent_ts: number, recalled: boolean, snippets: Array<Snippet>, attachment: SearchHitAttachment | null, forward_title: string | null, semantic: boolean, };

export type WebSearchHit = { sender_name: string, sender_avatar: string | null, room_title: string, room_avatar: string | null, id: number, msg_key: string, room_id: string, sender: string, sent_ts: number, recalled: boolean, snippets: Array<Snippet>, attachment: SearchHitAttachment | null, forward_title: string | null, semantic: boolean, };

export type StructuredFacets = { room: { [key in string]: number }, sender: { [key in string]: number }, kind: { [key in string]: number }, month: { [key in string]: number }, day: { [key in string]: number }, };

export type MessageSearchResponse = { total: number, facets: StructuredFacets, hits: Array<MessageHit>, next_cursor: string | null, fallback: boolean, };

export type ArticleHit = { id: number, canonical_key: string, publisher_id: string, publisher_name: string | null, title: string | null, published_ts: number | null, capture_state: string, cover_sha256: string | null, failure_reason: string | null, snippets: Array<Snippet>, semantic: boolean, };

export type ArticleSearchResponse = { total: number, hits: Array<ArticleHit>, next_cursor: string | null, state_counts: { [key in string]: number }, month_facets?: { [key in string]: number }, fallback: boolean, };

export type MaintenanceErrorCode = "service_unreachable" | "source_blocked" | "rate_limited" | "busy" | "cancelled" | "io_error" | "internal";

export type MaintenanceJobProgress = { done: number, total: number, };

export type MaintenanceJobState = { running: boolean, last_run_ms: number | null, last_error: string | null, last_error_code: MaintenanceErrorCode | null, run_count: number, progress: MaintenanceJobProgress | null, };

export type WebMessage = WebMessageRow;

export type MaintenanceStatusResponse = { jobs: Record<string, MaintenanceJobState> };
