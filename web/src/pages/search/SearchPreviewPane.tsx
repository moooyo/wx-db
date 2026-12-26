import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { X } from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtDate,
  fmtFullDateTime,
  fmtMonthKey,
  fmtMonthLabel,
  fmtTime,
  navigate,
  parseJsonSafe,
  qs,
} from '../../lib/api';
import { useQuery } from '../../lib/query';
import type {
  ArticleDetailResponse,
  ArticleHit,
  BlobRefItem,
  ContactProfile,
  DirectoryPerson,
  DirectoryRoom,
  LedgerEntry,
  LightboxMedia,
  RoomMemberRow,
  WebMessageRow,
  WebMomentMediaItem,
  WebMomentRow,
  WebSearchHit,
  WebTransferRow,
} from '../../lib/ui-types';
import { Avatar, LoadingState } from '../../components/Motion';

export type PreviewTarget =
  | { kind: 'msg'; id: string; hit: WebSearchHit }
  | { kind: 'img'; id: string; hit: WebSearchHit; sha: string }
  | { kind: 'person'; id: string; person: DirectoryPerson }
  | { kind: 'room'; id: string; room: DirectoryRoom }
  | { kind: 'art'; id: string; art: ArticleHit }
  | { kind: 'mom'; id: string; moment: WebMomentRow }
  | { kind: 'entry'; id: string; entry: LedgerEntry }
  | { kind: 'transfer'; id: string; transfer: WebTransferRow };

export interface SearchPreviewPaneProps {
  target: PreviewTarget | null;
  onClose: () => void;
  onOpenLightbox: (media: LightboxMedia) => void;
}

function extractArticleParagraphs(safeHtml: string | null | undefined): string[] {
  if (!safeHtml) return [];
  try {
    const doc = new DOMParser().parseFromString(safeHtml, 'text/html');
    const paras: string[] = [];
    doc.querySelectorAll('p').forEach((p) => {
      const t = (p.textContent || '').trim();
      if (t && paras.length < 5) paras.push(t);
    });
    return paras;
  } catch {
    return [];
  }
}

