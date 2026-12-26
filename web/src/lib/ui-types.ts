export * from './types';

import type {
  ArticleSearchResponse,
  AttachmentRow,
  BlobRefItem,
  MessageSearchResponse,
  MomentRow,
  RoomSummary,
  SavedSearchRow,
  WebMessageRow,
  WebSearchHit,
} from './types';

// ---- Routing & Global UI State ----

export type LedgerSubroute = 'entries' | 'transfers' | 'red-packets' | 'check';

export type AppRoute =
  | { page: 'login' }
  | { page: 'chat'; roomId: string | null }
  | { page: 'search' }
  | { page: 'moments' }
  | { page: 'articles'; articleId: string | null }
  | { page: 'ledger'; subroute: LedgerSubroute }
  | { page: 'archive' };

export type ToastTone = 'default' | 'success' | 'error';

export interface ToastItem {
  id: number;
  message: string;
  tone: ToastTone;
}

export type ShowToastFn = (msg: string, tone?: ToastTone) => void;

export interface AnchorRect {
  top: number;
  left: number;
  right: number;
  bottom: number;
  width: number;
  height: number;
}

export interface LightboxMedia {
  sha256: string;
  thumbSha256?: string | null;
  liveVideoSha256?: string | null;
  kind: 'image' | 'video';
  roomId?: string | null;
  messageId?: number | null;
  senderName?: string | null;
  senderAvatar?: string | null;
  sentTs?: number | null;
  width?: number | null;
  height?: number | null;
  durationMs?: number | null;
  coverOnly?: boolean;
  alt?: string;
  notice?: string;
  filename?: string;
  originRect?: AnchorRect | null;
  getThumbRect?: (item: LightboxMedia) => AnchorRect | null;
  items?: LightboxMedia[];
  index?: number;
}

export interface DateRangeValue {
  after: number | null;
  before: number | null;
}

export interface SenderFilterState {
  handle: string;
  name: string;
}

export interface MediaSenderFilterValue {
  mode: 'all' | 'self' | 'other' | 'handle';
  handle: string | null;
  name: string | null;
  avatar: string | null;
}

export interface ForwardItem {
  sender?: string;
  time?: string;
  text?: string;
  title?: string;
  desc?: string;
  url?: string;
  datatype?: string;
  dataid?: string;
  items?: ForwardItem[];
}

export interface ForwardPopoverState {
  title: string;
  items: ForwardItem[];
  attachments: AttachmentRow[];
  messageId: number;
  rect: AnchorRect;
}

export interface ProfilePopoverState {
  handle: string;
  rect: AnchorRect;
}

export interface MessageDetailPopoverState {
  message: WebMessageRow;
  rect: AnchorRect;
}

export interface VoiceTranscriptSegment {
  start_ms?: number;
  end_ms?: number;
  text: string;
}

// ---- Web API Enriched DTOs (supplementing generated `types.d.ts`) ----

export interface RoomsPageResponse {
  items: RoomSummary[];
  total?: number;
  next_cursor: string | null;
}

export interface RoomPinResponse {
  pinned_ts: number | null;
}

export interface DirectoryMatchInfo {
  field?: string;
  text?: string;
  room_title?: string;
}

export interface DirectoryPerson {
  handle: string;
  display_name: string;
  avatar_sha256: string | null;
  dm_room_id?: string | null;
  matched?: DirectoryMatchInfo | null;
}

export interface DirectoryRoom {
  room_id: string;
  title: string;
  kind: string;
  avatar_sha256: string | null;
  matched?: DirectoryMatchInfo | null;
}

export interface DirectoryResponse {
  people: DirectoryPerson[];
  rooms: DirectoryRoom[];
}

export type SearchModeValue = 'smart' | 'exact';

export interface WebSearchResponse extends Omit<MessageSearchResponse, 'hits'> {
  hits: WebSearchHit[];
  facet_titles?: Record<string, string>;
  mode?: SearchModeValue;
}

export interface SearchCountsResponse {
  messages?: number;
  contacts?: number;
  images?: number;
  files?: number;
  moments?: number;
  articles?: number;
  ledger?: number;
  [key: string]: number | undefined;
}

export interface RecentSearchFilters {
  room?: string;
  sender?: string;
  month?: string;
  kind?: string;
  tag?: string;
  has_image?: boolean;
}

export interface RecentSearchEntry {
  q: string;
  filters?: RecentSearchFilters;
  ts?: number;
}

