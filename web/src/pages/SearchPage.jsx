import { useEffect, useRef, useState } from 'preact/hooks';
import {
  Search,
  X,
  Star,
  Clock,
  FileText,
  Image as ImageIcon,
  Layers,
  ArrowRight,
  AlertTriangle,
  ExternalLink,
} from 'lucide-preact';
import {
  apiBlobRefsBatch,
  apiJson,
  blobUrl,
  cachedApiJson,
  fmtBytes,
  fmtFullDateTime,
  fmtOffset,
  fmtShortDate,
  loadRecentSearches,
  monthToUnixRange,
  navigate,
  parseQueryInput,
  pushRecentSearch,
  qs,
  removeRecentSearch,
} from '../lib/api';
import {
  Avatar,
  EmptyState,
  HighlightText,
  InfiniteScrollFooter,
  KindChip,
  LoadingState,
  SegmentedControl,
  SheenCard,
} from '../components/Motion';
import { Drawer } from '../components/Overlays';
import { DateRangePillPicker } from '../components/DateRangePicker';
import { GlassLoupeBars } from '../components/Controls';

const SCOPES = [
  { value: 'all', label: '全部' },
  { value: 'messages', label: '消息' },
  { value: 'contacts', label: '联系人' },
  { value: 'images', label: '图片' },
  { value: 'files', label: '文件' },
  { value: 'moments', label: '朋友圈' },
  { value: 'articles', label: '文章' },
  { value: 'ledger', label: '账单' },
];

const KINDS = [
  { value: '', label: '全部类型' },
  { value: 'body', label: '正文' },
  { value: 'ocr', label: '图片文字' },
  { value: 'voice', label: '语音转写' },
  { value: 'forward', label: '合并转发' },
  { value: 'file', label: '文件名' },
];