export function SearchPreviewPane({
  target,
  onClose,
  onOpenLightbox,
}: SearchPreviewPaneProps) {
  const scrRef = useRef<HTMLDivElement>(null);
  const [ctxRows, setCtxRows] = useState<WebMessageRow[] | null>(null);
  const [ctxLoadingMore, setCtxLoadingMore] = useState(false);
  const [ctxHasOlder, setCtxHasOlder] = useState(true);
  const [ctxHasNewer, setCtxHasNewer] = useState(true);
  const scrolledTargetRef = useRef<string | null>(null);

  const isMsgOrImg = target?.kind === 'msg' || target?.kind === 'img';
  const msgHit = isMsgOrImg ? target.hit : null;
  const imgSha = target?.kind === 'img' ? target.sha : null;

  // Fetch ±20 message context window for msg/img preview
  useEffect(() => {
    if (!msgHit) {
      setCtxRows(null);
      return;
    }
    let alive = true;
    setCtxRows(null);
    setCtxHasOlder(true);
    setCtxHasNewer(true);
    scrolledTargetRef.current = null;
    apiJson<WebMessageRow[]>(`/api/messages/${msgHit.id}/context?before=20&after=20`)
      .then((rows) => {
        if (!alive) return;
        const arr = Array.isArray(rows) ? rows : [];
        setCtxRows(arr);
      })
      .catch(() => {
        if (alive) setCtxRows([]);
      });
    return () => {
      alive = false;
    };
  }, [msgHit?.id]);

  // Center the highlighted message inside the preview scroll container once loaded
  useLayoutEffect(() => {
    const sc = scrRef.current;
    if (!sc || !target) return;
    if (scrolledTargetRef.current === target.id) return;
    if (isMsgOrImg) {
      if (!ctxRows) return;
      const el = sc.querySelector<HTMLElement>('.cx.on');
      scrolledTargetRef.current = target.id;
      if (el) {
        sc.scrollTop = 0;
        sc.scrollTop = el.getBoundingClientRect().top - sc.getBoundingClientRect().top - 96;
      } else {
        sc.scrollTop = 0;
      }
    } else {
      scrolledTargetRef.current = target.id;
      sc.scrollTop = 0;
    }
  }, [target?.id, isMsgOrImg, ctxRows]);

  const loadMoreContext = useCallback(
    async (dir: 'older' | 'newer') => {
      if (!msgHit || !ctxRows || ctxRows.length === 0 || ctxLoadingMore) return;
      if (dir === 'older' && !ctxHasOlder) return;
      if (dir === 'newer' && !ctxHasNewer) return;
      setCtxLoadingMore(true);
      const sc = scrRef.current;
      const prevHeight = sc?.scrollHeight ?? 0;
      const prevTop = sc?.scrollTop ?? 0;
      try {
        const edge = dir === 'older' ? ctxRows[0] : ctxRows[ctxRows.length - 1];
        const params =
          dir === 'older'
            ? { before_ts: edge.sent_ts, before_seq: edge.sort_seq, before_id: edge.id, limit: 20 }
            : { after_ts: edge.sent_ts, after_seq: edge.sort_seq, after_id: edge.id, limit: 20 };
        const more = await apiJson<WebMessageRow[]>(
          `/api/rooms/${encodeURIComponent(msgHit.room_id)}/messages${qs(params)}`
        );
        if (!more.length) {
          if (dir === 'older') setCtxHasOlder(false);
          else setCtxHasNewer(false);
          return;
        }
        setCtxRows((prev) => {
          if (!prev) return prev;
          const seen = new Set(prev.map((r) => r.id));
          const fresh = more.filter((r) => !seen.has(r.id));
          return dir === 'older' ? [...fresh, ...prev] : [...prev, ...fresh];
        });
        if (dir === 'older' && sc) {
          requestAnimationFrame(() => {
            sc.scrollTop = prevTop + (sc.scrollHeight - prevHeight);
          });
        }
      } finally {
        setCtxLoadingMore(false);
      }
    },
    [msgHit, ctxRows, ctxLoadingMore, ctxHasOlder, ctxHasNewer]
  );

  const handleCtxScroll = () => {
    const sc = scrRef.current;
    if (!sc || !isMsgOrImg || ctxLoadingMore) return;
    if (sc.scrollTop < 80 && ctxHasOlder) void loadMoreContext('older');
    else if (sc.scrollHeight - sc.scrollTop - sc.clientHeight < 120 && ctxHasNewer) {
      void loadMoreContext('newer');
    }
  };

  // Additional detail queries for specific target kinds
  const { data: blobRefs } = useQuery<BlobRefItem[]>(
    imgSha ? `/api/blobs/${encodeURIComponent(imgSha)}/refs` : null,
    (signal) => apiJson<BlobRefItem[]>(`/api/blobs/${encodeURIComponent(imgSha!)}/refs`, { signal }),
    { staleTimeMs: 60_000 }
  );

  const { data: personProfile } = useQuery<ContactProfile>(
    target?.kind === 'person'
      ? `/api/contacts/${encodeURIComponent(target.person.handle)}/profile`
      : null,
    (signal) =>
      apiJson<ContactProfile>(
        `/api/contacts/${encodeURIComponent(target!.kind === 'person' ? target!.person.handle : '')}/profile`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const { data: roomMembers } = useQuery<RoomMemberRow[]>(
    target?.kind === 'room' && target.room.kind === 'group'
      ? `/api/rooms/${encodeURIComponent(target.room.room_id)}/members`
      : null,
    (signal) =>
      apiJson<RoomMemberRow[]>(
        `/api/rooms/${encodeURIComponent(target!.kind === 'room' ? target!.room.room_id : '')}/members`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  const { data: artDetail } = useQuery<ArticleDetailResponse>(
    target?.kind === 'art' ? `/api/articles/${target.art.id}` : null,
    (signal) =>
      apiJson<ArticleDetailResponse>(
        `/api/articles/${target!.kind === 'art' ? target!.art.id : 0}`,
        { signal }
      ),
    { staleTimeMs: 60_000 }
  );

  if (!target) {
    return <aside class="sheet side wide keep none" aria-label="预览" />;
  }

  // Header metadata + primary open action
  let headerTitle = '';
  let headerSub = '';
  let openLabel = '打开会话';
  let onOpen = () => {};

  if (target.kind === 'msg' || target.kind === 'img') {
    headerTitle = target.hit.room_title || target.hit.room_id;
    headerSub = fmtFullDateTime(target.hit.sent_ts, { compactThisYear: true });
    openLabel = '打开会话';
    onOpen = () =>
      navigate(`/chat/${encodeURIComponent(target.hit.room_id)}?around=${target.hit.id}`);
  } else if (target.kind === 'person') {
    headerTitle = target.person.display_name;
    headerSub = '联系人';
    openLabel = '打开会话';
    const destRoom =
      target.person.dm_room_id || personProfile?.dm_room_id || personProfile?.shared_rooms?.[0]?.[0];
    onOpen = () => {
      if (destRoom) navigate(`/chat/${encodeURIComponent(destRoom)}`);
      else navigate(`/search${qs({ sender: target.person.handle })}`);
    };
  } else if (target.kind === 'room') {
    headerTitle = target.room.title;
    headerSub =
      target.room.kind === 'group'
        ? roomMembers
          ? `${roomMembers.length} 人`
          : '群聊'
        : target.room.kind === 'biz'
          ? '公众号'
          : '会话';
    openLabel = '打开会话';
    onOpen = () => navigate(`/chat/${encodeURIComponent(target.room.room_id)}`);
  } else if (target.kind === 'art') {
    headerTitle = target.art.title || '未命名文章';
    headerSub = [
      target.art.publisher_name || '',
      target.art.published_ts ? fmtDate(target.art.published_ts) : '',
    ]
      .filter(Boolean)
      .join(' ');
    openLabel = '阅读';
    onOpen = () => navigate(`/articles/${target.art.id}`);
  } else if (target.kind === 'mom') {
    headerTitle = target.moment.author_name || target.moment.author;
    headerSub = fmtFullDateTime(target.moment.posted_ts, { compactThisYear: true });
    openLabel = '打开朋友圈';
    onOpen = () => navigate(`/moments?around=${target.moment.id}`);
  } else if (target.kind === 'entry') {
    headerTitle = target.entry.counterparty || '账单记录';
    headerSub = fmtFullDateTime(target.entry.occurred_at, { compactThisYear: true });
    openLabel = '打开账单';
    const ym = fmtMonthKey(target.entry.occurred_at);
    onOpen = () => navigate(`/ledger${qs({ month: ym, highlight: String(target.entry.id) })}`);
  } else if (target.kind === 'transfer') {
    headerTitle = target.transfer.counterpart_name || target.transfer.room_title || '转账';
    headerSub = fmtFullDateTime(target.transfer.begin_ts, { compactThisYear: true });
    openLabel = target.transfer.room_id ? '打开会话' : '打开账单';
    onOpen = () => {
      if (target.transfer.room_id && target.transfer.message_id) {
        navigate(
          `/chat/${encodeURIComponent(target.transfer.room_id)}?around=${target.transfer.message_id}`
        );
      } else {
        navigate(
          target.transfer.kind === 'red_envelope' ? '/ledger/red-packets' : '/ledger/transfers'
        );
      }
    };
  }

  const otherImageRefs =
    target.kind === 'img' && blobRefs
      ? blobRefs.filter((r) => r.kind === 'message' && r.id !== target.hit.id && r.room_id)
      : [];

  return (
    <aside class="sheet side wide keep" aria-label="预览">
      <div class="row" style={{ padding: '14px 16px 10px 20px', gap: '10px' }}>
        <span class="grow">
          <b
            class="truncate"
            style={{
              display: 'block',
              fontWeight: 600,
              fontSize: '15.5px',
              color: 'var(--ink)',
              lineHeight: 1.35,
            }}
          >
            {headerTitle}
          </b>
          <span class="mono micro truncate" style={{ display: 'block' }}>
            {headerSub}
          </span>
        </span>
        <button type="button" class="btn btn-primary" onClick={onOpen}>
          {openLabel}
        </button>
        <button
          type="button"
          class="icon-btn xbtn"
          aria-label="关闭预览"
          onClick={onClose}
        >
          <X size={18} aria-hidden="true" />
        </button>
      </div>

      <div
        ref={scrRef}
        class="scr"
        style={{ padding: '4px 16px 24px' }}
        onScroll={handleCtxScroll}
      >
        {/* Message / Image Context Thread */}
        {isMsgOrImg && (
          <>
            {otherImageRefs.length > 0 && (
              <div style={{ marginBottom: '14px' }}>
                <h3 style={{ marginTop: '4px' }}>这张图还出现在</h3>
                {otherImageRefs.slice(0, 6).map((rf) => (
                  <button
                    key={`${rf.kind}-${rf.id}`}
                    type="button"
                    class="pr"
                    onClick={() =>
                      rf.room_id && navigate(`/chat/${encodeURIComponent(rf.room_id)}?around=${rf.id}`)
                    }
                  >
                    <Avatar id={rf.room_id || rf.id} name={rf.room_title || rf.sender_name} size={28} />
                    <span class="grow truncate">{rf.room_title || rf.sender_name}</span>
                    <span class="mono micro">{fmtDate(rf.ts)}</span>
                  </button>
                ))}
              </div>
            )}

            {ctxRows === null ? (
              <LoadingState text="载入上下文…" />
            ) : (
              ctxRows.map((m, idx) => {
                const prev = ctxRows[idx - 1];
                const showDay =
                  fmtDate(m.sent_ts) !== fmtDate(target.hit.sent_ts) &&
                  (!prev || fmtDate(prev.sent_ts) !== fmtDate(m.sent_ts));
                const isTarget = m.id === target.hit.id;
                const imgAtts = (m.attachments || []).filter(
                  (a) => a.role === 'image' && (a.blob_sha256 || a.thumb_sha256)
                );
                const firstOcr = isTarget ? imgAtts.find((a) => a.ocr_text)?.ocr_text : null;

                return (
                  <div key={m.id}>
                    {showDay && <p class="sys">{fmtDate(m.sent_ts)}</p>}
                    <div class={`cx ${m.outgoing ? 'me' : ''} ${isTarget ? 'on' : ''}`}>
                      {!m.outgoing && (
                        <Avatar
                          id={m.sender}
                          name={m.sender_name || m.sender}
                          sha256={m.sender_avatar}
                          size={28}
                        />
                      )}
                      <div class="cxb">
                        <p class="micro">
                          {m.outgoing ? '' : `${m.sender_name || m.sender} `}
                          {fmtTime(m.sent_ts)}
                        </p>
                        {imgAtts.length > 0 ? (
                          <>
                            <div class={`cxp ${imgAtts.length > 1 ? 'm' : ''}`}>
                              {imgAtts.map((a) => {
                                const sha = a.blob_sha256 || a.thumb_sha256!;
                                return (
                                  <img
                                    key={a.slot}
                                    src={blobUrl(a.thumb_sha256 || sha, { thumb: 480 })}
                                    alt=""
                                    style={{
                                      width: imgAtts.length > 1 ? '78px' : '220px',
                                      aspectRatio:
                                        imgAtts.length > 1
                                          ? '1'
                                          : a.width && a.height
                                            ? String(a.width / a.height)
                                            : '1.33',
                                      cursor: 'zoom-in',
                                    }}
                                    onClick={(e) =>
                                      onOpenLightbox({
                                        sha256: sha,
                                        kind: 'image',
                                        roomId: m.room_id,
                                        messageId: m.id,
                                        senderName: m.sender_name,
                                        senderAvatar: m.sender_avatar,
                                        sentTs: m.sent_ts,
                                        originRect: e.currentTarget.getBoundingClientRect(),
                                      })
                                    }
                                  />
                                );
                              })}
                            </div>
                            {firstOcr && <p class="octx">{firstOcr}</p>}
                          </>
                        ) : (
                          <p class="bub">{m.text || '[非文本消息]'}</p>
                        )}
                      </div>
                    </div>
                  </div>
                );
              })
            )}
          </>
        )}

        {/* Person Profile Preview */}
        {target.kind === 'person' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {personProfile?.nickname && (
              <>
                <dt>昵称</dt>
                <dd>{personProfile.nickname}</dd>
              </>
            )}
            {(personProfile?.alias_id || target.person.handle) && (
              <>
                <dt>微信号</dt>
                <dd>{personProfile?.alias_id || target.person.handle}</dd>
              </>
            )}
            {personProfile?.region && (
              <>
                <dt>地区</dt>
                <dd>{personProfile.region}</dd>
              </>
            )}
            {personProfile?.signature && (
              <>
                <dt>签名</dt>
                <dd>{personProfile.signature}</dd>
              </>
            )}
            {personProfile?.labels_json &&
              parseJsonSafe<string[]>(personProfile.labels_json, []).length > 0 && (
                <>
                  <dt>标签</dt>
                  <dd>{parseJsonSafe<string[]>(personProfile.labels_json, []).join('、')}</dd>
                </>
              )}
            {personProfile?.shared_rooms && personProfile.shared_rooms.length > 0 && (
              <>
                <dt>共同群聊</dt>
                <dd>{personProfile.shared_rooms.map(([, title]) => title).join('、')}</dd>
              </>
            )}
          </dl>
        )}

        {/* Room / Group Preview */}
        {target.kind === 'room' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {roomMembers && roomMembers.find((m) => m.is_owner) && (
              <>
                <dt>群主</dt>
                <dd>{roomMembers.find((m) => m.is_owner)?.display_name}</dd>
              </>
            )}
            {roomMembers && roomMembers.length > 0 && (
              <>
                <dt>成员</dt>
                <dd>
                  {roomMembers
                    .slice(0, 18)
                    .map((m) => m.display_name)
                    .join('、')}
                  {roomMembers.length > 18 ? ` 等 ${roomMembers.length} 人` : ''}
                </dd>
              </>
            )}
          </dl>
        )}

        {/* Article Preview */}
        {target.kind === 'art' && (
          <>
            {target.art.cover_sha256 && (
              <img
                src={blobUrl(target.art.cover_sha256, { thumb: 800 })}
                alt=""
                style={{
                  width: 'calc(100% - 8px)',
                  aspectRatio: '16 / 9',
                  maxHeight: '200px',
                  objectFit: 'cover',
                  borderRadius: '8px',
                  margin: '0 4px 14px',
                }}
              />
            )}
            <div style={{ padding: '0 4px', fontSize: '14.5px', lineHeight: 1.8, color: 'var(--ink-2)' }}>
              {extractArticleParagraphs(artDetail?.safe_html).length > 0 ? (
                extractArticleParagraphs(artDetail?.safe_html).map((p, i) => (
                  <p key={i} style={{ marginBottom: '10px' }}>
                    {p}
                  </p>
                ))
              ) : target.art.snippets?.length ? (
                target.art.snippets.map((sn, i) => (
                  <p key={i} style={{ marginBottom: '10px' }}>
                    {sn.text}
                  </p>
                ))
              ) : (
                <p class="meta">点击「阅读」查看全文</p>
              )}
            </div>
          </>
        )}

        {/* Moment Preview */}
        {target.kind === 'mom' && (() => {
          const media = parseJsonSafe<WebMomentMediaItem[]>(target.moment.media_json, []);
          const firstSha = media[0]?.blob_sha256 || media[0]?.thumb_sha256 || null;
          return (
            <>
              {firstSha && (
                <img
                  src={blobUrl(firstSha, { thumb: 800 })}
                  alt=""
                  style={{
                    width: 'calc(100% - 8px)',
                    maxHeight: '340px',
                    objectFit: 'cover',
                    borderRadius: '8px',
                    margin: '0 4px 14px',
                    cursor: 'zoom-in',
                  }}
                  onClick={(e) =>
                    onOpenLightbox({
                      sha256: media[0]?.blob_sha256 || firstSha,
                      kind: 'image',
                      senderName: target.moment.author_name,
                      senderAvatar: target.moment.author_avatar,
                      sentTs: target.moment.posted_ts,
                      originRect: e.currentTarget.getBoundingClientRect(),
                    })
                  }
                />
              )}
              <div style={{ padding: '0 4px', fontSize: '14.5px', lineHeight: 1.75, color: 'var(--ink-2)' }}>
                {target.moment.text && <p style={{ marginBottom: '10px', whiteSpace: 'pre-wrap' }}>{target.moment.text}</p>}
                {(target.moment.comments_resolved || []).map((c, i) => (
                  <p key={i} style={{ marginBottom: '6px', fontSize: '13.5px', color: 'var(--subtle)' }}>
                    <b style={{ color: 'var(--name)', fontWeight: 500 }}>{c.name}</b>
                    {c.reply_to_name ? ` 回复 ${c.reply_to_name}` : ''}：{c.content}
                  </p>
                ))}
              </div>
            </>
          );
        })()}

        {/* Ledger Entry Preview */}
        {target.kind === 'entry' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            <dt>金额</dt>
            <dd class="mono">{target.entry.amount_formatted}</dd>
            {target.entry.category && (
              <>
                <dt>分类</dt>
                <dd>{target.entry.category}</dd>
              </>
            )}
            <dt>类型</dt>
            <dd>
              {target.entry.tx_kind === 'expense'
                ? '支出'
                : target.entry.tx_kind === 'income'
                  ? '收入'
                  : target.entry.tx_kind === 'refund'
                    ? '退款'
                    : target.entry.tx_kind}
            </dd>
            <dt>来源</dt>
            <dd>{target.entry.source === 'statement' ? '账单文件' : '微信记录'}</dd>
            <dt>月份</dt>
            <dd>{fmtMonthLabel(fmtMonthKey(target.entry.occurred_at))}</dd>
          </dl>
        )}

        {/* Transfer / Red Packet Preview */}
        {target.kind === 'transfer' && (
          <dl class="kv" style={{ padding: '6px 4px' }}>
            {target.transfer.amount && (
              <>
                <dt>金额</dt>
                <dd class="mono">{target.transfer.amount}</dd>
              </>
            )}
            {target.transfer.memo && (
              <>
                <dt>备注</dt>
                <dd>{target.transfer.memo}</dd>
              </>
            )}
            {target.transfer.status_text && (
              <>
                <dt>状态</dt>
                <dd>{target.transfer.status_text}</dd>
              </>
            )}
            {target.transfer.room_title && (
              <>
                <dt>会话</dt>
                <dd>{target.transfer.room_title}</dd>
              </>
            )}
          </dl>
        )}
      </div>
    </aside>
  );
}