export interface SavedSearchFilters {
  room?: string | null;
  sender?: string | null;
  kind?: string | null;
  tag?: string | null;
  after?: number | null;
  before?: number | null;
  has_image?: boolean | null;
  exclude?: string[];
}

export interface WebSavedSearchRow extends SavedSearchRow {
  filters?: SavedSearchFilters;
  new_count?: number;
}

export interface WebMomentMediaItem {
  kind?: string;
  blob_sha256?: string | null;
  thumb_sha256?: string | null;
}

export interface WebMomentComment {
  name: string;
  reply_to_name?: string | null;
  content: string;
}

export interface WebMomentRow extends MomentRow {
  like_names?: string[];
  comments_resolved?: WebMomentComment[];
  semantic?: boolean;
}

export interface MomentSearchResponse {
  total: number;
  hits: WebMomentRow[];
  month_facets?: Record<string, number>;
  next_cursor: string | null;
  mode?: SearchModeValue;
  fallback?: boolean;
}

export interface ArticleRefItem {
  room_id: string;
  room_title: string;
  room_avatar?: string | null;
  message_id: number;
  sender_name: string;
  sent_ts: number;
}

export interface ArticleDetailResponse {
  id: number;
  canonical_key: string;
  canonical_url: string | null;
  publisher_id: string;
  publisher_name: string | null;
  title: string | null;
  author: string | null;
  published_ts: number | null;
  capture_state: string;
  failure_reason?: string | null;
  safe_html: string | null;
  missing_images?: number | null;
  note: string | null;
  tags_json: string | null;
  refs?: ArticleRefItem[];
}

export interface ArticleImportResponse {
  article_id: number;
  canonical_key: string;
  capture_state: string;
  container_sha256: string;
  images_bound: number;
  images_missing: number;
}

export interface LedgerAmount {
  minor?: number;
  scale?: number;
  currency?: string;
}

export interface LedgerEntry {
  id: string | number;
  occurred_at: number;
  counterparty: string | null;
  category: string | null;
  tx_kind: string;
  direction?: 'inflow' | 'outflow' | 'neutral' | string;
  source: string;
  amount_formatted: string;
  amount?: LedgerAmount;
}

export interface LedgerEntriesResponse {
  total?: number;
  items: LedgerEntry[];
  month_facets?: Record<string, number>;
  next_cursor: string | null;
}

export interface LedgerMonthTotals {
  expense_minor: number;
  income_minor: number;
  refund_minor: number;
  count: number;
}

export interface LedgerSummaryCounts {
  entries: number;
  transfers: number;
  red_packets: number;
  issues: number;
}

export interface LedgerSummaryResponse {
  currency?: string;
  month?: string | null;
  months?: string[];
  currencies?: string[];
  scale?: number;
  expense_minor?: number;
  income_minor?: number;
  refund_minor?: number;
  net_expense_minor?: number;
  matched_count?: number;
  by_month?: Record<string, LedgerMonthTotals>;
  counts?: LedgerSummaryCounts;
  balance_verified?: boolean;
}

export interface LedgerIssueEntryRef {
  entry_id: string;
  occurred_at?: number | null;
  month?: string | null;
  counterparty?: string | null;
  amount_formatted?: string;
  currency?: string;
}

export interface LedgerIssueItem {
  id?: string;
  kind?: string;
  message?: string;
  entry_ref?: LedgerIssueEntryRef;
}

export interface LedgerPendingRefund {
  refund_settlement_id?: string;
  reason?: string;
  entry_ref?: LedgerIssueEntryRef;
}

export interface LedgerMatchCandidate {
  id?: string;
  kind?: string;
  reason?: string;
  entry_ref?: LedgerIssueEntryRef;
}

export interface LedgerIssuesResponse {
  issues?: LedgerIssueItem[];
  pending_refunds?: LedgerPendingRefund[];
  match_candidates?: LedgerMatchCandidate[];
  parse_issues?: Array<{ raw_time?: string | null; raw_amount?: string | null; issue?: unknown }>;
}

export interface StatementControlReport {
  file_id: string;
  declared_total_rows: number | null;
  observed_total_rows: number;
  unparseable_rows: number;
  matches_control_totals: boolean;
  discrepancies: string[];
}

