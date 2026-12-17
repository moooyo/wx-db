// Shared TypeScript/JSDoc API contracts mirroring Rust `src/web/` JSON payloads.

export interface AttachmentRow {
  slot: string;
  role: string;
  quality: string;
  blob_sha256: string | null;
  thumb_sha256: string | null;
  bytes: number | null;
  mime: string | null;
  filename: string | null;
  duration_ms: number | null;
  width: number | null;
  height: number | null;
}

export interface MessageMeta {
  link_title?: string;
  link_desc?: string;
  link_url?: string;
  link_thumb_url?: string;
  link_kind?: string;
  payment_kind?: string;
  payment_amount?: string;
  payment_note?: string;
  payment_status?: string;
  red_envelope_wish?: string;
}

export interface WebMessage {
  id: number;
  msg_key: string;
  room_id: string;
  sender: string;
  sender_name: string;
  sender_avatar: string | null;
  server_id: number | null;
  msg_type: number;
  sub_type: number;
  sent_ts: number;
  sort_seq: number;
  outgoing: boolean;
  recalled: boolean;
  text: string;
  note: string | null;
  tags: string[];
  attachments: AttachmentRow[];
  meta?: MessageMeta | null;
}

export interface RoomSummary {
  room_id: string;
  title: string;
  kind: string;
  avatar_sha256: string | null;
  message_count: number;
  last_ts: number;
  pinned_ts: number | null;
  last_preview?: string;
  last_message?: { preview?: string } | null;
}

export interface SearchCounts {
  messages: number;
  contacts: number;
  images: number;
  files: number;
  moments: number;
  articles: number;
  ledger: number;
}

export interface MessageSearchResponse {
  total: number;
  hits: Array<{
    id: number;
    msg_key: string;
    room_id: string;
    sender: string;
    sender_name: string;
    sender_avatar: string | null;
    room_title: string;
    room_avatar: string | null;
    sent_ts: number;
    recalled: boolean;
    snippets: Array<{ kind: string; text: string; spans: [number, number][] }>;
    attachment?: AttachmentRow | null;
    forward_title?: string | null;
  }>;
  facets: Record<string, Record<string, number>>;
  facet_titles: Record<string, string>;
  next_cursor: string | null;
}

export interface SearchOverviewResponse {
  counts: SearchCounts;
  messages: MessageSearchResponse;
  directory: { people: any[]; rooms: any[] };
  images: MessageSearchResponse;
  files: MessageSearchResponse;
  moments: { total: number; hits: any[]; next_cursor: string | null };
  articles: { total: number; hits: any[]; next_cursor: string | null };
  ledger: { transfers: any[]; entries: any[] };
}

export interface MaintenanceJobState {
  running: boolean;
  last_run_ms: number | null;
  last_error: string | null;
}

export interface MaintenanceStatusResponse {
  jobs: Record<string, MaintenanceJobState>;
}