export function SearchPage({ params, onOpenLightbox, showToast }) {
  const urlQ = params.get('q') || '';
  const urlRoom = params.get('room') || '';
  const urlSender = params.get('sender') || '';
  const urlMonth = params.get('month') || '';
  const urlAfter = params.get('after') ? Number(params.get('after')) : null;
  const urlBefore = params.get('before') ? Number(params.get('before')) : null;
  const urlKind = params.get('kind') || '';
  const urlHasImage = params.get('has_image') === '1';
  const urlScope = params.get('scope') || 'all';
  const urlRel = params.get('relevance') === '1';

  const [inputVal, setInputVal] = useState(urlQ);
  const [isComposing, setIsComposing] = useState(false);
  const [focused, setFocused] = useState(false);
  const [counts, setCounts] = useState(null);
  const [msgRes, setMsgRes] = useState(null);
  const [dirRes, setDirRes] = useState({ people: [], rooms: [] });
  const [imgRes, setImgRes] = useState(null);
  const [fileRes, setFileRes] = useState(null);
  const [momRes, setMomRes] = useState(null);
  const [artRes, setArtRes] = useState(null);
  const [ledRes, setLedRes] = useState(null);
  const [loading, setLoading] = useState(false);
  const [loadingMoreScope, setLoadingMoreScope] = useState(null);
  const [moreErrorScope, setMoreErrorScope] = useState(null);
  const [indexUnavailable, setIndexUnavailable] = useState(false);

  const [recent, setRecent] = useState(loadRecentSearches);
  const [saved, setSaved] = useState([]);
  const [histYear, setHistYear] = useState(() => String(new Date().getFullYear()));
  const [ctxDrawer, setCtxDrawer] = useState(null); // { hit, rows }
  const [sameImgDrawer, setSameImgDrawer] = useState(null); // { sha256, refs }
  const [blobRefCounts, setBlobRefCounts] = useState({});

  const inputRef = useRef(null);
  const searchReqSeqRef = useRef(0);
  const loadingMoreRef = useRef(false);
  const loadMoreAbortRef = useRef(null);
  const blobRefCountsRef = useRef({});

  useEffect(() => {
    setInputVal(urlQ);
  }, [urlQ]);

  const loadSaved = () => {
    apiJson('/api/saved-searches')
      .then((d) => setSaved(d || []))
      .catch(() => {});
  };
  useEffect(loadSaved, []);

  // Global keyboard shortcuts: Cmd/Ctrl+K or / to focus, Esc to dismiss suggest panel
  useEffect(() => {
    const onKey = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        inputRef.current?.focus();
      } else if (
        e.key === '/' &&
        document.activeElement?.tagName !== 'INPUT' &&
        document.activeElement?.tagName !== 'TEXTAREA'
      ) {
        e.preventDefault();
        inputRef.current?.focus();
      } else if (e.key === 'Escape') {
        setFocused(false);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, []);

  const updateUrl = (patch, { replace = false } = {}) => {
    const next = {
      q: urlQ,
      room: urlRoom,
      sender: urlSender,
      month: urlMonth,
      after: urlAfter || '',
      before: urlBefore || '',
      kind: urlKind,
      has_image: urlHasImage ? '1' : '',
      scope: urlScope,
      relevance: urlRel ? '1' : '',
      ...patch,
    };
    navigate(`/search${qs(next)}`, { replace });
  };

  const hasCriteria = Boolean(
    inputVal.trim() || urlRoom || urlSender || urlMonth || urlAfter || urlBefore || urlKind || urlHasImage
  );

  const fetchMissingBlobRefCounts = (hits, signal) => {
    const shas = [];
    const seen = new Set();
    for (const h of (hits || []).slice(0, 12)) {
      const sha = h.attachment?.blob_sha256;
      if (sha && !seen.has(sha) && blobRefCountsRef.current[sha] == null) {
        seen.add(sha);
        shas.push(sha);
      }
    }
    if (shas.length === 0) return;
    apiBlobRefsBatch(shas, { signal })
      .then((res) => {
        if (signal?.aborted) return;
        const refsMap = res?.refs || {};
        const patch = {};
        for (const sha of shas) {
          const cnt = (refsMap[sha] || []).length;
          blobRefCountsRef.current[sha] = cnt;
          patch[sha] = cnt;
        }
        setBlobRefCounts((prev) => ({ ...prev, ...patch }));
      })
      .catch(() => {});
  };

  // Sync typed input into URL with 220ms debounce, paused during IME composition
  useEffect(() => {
    if (isComposing || inputVal === urlQ) return;
    const t = setTimeout(() => {
      updateUrl({ q: inputVal }, { replace: true });
    }, 220);
    return () => clearTimeout(t);
  }, [inputVal, isComposing, urlQ]);

  // Fetch scope counts when viewing a non-'all' scope tab (in 'all' scope, /api/search/overview returns counts inline)
  useEffect(() => {
    if (
      !urlQ.trim() &&
      !urlRoom &&
      !urlSender &&
      !urlMonth &&
      !urlAfter &&
      !urlBefore &&
      !urlKind &&
      !urlHasImage
    ) {
      setCounts(null);
      return;
    }
    if (urlScope === 'all') return;

    let alive = true;
    const controller = new AbortController();
    const { signal } = controller;
    const { q: parsedQ, exclude } = parseQueryInput(urlQ);
    const excludeStr = exclude.join(' ');
    const monthBounds = monthToUnixRange(urlMonth);
    const after = urlAfter ?? monthBounds.after;
    const before = urlBefore ?? monthBounds.before;

    const common = {
      q: parsedQ,
      room: urlRoom,
      sender: urlSender,
      after,
      before,
      kind: urlKind,
      has_image: urlHasImage ? 'true' : '',
      exclude: excludeStr,
    };

    cachedApiJson(`/api/search/counts${qs(common)}`, { signal })
      .then((c) => alive && setCounts(c))
      .catch((e) => {
        if (alive && e?.name !== 'AbortError' && e.status === 503) {
          setIndexUnavailable(true);
        }
      });

    return () => {
      alive = false;
      controller.abort();
    };
  }, [urlQ, urlRoom, urlSender, urlMonth, urlAfter, urlBefore, urlKind, urlHasImage, urlScope]);

  // Execute active-scope search queries whenever URL parameters change
  useEffect(() => {
    if (loadMoreAbortRef.current) {
      loadMoreAbortRef.current.abort();
      loadMoreAbortRef.current = null;
    }
    if (
      !urlQ.trim() &&
      !urlRoom &&
      !urlSender &&
      !urlMonth &&
      !urlAfter &&
      !urlBefore &&
      !urlKind &&
      !urlHasImage
    ) {
      setMsgRes(null);
      setIndexUnavailable(false);
      return;
    }

    let alive = true;
    const controller = new AbortController();
    const { signal } = controller;
    searchReqSeqRef.current += 1;
    loadingMoreRef.current = false;
    setLoadingMoreScope(null);
    setMoreErrorScope(null);
    const { q: parsedQ, exclude } = parseQueryInput(urlQ);
    const excludeStr = exclude.join(' ');
    const monthBounds = monthToUnixRange(urlMonth);
    const after = urlAfter ?? monthBounds.after;
    const before = urlBefore ?? monthBounds.before;

    setLoading(true);
    setIndexUnavailable(false);

    const common = {
      q: parsedQ,
      room: urlRoom,
      sender: urlSender,
      after,
      before,
      kind: urlKind,
      has_image: urlHasImage ? 'true' : '',
      exclude: excludeStr,
    };

    if (urlScope === 'all') {
      cachedApiJson(
        `/api/search/overview${qs({
          ...common,
          relevance: urlRel ? 'true' : '',
        })}`,
        { signal }
      )
        .then((ov) => {
          if (!alive || !ov) return;
          setCounts(ov.counts || null);
          setMsgRes(ov.messages || null);
          setDirRes(ov.directory || { people: [], rooms: [] });
          setImgRes(ov.images || null);
          setFileRes(ov.files || null);
          setMomRes(ov.moments || null);
          setArtRes(ov.articles || null);
          setLedRes(ov.ledger || { transfers: [], entries: [] });
          fetchMissingBlobRefCounts(ov.images?.hits, signal);
        })
        .catch((e) => {
          if (alive && e?.name !== 'AbortError' && e.status === 503) setIndexUnavailable(true);
        })
        .finally(() => alive && setLoading(false));

      return () => {
        alive = false;
        controller.abort();
      };
    }

    const jobs = [];
    if (urlScope === 'messages') {
      jobs.push(
        cachedApiJson(
          `/api/search${qs({
            ...common,
            limit: 30,
            relevance: urlRel ? 'true' : '',
          })}`,
          { signal }
        )
          .then((r) => {
            if (!alive) return;
            setMsgRes(r);
            const years = Object.keys(r?.facets?.month || {})
              .map((m) => m.slice(0, 4))
              .sort();
            if (years.length && !years.includes(histYear)) {
              setHistYear(years[years.length - 1]);
            }
          })
          .catch((e) => {
            if (alive && e?.name !== 'AbortError' && e.status === 503) setIndexUnavailable(true);
          })
      );
    }
    if (urlScope === 'contacts') {
      jobs.push(
        cachedApiJson(`/api/directory${qs({ q: parsedQ, room: urlRoom, limit: 30 })}`, { signal })
          .then((d) => alive && setDirRes(d || { people: [], rooms: [] }))
          .catch(() => {})
      );
    }
    if (urlScope === 'images') {
      const imgParams = parsedQ
        ? { ...common, kind: 'ocr', limit: 30 }
        : { ...common, kind: '', has_image: 'true', limit: 30 };
      jobs.push(
        cachedApiJson(`/api/search${qs(imgParams)}`, { signal })
          .then((r) => {
            if (!alive) return;
            setImgRes(r);
            fetchMissingBlobRefCounts(r?.hits, signal);
          })
          .catch(() => {})
      );
    }
    if (urlScope === 'files') {
      jobs.push(
        cachedApiJson(`/api/search${qs({ ...common, kind: 'file', limit: 30 })}`, { signal })
          .then((r) => alive && setFileRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'moments') {
      jobs.push(
        cachedApiJson(
          `/api/moments/search${qs({
            q: parsedQ,
            author: urlSender,
            after,
            before,
            limit: 25,
          })}`,
          { signal }
        )
          .then((r) => alive && setMomRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'articles') {
      jobs.push(
        cachedApiJson(
          `/api/articles/search${qs({
            q: parsedQ,
            after,
            before,
            limit: 25,
          })}`,
          { signal }
        )
          .then((r) => alive && setArtRes(r))
          .catch(() => {})
      );
    }
    if (urlScope === 'ledger') {
      jobs.push(
        Promise.all([
          cachedApiJson(`/api/transfers${qs({ q: parsedQ, after, before, limit: 20 })}`, { signal }).catch(() => ({
            items: [],
          })),
          cachedApiJson(`/api/ledger/entries${qs({ q: parsedQ, limit: 20 })}`, { signal }).catch(() => ({
            items: [],
          })),
        ]).then(([tr, le]) => alive && setLedRes({ transfers: tr.items || [], entries: le.items || [] }))
      );
    }

    Promise.all(jobs).finally(() => alive && setLoading(false));
    return () => {
      alive = false;
      controller.abort();
    };
  }, [urlQ, urlRoom, urlSender, urlMonth, urlAfter, urlBefore, urlKind, urlHasImage, urlScope, urlRel]);

  const commitRecent = () => {
    pushRecentSearch({
      q: inputVal.trim(),
      filters: { room: urlRoom, sender: urlSender, month: urlMonth, kind: urlKind, has_image: urlHasImage },
    });
    setRecent(loadRecentSearches());
    setFocused(false);
  };

  const handleSaveSearch = async () => {
    const defaultName = inputVal.trim() || urlMonth || urlKind || '收藏的搜索';
    const name = window.prompt('保存搜索名称', defaultName);
    if (!name || !name.trim()) return;
    const { q: parsedQ, exclude } = parseQueryInput(inputVal);
    const mb = monthToUnixRange(urlMonth);
    const after = urlAfter ?? mb.after;
    const before = urlBefore ?? mb.before;
    try {
      await apiJson('/api/saved-searches', {
        method: 'POST',
        body: {
          name: name.trim(),
          q: parsedQ,
          filters: {
            room: urlRoom || null,
            sender: urlSender || null,
            kind: urlKind || null,
            after,
            before,
            has_image: urlHasImage || null,
            exclude,
          },
        },
      });
      showToast('已保存搜索');
      loadSaved();
    } catch (e) {
      showToast(`保存失败：${e.message}`);
    }
  };

  const openSavedSearch = async (s) => {
    await apiJson(`/api/saved-searches/${s.id}`, {
      method: 'PATCH',
      body: { last_seen_ts: Math.floor(Date.now() / 1000) },
    }).catch(() => {});
    loadSaved();
    const f = s.filters || {};
    const qText = [s.q, ...(f.exclude || []).map((x) => `-${x}`)].filter(Boolean).join(' ');
    updateUrl({
      q: qText,
      room: f.room || '',
      sender: f.sender || '',
      kind: f.kind || '',
      has_image: f.has_image ? '1' : '',
      scope: 'messages',
    });
  };

  const openContextDrawer = async (hit) => {
    setCtxDrawer({ hit, rows: null });
    try {
      const rows = await apiJson(`/api/messages/${hit.id}/context?before=2&after=2`);
      setCtxDrawer({ hit, rows });
    } catch {
      setCtxDrawer({ hit, rows: [] });
    }
  };

  const openSameImageDrawer = async (sha256) => {
    setSameImgDrawer({ sha256, refs: null });
    try {
      const refs = await apiJson(`/api/blobs/${sha256}/refs`);
      setSameImgDrawer({ sha256, refs });
    } catch {
      setSameImgDrawer({ sha256, refs: [] });
    }
  };

  const mergeHits = (prev, more) => {
    const seen = new Set((prev?.hits || []).map((h) => h.id));
    const fresh = (more?.hits || []).filter((h) => !seen.has(h.id));
    return {
      ...prev,
      ...more,
      total: more?.total || prev?.total || 0,
      facets: prev?.facets || more?.facets,
      facet_titles: prev?.facet_titles || more?.facet_titles,
      hits: [...(prev?.hits || []), ...fresh],
    };
  };

  const loadMoreScope = async (scope) => {
    const currentRes =
      scope === 'messages'
        ? msgRes
        : scope === 'images'
        ? imgRes
        : scope === 'files'
        ? fileRes
        : scope === 'moments'
        ? momRes
        : scope === 'articles'
        ? artRes
        : null;
    if (!currentRes?.next_cursor || loading || loadingMoreRef.current) return;

    const reqSeq = searchReqSeqRef.current;
    loadingMoreRef.current = true;
    setLoadingMoreScope(scope);
    setMoreErrorScope(null);

    if (loadMoreAbortRef.current) {
      loadMoreAbortRef.current.abort();
    }
    const controller = new AbortController();
    loadMoreAbortRef.current = controller;
    const { signal } = controller;

    const { q: parsedQ, exclude } = parseQueryInput(urlQ);
    const excludeStr = exclude.join(' ');
    const mb = monthToUnixRange(urlMonth);
    const after = urlAfter ?? mb.after;
    const before = urlBefore ?? mb.before;
    const cursor = currentRes.next_cursor;

    try {
      if (scope === 'messages') {
        const more = await apiJson(
          `/api/search${qs({
            q: parsedQ,
            room: urlRoom,
            sender: urlSender,
            after,
            before,
            kind: urlKind,
            has_image: urlHasImage ? 'true' : '',
            exclude: excludeStr,
            limit: 30,
            relevance: urlRel ? 'true' : '',
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setMsgRes((prev) => mergeHits(prev, more));
      } else if (scope === 'images') {
        const hasTextQ = Boolean(parsedQ.trim());
        const more = await apiJson(
          `/api/search${qs({
            q: parsedQ,
            room: urlRoom,
            sender: urlSender,
            after,
            before,
            kind: hasTextQ ? 'ocr' : '',
            has_image: hasTextQ ? '' : 'true',
            exclude: excludeStr,
            limit: 24,
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setImgRes((prev) => mergeHits(prev, more));
        fetchMissingBlobRefCounts(more?.hits, signal);
      } else if (scope === 'files') {
        const more = await apiJson(
          `/api/search${qs({
            q: parsedQ,
            room: urlRoom,
            sender: urlSender,
            after,
            before,
            kind: 'file',
            exclude: excludeStr,
            limit: 30,
            facets: 'false',
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setFileRes((prev) => mergeHits(prev, more));
      } else if (scope === 'moments') {
        const more = await apiJson(
          `/api/moments/search${qs({
            q: parsedQ,
            author: urlSender,
            after,
            before,
            limit: 25,
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setMomRes((prev) => mergeHits(prev, more));
      } else if (scope === 'articles') {
        const more = await apiJson(
          `/api/articles/search${qs({
            q: parsedQ,
            after,
            before,
            limit: 25,
            cursor,
          })}`,
          { signal }
        );
        if (reqSeq !== searchReqSeqRef.current) return;
        setArtRes((prev) => mergeHits(prev, more));
      }
    } catch (e) {
      if (e?.name !== 'AbortError' && reqSeq === searchReqSeqRef.current) {
        setMoreErrorScope(scope);
      }
    } finally {
      if (reqSeq === searchReqSeqRef.current) {
        loadingMoreRef.current = false;
        setLoadingMoreScope(null);
      }
    }
  };

  // Active condition tokens
  const facetTitles = msgRes?.facet_titles || {};
  const tokens = [];
  if (urlRoom) tokens.push({ key: 'room', label: '在', value: facetTitles[urlRoom] || urlRoom });
  if (urlSender) tokens.push({ key: 'sender', label: '来自', value: facetTitles[urlSender] || urlSender });
  if (urlMonth) tokens.push({ key: 'month', label: '时间', value: urlMonth });
  if (urlAfter || urlBefore) {
    const aStr = urlAfter ? fmtShortDate(urlAfter) : '…';
    const bStr = urlBefore ? fmtShortDate(urlBefore - 1) : '…';
    tokens.push({ key: 'range', label: '日期', value: `${aStr} — ${bStr}` });
  }
  if (urlKind) {
    const kl = KINDS.find((k) => k.value === urlKind)?.label || urlKind;
    tokens.push({ key: 'kind', label: '类型', value: kl });
  }
  if (urlHasImage) tokens.push({ key: 'has_image', label: '筛选', value: '仅含图片' });

  const removeToken = (key) => {
    if (key === 'range') updateUrl({ after: '', before: '' });
    else updateUrl({ [key]: '' });
  };

  // Histogram data for selected year
  const monthFacets = msgRes?.facets?.month || {};
  const availYears = Array.from(
    new Set(Object.keys(monthFacets).map((k) => k.slice(0, 4)))
  ).sort();
  const monthsOfYear = Array.from({ length: 12 }, (_, i) => {
    const m = `${histYear}-${String(i + 1).padStart(2, '0')}`;
    return { ym: m, label: String(i + 1), count: monthFacets[m] || 0 };
  });

  const topRooms = Object.entries(msgRes?.facets?.room || {})
    .sort((a, b) => b[1] - a[1])
    .slice(0, 5);
  const maxRoomCount = Math.max(1, topRooms[0]?.[1] || 1);
  const topSenders = Object.entries(msgRes?.facets?.sender || {})
    .sort((a, b) => b[1] - a[1])
    .slice(0, 5);
  const maxSenderCount = Math.max(1, topSenders[0]?.[1] || 1);

  const scopeItems = SCOPES.map((s) => ({
    ...s,
    count:
      s.value === 'all'
        ? counts
          ? Object.values(counts).reduce((a, b) => a + b, 0)
          : undefined
        : counts?.[s.value],
  }));

  const isSaved = saved.some((s) => s.q === parseQueryInput(urlQ).q && (s.filters?.room || '') === urlRoom);

  const renderMessageHitRow = (h, idx) => {
    const primary = h.snippets?.[0];
    return (
      <button
        key={h.id}
        type="button"
        class={`hit-row press ${idx < 10 ? 'rise' : ''}`}
        style={idx < 10 ? { animationDelay: `${idx * 28}ms` } : undefined}
        onClick={() => openContextDrawer(h)}
      >
        <Avatar id={h.room_id} name={h.room_title} sha256={h.room_avatar} size={40} />
        <div style={{ flex: 1, minWidth: 0 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: '8px', flexWrap: 'wrap', marginBottom: '4px' }}>
            <strong style={{ color: 'var(--ink)' }}>{h.room_title}</strong>
            {h.room_id !== h.sender && (
              <span class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                {h.sender_name}
              </span>
            )}
            <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
              {fmtFullDateTime(h.sent_ts)}
            </span>
            {primary && <KindChip kind={primary.kind} />}
            {h.recalled && <KindChip kind="recalled" />}
          </div>
          {h.forward_title && (
            <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginBottom: '3px' }}>
              {h.forward_title}
            </div>
          )}
          <div class="msg-text" style={{ fontSize: 'var(--fs-body)' }}>
            {primary?.offset_ms != null && (
              <span class="chip kind-voice mono" style={{ marginRight: '6px' }}>
                {fmtOffset(primary.offset_ms)}
              </span>
            )}
            {primary ? (
              <HighlightText text={primary.text} byteSpans={primary.spans} query={urlQ} />
            ) : (
              '—'
            )}
          </div>
        </div>
        {h.attachment?.blob_sha256 && primary?.kind === 'ocr' && (
          <img
            src={blobUrl(h.attachment.thumb_sha256 || h.attachment.blob_sha256, { thumb: 240 })}
            alt=""
            style={{ width: '56px', height: '56px', borderRadius: '10px', objectFit: 'cover', flexShrink: 0 }}
          />
        )}
      </button>
    );
  };

  return (
    <div class="page-scroll">
      <div class="page-inner">
        <div class="page-head">
          <h1 class="page-title">检索</h1>
          <div style={{ display: 'flex', alignItems: 'center', gap: '12px', flexWrap: 'wrap' }}>
            <DateRangePillPicker
              align="right"
              after={urlAfter}
              before={urlBefore}
              onChange={({ after, before }) =>
                updateUrl({
                  month: '',
                  after: after || '',
                  before: before || '',
                })
              }
            />
            <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
              ⌘K / 聚焦 · "短语" · -排除
            </span>
          </div>
        </div>

        {/* TokenField + Dynamic Island SuggestPanel */}
        <div class="token-field-wrap">
          <div class="token-field">
            <Search size={18} class="subtle" aria-hidden="true" />
            {tokens.map((t) => (
              <span key={t.key} class="tok tok-in">
                <b>{t.label}：</b>
                <span>{t.value}</span>
                <button
                  type="button"
                  aria-label={`移除条件 ${t.label}`}
                  onClick={() => removeToken(t.key)}
                >
                  <X size={13} aria-hidden="true" />
                </button>
              </span>
            ))}
            <input
              ref={inputRef}
              type="text"
              class="token-input"
              value={inputVal}
              placeholder={tokens.length ? '继续输入关键词…' : '搜索消息、图片文字、语音转写、文件、文章、账单…'}
              aria-label="全局检索"
              onFocus={() => setFocused(true)}
              onBlur={() => setTimeout(() => setFocused(false), 160)}
              onCompositionStart={() => setIsComposing(true)}
              onCompositionEnd={(e) => {
                setIsComposing(false);
                setInputVal(e.currentTarget.value);
              }}
              onInput={(e) => setInputVal(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.isComposing || isComposing) return;
                if (e.key === 'Backspace' && !inputVal && tokens.length > 0) {
                  removeToken(tokens[tokens.length - 1].key);
                } else if (e.key === 'Enter') {
                  commitRecent();
                } else if (e.key === 'Escape') {
                  setFocused(false);
                }
              }}
            />
            {hasCriteria && (
              <button
                type="button"
                class="icon-btn"
                aria-label="清空全部条件"
                title="清空"
                onClick={() => {
                  setInputVal('');
                  navigate('/search');
                }}
              >
                <X size={16} aria-hidden="true" />
              </button>
            )}
            {hasCriteria && (
              <button
                type="button"
                class={`icon-btn press ${isSaved ? 'active' : ''}`}
                aria-label="收藏搜索"
                title="收藏此次搜索"
                onClick={handleSaveSearch}
              >
                <Star
                  size={16}
                  fill={isSaved ? 'var(--jade)' : 'none'}
                  stroke={isSaved ? 'var(--jade)' : 'currentColor'}
                  aria-hidden="true"
                />
              </button>
            )}
            <button type="button" class="btn btn-primary press" onClick={commitRecent}>
              搜索
            </button>
          </div>

          {focused && inputVal.trim() && (
            <div class="suggest-panel island-panel">
              <div class="island-in">
                <div class="suggest-cols">
                  <div>
                    <div class="facet-title">直达会话与联系人</div>
                    {dirRes.rooms.slice(0, 3).map((r) => (
                      <button
                        key={r.room_id}
                        type="button"
                        class="suggest-row"
                        onMouseDown={(e) => {
                          e.preventDefault();
                          navigate(`/chat/${encodeURIComponent(r.room_id)}`);
                        }}
                      >
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                          <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={24} />
                          <span>{r.title}</span>
                        </span>
                        <span class="chip">进入会话</span>
                      </button>
                    ))}
                    {dirRes.people.slice(0, 2).map((p) => (
                      <button
                        key={p.handle}
                        type="button"
                        class="suggest-row"
                        onMouseDown={(e) => {
                          e.preventDefault();
                          updateUrl({ sender: p.handle, scope: 'messages' });
                          setFocused(false);
                        }}
                      >
                        <span style={{ display: 'inline-flex', alignItems: 'center', gap: '8px' }}>
                          <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={24} />
                          <span>来自：{p.display_name}</span>
                        </span>
                        <span class="chip">缩小范围</span>
                      </button>
                    ))}

                    {topRooms.length > 0 && (
                      <>
                        <div class="facet-title" style={{ marginTop: '10px' }}>
                          缩小范围
                        </div>
                        {topRooms.slice(0, 3).map(([rid, cnt]) => (
                          <button
                            key={rid}
                            type="button"
                            class="suggest-row"
                            onMouseDown={(e) => {
                              e.preventDefault();
                              updateUrl({ room: rid, scope: 'messages' });
                              setFocused(false);
                            }}
                          >
                            <span>在：{facetTitles[rid] || rid}</span>
                            <span class="mono subtle">{cnt}</span>
                          </button>
                        ))}
                      </>
                    )}
                  </div>

                  <div>
                    <div class="facet-title">最近搜索</div>
                    {recent.length === 0 ? (
                      <div class="subtle" style={{ fontSize: 'var(--fs-meta)', padding: '6px 10px' }}>
                        暂无记录
                      </div>
                    ) : (
                      recent.slice(0, 5).map((r, i) => (
                        <button
                          key={i}
                          type="button"
                          class="suggest-row"
                          onMouseDown={(e) => {
                            e.preventDefault();
                            updateUrl({
                              q: r.q || '',
                              room: r.filters?.room || '',
                              sender: r.filters?.sender || '',
                              month: r.filters?.month || '',
                              kind: r.filters?.kind || '',
                            });
                            setFocused(false);
                          }}
                        >
                          <span class="truncate">{r.q || r.filters?.kind || '筛选搜索'}</span>
                          <Clock size={13} class="subtle" aria-hidden="true" />
                        </button>
                      ))
                    )}
                  </div>
                </div>
                <div class="suggest-foot mono">
                  <span>Enter 收起建议</span>
                  <span>Backspace 删除上一个条件</span>
                  <span>Esc 关闭</span>
                </div>
              </div>
            </div>
          )}
        </div>

        {/* Empty Landing: Recent + Saved Searches */}
        {!hasCriteria ? (
          <div class="card-grid-2">
            <section class="card" style={{ padding: '20px 22px' }}>
              <div class="facet-title">最近搜索</div>
              {recent.length === 0 ? (
                <EmptyState icon={Clock} text="暂无最近搜索" />
              ) : (
                <div style={{ display: 'flex', flexDirection: 'column', gap: '4px' }}>
                  {recent.map((r, idx) => (
                    <div
                      key={idx}
                      style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: '8px',
                      }}
                    >
                      <button
                        type="button"
                        class="suggest-row"
                        style={{ flex: 1 }}
                        onClick={() =>
                          updateUrl({
                            q: r.q || '',
                            room: r.filters?.room || '',
                            sender: r.filters?.sender || '',
                            month: r.filters?.month || '',
                            kind: r.filters?.kind || '',
                          })
                        }
                      >
                        <span class="truncate">{r.q || r.filters?.kind || '筛选条件'}</span>
                      </button>
                      <button
                        type="button"
                        class="icon-btn"
                        aria-label="删除最近搜索"
                        onClick={() => setRecent(removeRecentSearch(idx))}
                      >
                        <X size={14} aria-hidden="true" />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </section>

            <section class="card" style={{ padding: '20px 22px' }}>
              <div class="facet-title">已保存的搜索</div>
              {saved.length === 0 ? (
                <EmptyState icon={Star} text="搜索后可点星标收藏" />
              ) : (
                <div style={{ display: 'flex', flexDirection: 'column', gap: '10px' }}>
                  {saved.map((s) => (
                    <div
                      key={s.id}
                      class="card"
                      style={{
                        padding: '12px 14px',
                        background: 'var(--paper)',
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'space-between',
                        gap: '10px',
                      }}
                    >
                      <button
                        type="button"
                        style={{
                          flex: 1,
                          border: 0,
                          background: 'transparent',
                          textAlign: 'left',
                          cursor: 'pointer',
                          minWidth: 0,
                        }}
                        onClick={() => openSavedSearch(s)}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', gap: '8px' }}>
                          <strong style={{ color: 'var(--ink)' }}>{s.name}</strong>
                          {s.new_count > 0 && <span class="chip jade mono">+{s.new_count}</span>}
                        </div>
                        <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)', marginTop: '3px' }}>
                          {[s.q, s.filters?.kind && `类型:${s.filters.kind}`, s.filters?.room && `在:${s.filters.room}`]
                            .filter(Boolean)
                            .join(' · ')}
                        </div>
                      </button>
                      <button
                        type="button"
                        class="icon-btn"
                        aria-label="删除收藏搜索"
                        onClick={async () => {
                          await apiJson(`/api/saved-searches/${s.id}`, { method: 'DELETE' });
                          loadSaved();
                        }}
                      >
                        <X size={14} aria-hidden="true" />
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </section>
          </div>
        ) : indexUnavailable ? (
          <div class="card">
            <EmptyState
              icon={AlertTriangle}
              text="检索索引未就绪，请运行 wx-db rebuild 重建索引"
            />
          </div>
        ) : (
          <>
            {/* 8 Scope Tabs */}
            <div style={{ marginBottom: '20px', overflowX: 'auto' }}>
              <SegmentedControl
                ariaLabel="检索范围"
                value={urlScope}
                onChange={(sc) => updateUrl({ scope: sc })}
                items={scopeItems}
              />
            </div>

            {(loading && urlScope === 'all') || (loading && !msgRes && !dirRes.people.length) ? (
              <LoadingState />
            ) : urlScope === 'all' ? (
              /* ALL OVERVIEW */
              <div style={{ display: 'flex', flexDirection: 'column', gap: '24px' }}>
                {(dirRes.rooms.length > 0 || dirRes.people.length > 0) && (
                  <section>
                    <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '10px' }}>
                      <strong>联系人与群聊</strong>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        onClick={() => updateUrl({ scope: 'contacts' })}
                      >
                        全部 <ArrowRight size={13} aria-hidden="true" />
                      </button>
                    </div>
                    <div class="card-grid-3">
                      {dirRes.rooms.slice(0, 2).map((r) => (
                        <SheenCard
                          key={r.room_id}
                          className="card"
                          style={{ padding: '14px', border: 0, display: 'flex', gap: '12px', alignItems: 'center', textAlign: 'left', cursor: 'pointer' }}
                          onClick={() => navigate(`/chat/${encodeURIComponent(r.room_id)}`)}
                        >
                          <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={40} />
                          <div style={{ minWidth: 0, flex: 1 }}>
                            <div class="truncate" style={{ fontWeight: 600 }}>{r.title}</div>
                            <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>{r.matched?.text}</div>
                          </div>
                          <span class="chip">{r.kind === 'group' ? '群聊' : '公众号'}</span>
                        </SheenCard>
                      ))}
                      {dirRes.people.slice(0, 3 - Math.min(2, dirRes.rooms.length)).map((p) => (
                        <SheenCard
                          key={p.handle}
                          className="card"
                          style={{ padding: '14px', border: 0, display: 'flex', gap: '12px', alignItems: 'center', textAlign: 'left', cursor: 'pointer' }}
                          onClick={() => updateUrl({ sender: p.handle, scope: 'messages' })}
                        >
                          <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={40} />
                          <div style={{ minWidth: 0, flex: 1 }}>
                            <div class="truncate" style={{ fontWeight: 600 }}>{p.display_name}</div>
                            <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>{p.matched?.text}</div>
                          </div>
                          <span class="chip">联系人</span>
                        </SheenCard>
                      ))}
                    </div>
                  </section>
                )}

                {msgRes?.hits?.length > 0 && (
                  <section>
                    <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '10px' }}>
                      <strong>消息（{msgRes.total}）</strong>
                      <button
                        type="button"
                        class="btn btn-ghost btn-sm"
                        onClick={() => updateUrl({ scope: 'messages' })}
                      >
                        全部 <ArrowRight size={13} aria-hidden="true" />
                      </button>
                    </div>
                    {msgRes.hits.slice(0, 3).map(renderMessageHitRow)}
                  </section>
                )}

                <div class="card-grid-2">
                  {imgRes?.hits?.length > 0 && (
                    <section class="card" style={{ padding: '16px 18px' }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
                        <strong>图片（{imgRes.total}）</strong>
                        <button type="button" class="btn btn-ghost btn-sm" onClick={() => updateUrl({ scope: 'images' })}>
                          全部 →
                        </button>
                      </div>
                      <div style={{ display: 'grid', gridTemplateColumns: 'repeat(2, 1fr)', gap: '10px' }}>
                        {imgRes.hits.slice(0, 4).map((h) => (
                          <button
                            key={h.id}
                            type="button"
                            class="media-thumb"
                            onClick={() => openContextDrawer(h)}
                          >
                            {h.attachment?.blob_sha256 && (
                              <img src={blobUrl(h.attachment.blob_sha256, { thumb: 240 })} alt="" />
                            )}
                          </button>
                        ))}
                      </div>
                    </section>
                  )}

                  {fileRes?.hits?.length > 0 && (
                    <section class="card" style={{ padding: '16px 18px' }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
                        <strong>文件（{fileRes.total}）</strong>
                        <button type="button" class="btn btn-ghost btn-sm" onClick={() => updateUrl({ scope: 'files' })}>
                          全部 →
                        </button>
                      </div>
                      {fileRes.hits.slice(0, 4).map((h) => (
                        <button key={h.id} type="button" class="suggest-row" onClick={() => openContextDrawer(h)}>
                          <span class="truncate">{h.attachment?.filename || h.snippets?.[0]?.text}</span>
                          <span class="mono subtle">{fmtShortDate(h.sent_ts)}</span>
                        </button>
                      ))}
                    </section>
                  )}

                  {artRes?.hits?.length > 0 && (
                    <section class="card" style={{ padding: '16px 18px' }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
                        <strong>文章（{artRes.total}）</strong>
                        <button type="button" class="btn btn-ghost btn-sm" onClick={() => updateUrl({ scope: 'articles' })}>
                          全部 →
                        </button>
                      </div>
                      {artRes.hits.slice(0, 4).map((a) => (
                        <button key={a.id} type="button" class="suggest-row" onClick={() => navigate(`/articles/${a.id}`)}>
                          <span class="truncate">{a.title || a.canonical_key}</span>
                          <span class="mono subtle">{fmtShortDate(a.published_ts)}</span>
                        </button>
                      ))}
                    </section>
                  )}

                  {momRes?.hits?.length > 0 && (
                    <section class="card" style={{ padding: '16px 18px' }}>
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '12px' }}>
                        <strong>朋友圈（{momRes.total}）</strong>
                        <button type="button" class="btn btn-ghost btn-sm" onClick={() => updateUrl({ scope: 'moments' })}>
                          全部 →
                        </button>
                      </div>
                      {momRes.hits.slice(0, 4).map((m) => (
                        <button key={m.id} type="button" class="suggest-row" onClick={() => navigate('/moments')}>
                          <span class="truncate">{m.author_name}：{m.text}</span>
                          <span class="mono subtle">{fmtShortDate(m.posted_ts)}</span>
                        </button>
                      ))}
                    </section>
                  )}
                </div>

                {!loading &&
                  !msgRes?.hits?.length &&
                  !dirRes.rooms.length &&
                  !dirRes.people.length &&
                  !imgRes?.hits?.length &&
                  !fileRes?.hits?.length &&
                  !artRes?.hits?.length &&
                  !momRes?.hits?.length && (
                    <EmptyState
                      text="没有结果"
                      action={
                        <button type="button" class="btn btn-secondary btn-sm" onClick={() => navigate('/search')}>
                          清除条件
                        </button>
                      }
                    />
                  )}
              </div>
            ) : urlScope === 'messages' ? (
              /* MESSAGES SCOPE WITH HISTOGRAM & DISJUNCTIVE FACETS */
              <div class="search-msg-grid">
                <div>
                  <div class="card histogram-card">
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: '12px', flexWrap: 'wrap' }}>
                      <div style={{ display: 'flex', gap: '6px', flexWrap: 'wrap' }}>
                        {(availYears.length ? availYears : [histYear]).map((y) => (
                          <button
                            key={y}
                            type="button"
                            class={`btn btn-sm mono ${histYear === y ? 'btn-primary' : 'btn-ghost'}`}
                            onClick={() => setHistYear(y)}
                          >
                            {y}
                          </button>
                        ))}
                      </div>
                      <div style={{ width: '210px' }}>
                        <SegmentedControl
                          ariaLabel="排序方式"
                          value={urlRel ? 'rel' : 'time'}
                          onChange={(v) => updateUrl({ relevance: v === 'rel' ? '1' : '' })}
                          items={[
                            { value: 'time', label: '按时间' },
                            { value: 'rel', label: '按相关度' },
                          ]}
                        />
                      </div>
                    </div>
                    <GlassLoupeBars
                      months={monthsOfYear}
                      activeMonth={urlMonth}
                      onSelectMonth={(ym) => updateUrl({ month: ym })}
                    />
                  </div>

                  {!msgRes?.hits?.length ? (
                    <div class="card">
                      <EmptyState
                        text="没有结果"
                        action={
                          <button type="button" class="btn btn-secondary btn-sm" onClick={() => navigate('/search')}>
                            清除条件
                          </button>
                        }
                      />
                    </div>
                  ) : (
                    <>
                      {msgRes.hits.map(renderMessageHitRow)}
                      <InfiniteScrollFooter
                        hasMore={Boolean(msgRes.next_cursor)}
                        loading={loadingMoreScope === 'messages'}
                        error={moreErrorScope === 'messages'}
                        cursor={msgRes.next_cursor}
                        onLoadMore={() => loadMoreScope('messages')}
                        endText={`已加载全部 ${(msgRes.total ?? msgRes.hits.length).toLocaleString('en-US')} 条`}
                      />
                    </>
                  )}
                </div>

                {/* Right Disjunctive Facet Rail */}
                <aside class="card" style={{ padding: '16px' }}>
                  <div class="facet-group">
                    <h3 class="facet-title">内容类型</h3>
                    <SegmentedControl
                      vertical
                      ariaLabel="内容类型"
                      value={urlKind}
                      onChange={(k) => updateUrl({ kind: k })}
                      items={KINDS.map((k) => ({
                        ...k,
                        count:
                          k.value === ''
                            ? Object.values(msgRes?.facets?.kind || {}).reduce((a, b) => a + b, 0) ||
                              msgRes?.total
                            : msgRes?.facets?.kind?.[k.value] || 0,
                      }))}
                    />
                  </div>

                  {topRooms.length > 0 && (
                    <div class="facet-group">
                      <h3 class="facet-title">会话</h3>
                      {topRooms.map(([rid, cnt]) => {
                        const active = urlRoom === rid;
                        return (
                          <button
                            key={rid}
                            type="button"
                            class={`facet-btn ${active ? 'active' : ''}`}
                            onClick={() => updateUrl({ room: active ? '' : rid })}
                          >
                            <div class="facet-row">
                              <span class="truncate">{facetTitles[rid] || rid}</span>
                              <span class="mono subtle">{cnt}</span>
                            </div>
                            <div class="facet-bar">
                              <i style={{ width: `${Math.round((cnt / maxRoomCount) * 100)}%` }} />
                            </div>
                          </button>
                        );
                      })}
                    </div>
                  )}

                  {topSenders.length > 0 && (
                    <div class="facet-group">
                      <h3 class="facet-title">发送人</h3>
                      {topSenders.map(([sid, cnt]) => {
                        const active = urlSender === sid;
                        return (
                          <button
                            key={sid}
                            type="button"
                            class={`facet-btn ${active ? 'active' : ''}`}
                            onClick={() => updateUrl({ sender: active ? '' : sid })}
                          >
                            <div class="facet-row">
                              <span class="truncate">{facetTitles[sid] || sid}</span>
                              <span class="mono subtle">{cnt}</span>
                            </div>
                            <div class="facet-bar">
                              <i style={{ width: `${Math.round((cnt / maxSenderCount) * 100)}%` }} />
                            </div>
                          </button>
                        );
                      })}
                    </div>
                  )}

                  <div
                    class="switch-row"
                    onClick={() => updateUrl({ has_image: urlHasImage ? '' : '1' })}
                  >
                    <span style={{ fontSize: 'var(--fs-small)' }}>仅含图片</span>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={String(urlHasImage)}
                      class="switch-pill"
                    />
                  </div>
                </aside>
              </div>
            ) : urlScope === 'contacts' ? (
              dirRes.rooms.length === 0 && dirRes.people.length === 0 ? (
                <EmptyState text="没有结果" />
              ) : (
                <div class="card-grid-3">
                  {dirRes.rooms.map((r) => (
                    <SheenCard
                      key={r.room_id}
                      className="card"
                      style={{ padding: '16px', border: 0, display: 'flex', gap: '12px', alignItems: 'center', textAlign: 'left', cursor: 'pointer' }}
                      onClick={() => navigate(`/chat/${encodeURIComponent(r.room_id)}`)}
                    >
                      <Avatar id={r.room_id} name={r.title} sha256={r.avatar_sha256} size={42} />
                      <div style={{ minWidth: 0, flex: 1 }}>
                        <div class="truncate" style={{ fontWeight: 600 }}>{r.title}</div>
                        <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                          {r.matched?.field} · {r.matched?.text}
                        </div>
                      </div>
                      <span class="chip">{r.kind === 'group' ? '群聊' : '公众号'}</span>
                    </SheenCard>
                  ))}
                  {dirRes.people.map((p) => (
                    <SheenCard
                      key={p.handle}
                      className="card"
                      style={{ padding: '16px', border: 0, display: 'flex', gap: '12px', alignItems: 'center', textAlign: 'left', cursor: 'pointer' }}
                      onClick={() => updateUrl({ sender: p.handle, scope: 'messages' })}
                    >
                      <Avatar id={p.handle} name={p.display_name} sha256={p.avatar_sha256} size={42} />
                      <div style={{ minWidth: 0, flex: 1 }}>
                        <div class="truncate" style={{ fontWeight: 600 }}>{p.display_name}</div>
                        <div class="subtle truncate" style={{ fontSize: 'var(--fs-meta)' }}>
                          {p.matched?.text}
                        </div>
                      </div>
                      <span class="chip">联系人</span>
                    </SheenCard>
                  ))}
                </div>
              )
            ) : urlScope === 'images' ? (
              !imgRes?.hits?.length ? (
                <EmptyState icon={ImageIcon} text="没有结果" />
              ) : (
                <>
                  <div class="card-grid-3">
                    {imgRes.hits.map((h) => {
                      const sha = h.attachment?.blob_sha256;
                      const refCnt = sha ? blobRefCounts[sha] : null;
                      return (
                        <div key={h.id} class="card" style={{ overflow: 'hidden', display: 'flex', flexDirection: 'column' }}>
                          {sha && (
                            <SheenCard
                              style={{ border: 0, padding: 0, background: 'var(--sunken)', height: '180px', cursor: 'pointer' }}
                              onClick={() =>
                                onOpenLightbox({
                                  sha256: sha,
                                  kind: 'image',
                                  roomId: h.room_id,
                                  messageId: h.id,
                                })
                              }
                            >
                              <img
                                src={blobUrl(sha, { thumb: 480 })}
                                alt=""
                                loading="lazy"
                                style={{ width: '100%', height: '100%', objectFit: 'cover', display: 'block' }}
                              />
                            </SheenCard>
                          )}
                          <div style={{ padding: '12px 14px', display: 'flex', flexDirection: 'column', gap: '6px', flex: 1 }}>
                            {h.snippets?.[0] && (
                              <div style={{ fontSize: 'var(--fs-meta)', color: 'var(--ink-2)', lineHeight: 1.5 }}>
                                <HighlightText text={h.snippets[0].text.slice(0, 110)} byteSpans={h.snippets[0].spans} />
                              </div>
                            )}
                            <div style={{ marginTop: 'auto', display: 'flex', justifyContent: 'space-between', alignItems: 'center', fontSize: 'var(--fs-micro)' }}>
                              <span class="subtle truncate">{h.room_title} · {fmtShortDate(h.sent_ts)}</span>
                              {sha && (
                                <button
                                  type="button"
                                  class="chip press"
                                  style={{ border: 0, cursor: 'pointer' }}
                                  onClick={() => openSameImageDrawer(sha)}
                                >
                                  <Layers size={11} aria-hidden="true" />
                                  出现 {refCnt ?? '…'} 处
                                </button>
                              )}
                            </div>
                          </div>
                        </div>
                      );
                    })}
                  </div>
                  <InfiniteScrollFooter
                    hasMore={Boolean(imgRes.next_cursor)}
                    loading={loadingMoreScope === 'images'}
                    error={moreErrorScope === 'images'}
                    cursor={imgRes.next_cursor}
                    onLoadMore={() => loadMoreScope('images')}
                    endText={`已加载全部 ${(imgRes.total ?? imgRes.hits.length).toLocaleString('en-US')} 张`}
                  />
                </>
              )
            ) : urlScope === 'files' ? (
              !fileRes?.hits?.length ? (
                <EmptyState icon={FileText} text="没有结果" />
              ) : (
                <>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
                    {fileRes.hits.map((h) => {
                      const fname = h.attachment?.filename || h.snippets?.[0]?.text || '文件';
                      const ext = fname.includes('.') ? fname.split('.').pop().slice(0, 5).toUpperCase() : 'FILE';
                      return (
                        <div key={h.id} class="card" style={{ padding: '14px 16px', display: 'flex', alignItems: 'center', gap: '14px' }}>
                          <span class="chip mono" style={{ height: '36px', padding: '0 10px', fontWeight: 600 }}>
                            {ext}
                          </span>
                          <div style={{ flex: 1, minWidth: 0 }}>
                            <div style={{ fontWeight: 550 }}>
                              <HighlightText text={fname} byteSpans={h.snippets?.[0]?.spans} query={urlQ} />
                            </div>
                            <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                              {h.attachment?.size_bytes != null ? `${fmtBytes(h.attachment.size_bytes)} · ` : ''}
                              {h.room_title} · {h.sender_name} · {fmtShortDate(h.sent_ts)}
                            </div>
                          </div>
                          <button type="button" class="btn btn-secondary btn-sm press" onClick={() => openContextDrawer(h)}>
                            上下文
                          </button>
                        </div>
                      );
                    })}
                  </div>
                  <InfiniteScrollFooter
                    hasMore={Boolean(fileRes.next_cursor)}
                    loading={loadingMoreScope === 'files'}
                    error={moreErrorScope === 'files'}
                    cursor={fileRes.next_cursor}
                    onLoadMore={() => loadMoreScope('files')}
                    endText={`已加载全部 ${(fileRes.total ?? fileRes.hits.length).toLocaleString('en-US')} 个文件`}
                  />
                </>
              )
            ) : urlScope === 'moments' ? (
              !momRes?.hits?.length ? (
                <EmptyState text="没有结果" />
              ) : (
                <>
                  {momRes.hits.map((m) => (
                    <div key={m.id} class="card moment-card">
                      <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '6px' }}>
                        <strong>{m.author_name}</strong>
                        <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>{fmtFullDateTime(m.posted_ts)}</span>
                      </div>
                      <div class="msg-text">
                        <HighlightText text={m.text} query={urlQ} />
                      </div>
                    </div>
                  ))}
                  <InfiniteScrollFooter
                    hasMore={Boolean(momRes.next_cursor)}
                    loading={loadingMoreScope === 'moments'}
                    error={moreErrorScope === 'moments'}
                    cursor={momRes.next_cursor}
                    onLoadMore={() => loadMoreScope('moments')}
                    endText={`已加载全部 ${(momRes.total ?? momRes.hits.length).toLocaleString('en-US')} 条`}
                  />
                </>
              )
            ) : urlScope === 'articles' ? (
              !artRes?.hits?.length ? (
                <EmptyState text="没有结果" />
              ) : (
                <>
                  {artRes.hits.map((a) => (
                    <button
                      key={a.id}
                      type="button"
                      class="hit-row press"
                      onClick={() => navigate(`/articles/${a.id}`)}
                    >
                      <div style={{ flex: 1, minWidth: 0 }}>
                        <div class="serif" style={{ fontSize: 'var(--fs-article)', fontWeight: 600, color: 'var(--ink)' }}>
                          <HighlightText text={a.title || a.canonical_key} query={urlQ} />
                        </div>
                        <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginTop: '4px' }}>
                          {a.publisher_name || a.publisher_id} · {fmtShortDate(a.published_ts)}
                        </div>
                        {a.snippets?.[0] && (
                          <div class="muted" style={{ fontSize: 'var(--fs-small)', marginTop: '6px' }}>
                            <HighlightText text={a.snippets[0].text} byteSpans={a.snippets[0].spans} />
                          </div>
                        )}
                      </div>
                    </button>
                  ))}
                  <InfiniteScrollFooter
                    hasMore={Boolean(artRes.next_cursor)}
                    loading={loadingMoreScope === 'articles'}
                    error={moreErrorScope === 'articles'}
                    cursor={artRes.next_cursor}
                    onLoadMore={() => loadMoreScope('articles')}
                    endText={`已加载全部 ${(artRes.total ?? artRes.hits.length).toLocaleString('en-US')} 篇`}
                  />
                </>
              )
            ) : (
              /* LEDGER SCOPE */
              !ledRes?.transfers?.length && !ledRes?.entries?.length ? (
                <EmptyState text="没有结果" />
              ) : (
                <div class="data-table-wrap">
                  <table class="data-table">
                    <thead>
                      <tr>
                        <th>时间</th>
                        <th>类型</th>
                        <th>对方 / 备注</th>
                        <th class="num">金额</th>
                      </tr>
                    </thead>
                    <tbody>
                      {(ledRes?.entries || []).map((e) => (
                        <tr key={`e-${e.id}`}>
                          <td class="mono subtle">{fmtShortDate(e.occurred_at)}</td>
                          <td><span class="chip">账单流水</span></td>
                          <td>{e.counterparty || '—'}</td>
                          <td class="num">{e.amount_formatted} {e.amount?.currency}</td>
                        </tr>
                      ))}
                      {(ledRes?.transfers || []).map((t) => {
                        const pLabel = t.payer_is_self ? '我' : t.payer_name;
                        const rLabel = t.receiver_is_self ? '我' : t.receiver_name;
                        const amtColor =
                          t.direction === 'in'
                            ? 'var(--jade)'
                            : t.direction === 'out'
                            ? 'var(--ink)'
                            : 'var(--subtle)';
                        const amtPrefix =
                          t.direction === 'in' ? '+' : t.direction === 'out' ? '-' : '';
                        return (
                          <tr key={`t-${t.transfer_id}`}>
                            <td class="mono subtle">{fmtShortDate(t.begin_ts)}</td>
                            <td><span class="chip">{t.kind === 'red_envelope' ? '红包' : '转账'}</span></td>
                            <td>
                              {t.kind === 'transfer' && (pLabel || rLabel) ? (
                                <>
                                  <span style={t.payer_is_self ? { fontWeight: 600, color: 'var(--jade)' } : undefined}>
                                    {pLabel || '—'}
                                  </span>
                                  <span class="subtle" style={{ margin: '0 5px' }}>→</span>
                                  <span style={t.receiver_is_self ? { fontWeight: 600, color: 'var(--jade)' } : undefined}>
                                    {rLabel || '—'}
                                  </span>
                                </>
                              ) : (
                                t.counterpart_name || '—'
                              )}
                              {t.memo ? ` · ${t.memo}` : ''}
                            </td>
                            <td class="num" style={{ color: amtColor, fontWeight: 550 }}>
                              {t.amount ? `${amtPrefix}${t.amount}` : '—'}
                            </td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              )
            )}
          </>
        )}
      </div>

      {/* Context Drawer */}
      {ctxDrawer && (
        <Drawer
          title={ctxDrawer.hit.room_title}
          subtitle={fmtFullDateTime(ctxDrawer.hit.sent_ts)}
          onClose={() => setCtxDrawer(null)}
          footer={
            <button
              type="button"
              class="btn btn-primary press"
              onClick={() => {
                const h = ctxDrawer.hit;
                setCtxDrawer(null);
                navigate(`/chat/${encodeURIComponent(h.room_id)}?around=${h.id}`);
              }}
            >
              <ExternalLink size={14} aria-hidden="true" />
              在聊天中打开
            </button>
          }
        >
          {!ctxDrawer.rows ? (
            <LoadingState />
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
              {ctxDrawer.rows.map((m) => {
                const isTarget = m.id === ctxDrawer.hit.id;
                return (
                  <div
                    key={m.id}
                    class={isTarget ? 'flash' : ''}
                    style={{
                      padding: '10px 12px',
                      borderRadius: '12px',
                      background: isTarget ? 'var(--jade-tint)' : 'var(--paper)',
                    }}
                  >
                    <div style={{ display: 'flex', justifyContent: 'space-between', marginBottom: '3px' }}>
                      <strong style={{ fontSize: 'var(--fs-meta)' }}>{m.outgoing ? '我' : m.sender_name}</strong>
                      <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>{fmtShortDate(m.sent_ts)}</span>
                    </div>
                    <div class="msg-text" style={{ fontSize: 'var(--fs-small)' }}>
                      {isTarget ? <HighlightText text={m.text} query={urlQ} /> : m.text || '[媒体消息]'}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </Drawer>
      )}

      {/* Same Image Drawer */}
      {sameImgDrawer && (
        <Drawer
          title="相同图片出现位置"
          subtitle={`SHA-256 ${sameImgDrawer.sha256.slice(0, 12)}…`}
          onClose={() => setSameImgDrawer(null)}
        >
          {!sameImgDrawer.refs ? (
            <LoadingState />
          ) : sameImgDrawer.refs.length === 0 ? (
            <EmptyState text="暂无记录" />
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '8px' }}>
              {sameImgDrawer.refs.map((r, i) => (
                <button
                  key={i}
                  type="button"
                  class="room-item"
                  style={{ background: 'var(--paper)' }}
                  onClick={() => {
                    setSameImgDrawer(null);
                    if (r.kind === 'message' && r.room_id) {
                      navigate(`/chat/${encodeURIComponent(r.room_id)}?around=${r.id}`);
                    } else {
                      navigate('/moments');
                    }
                  }}
                >
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div style={{ fontWeight: 550 }}>{r.room_title || '朋友圈'}</div>
                    <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                      {r.sender_name} · {fmtFullDateTime(r.ts)}
                    </div>
                  </div>
                  <span class={`chip ${r.role === 'original' ? 'jade' : ''}`}>
                    {r.role === 'original' ? '原图' : r.role === 'moment' ? '朋友圈' : '转发'}
                  </span>
                </button>
              ))}
            </div>
          )}
        </Drawer>
      )}
    </div>
  );
}