export interface LedgerStatementRow {
  id: string | number;
  blob_sha256: string;
  source?: string | null;
  period_start?: number | null;
  period_end?: number | null;
  filename: string | null;
  imported_ms: number;
  note?: string | null;
  control: StatementControlReport | null;
}

export interface TransferCurrencySummary {
  in_count?: number;
  out_count?: number;
  in_sum_cents: number;
  out_sum_cents: number;
  settled_in_sum_cents?: number;
  settled_out_sum_cents?: number;
}

export interface TransferMonthSummary {
  in_count: number;
  out_count: number;
  total_count: number;
  in_sum_cents: number;
  out_sum_cents: number;
  settled_sum_cents: number;
}

export interface TransferSummary {
  in_count: number;
  out_count: number;
  in_sum_cents: number;
  out_sum_cents: number;
  settled_in_sum_cents?: number;
  settled_out_sum_cents?: number;
  unsettled_count?: number;
  expired_count?: number;
  by_currency?: Record<string, TransferCurrencySummary>;
  by_month?: Record<string, TransferMonthSummary>;
}

export interface WebTransferRow {
  transfer_id: string;
  kind: string;
  direction: string;
  room_id: string | null;
  room_title: string | null;
  message_id: number | null;
  begin_ts: number;
  status_code?: number | null;
  payer_name: string | null;
  receiver_name: string | null;
  payer_is_self: boolean;
  receiver_is_self: boolean;
  counterpart_name: string | null;
  memo: string | null;
  status_text: string | null;
  amount: string | null;
  amount_cents?: number | null;
  currency?: string;
  is_group_split?: boolean;
  is_mine?: boolean;
}

export interface TransfersResponse {
  items: WebTransferRow[];
  total?: number;
  next_cursor: string | null;
  summary?: TransferSummary;
}

export interface SearchLedgerBundle {
  transfers: WebTransferRow[];
  entries: LedgerEntry[];
  month_facets?: Record<string, number>;
}

export interface SearchOverviewResponse {
  mode?: SearchModeValue;
  counts: SearchCountsResponse | null;
  messages: WebSearchResponse | null;
  directory: DirectoryResponse;
  images: WebSearchResponse | null;
  files: WebSearchResponse | null;
  moments: MomentSearchResponse | null;
  articles: ArticleSearchResponse | null;
  ledger: SearchLedgerBundle;
}

export interface ContextDrawerState {
  hit: WebSearchHit;
  rows: WebMessageRow[] | null;
}

export interface SameImageDrawerState {
  sha256: string;
  refs: BlobRefItem[] | null;
}

export interface ArchiveIndexStatus {
  state: 'ready' | 'dirty' | 'missing' | string;
  dirty_count?: number;
}

export interface ArchiveEnrichStatus {
  configured?: boolean;
  ocr_done?: number;
  ocr_total?: number;
  voice_done?: number;
  voice_total?: number;
  ffmpeg_available?: boolean;
  silk_decoder_available?: boolean;
}

export interface ArchiveStatusResponse {
  account: string;
  self_wxid?: string | null;
  archive_uid: string;
  messages: number;
  contacts: number;
  blobs_present: number;
  blobs_missing?: number;
  blobs_purged?: number;
  corrupt_blobs?: number;
  moments: number;
  articles_total: number;
  articles_pending?: number;
  emoticons?: number;
  friend_requests?: number;
  solitaires?: number;
  search_p50_ms?: number | null;
  last_ingest_ms?: number | null;
  last_message_ts?: number | null;
  last_verify_ms?: number | null;
  last_backup_ms?: number | null;
  index_dirty?: number;
  index?: ArchiveIndexStatus;
  enrich?: ArchiveEnrichStatus;
}

export interface EmoticonPackageRow {
  package_id: string;
  name: string | null;
  item_count: number;
}

export interface EmoticonRow {
  id?: number;
  md5: string;
  blob_sha256: string | null;
  caption: string | null;
}

export interface FriendRequestRow {
  id: number;
  username: string;
  display_name: string | null;
  remark: string | null;
  avatar_sha256: string | null;
  content: string | null;
  scene: number | null;
  is_sender: boolean;
  ts: number;
}

export interface SolitaireRow {
  sid: string;
  room_id?: string | null;
  title: string | null;
  room_title: string | null;
  header: string | null;
  content: string;
  footer: string | null;
  active_ts: number;
}

export interface AuthStatusResponse {
  authenticated: boolean;
  auth_enabled?: boolean;
}
