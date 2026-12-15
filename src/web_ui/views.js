/* wx-db Secondary Views: Search, Moments, Articles, Ledger, Archive, Login */

/* ===================== SEARCH VIEW ===================== */
const SEARCH_KINDS = [
  ['', '全部'],
  ['body', '正文'],
  ['ocr', '图片文字'],
  ['voice', '语音转写'],
  ['forward', '合并转发'],
];

const KIND_BADGE = {
  body: ['正文', '#EFEFEC', '#3A3A37'],
  ocr: ['图片文字', '#E3EDF7', '#1D4F86'],
  voice: ['语音转写', '#F6EBD8', '#7A4A00'],
  forward: ['合并转发', '#ECE7F3', '#4F3A78'],
};

const ARTICLE_STATE_META = {
  complete: ['已离线', '#E3F0E8', '#0A6B44'],
  partial: ['部分图片', '#F6EBD8', '#7A4A00'],
  pending: ['待抓取', '#EFEFEC', '#3A3A37'],
  blocked: ['被验证拦截', '#FBE4E1', '#8F1D12'],
  deleted: ['原文已删除', '#E4E4DF', '#3A3A37'],
};

function renderSearchView() {
  const s = STATE.search;
  const st = STATE.status || {};
  const msgTotal = s.msgRes ? s.msgRes.total : '—';
  const momTotal = s.momentRes ? s.momentRes.total : '—';
  const artTotal = s.articleRes ? s.articleRes.total : '—';
  const sortLabel = s.sort === 0 || s.sameImage ? '按时间倒序' : '按相关度';

  let resultsHtml = '';
  if (s.loading) {
    resultsHtml = `<div style="display:flex;flex-direction:column;gap:14px;padding:12px 18px">
      <span class="sk" style="width:140px;height:14px"></span>
      <span class="sk" style="width:100%;height:74px;border-radius:16px"></span>
      <span class="sk" style="width:100%;height:74px;border-radius:16px"></span>
    </div>`;
  } else if (s.scope === 0) {
    const res = s.msgRes;
    if (!res) {
      resultsHtml = `<p style="margin:12px 18px;font-size:14px;color:var(--muted)">输入关键词，或在右侧选择会话 / 发送人 / 时间范围开始筛选。</p>`;
    } else {
      const hits = res.hits || [];
      resultsHtml = `<p style="margin:0 0 6px 18px;font-size:13px;color:var(--muted)"><span class="mono" style="color:var(--ink)">${Number(res.total || 0).toLocaleString('en-US')}</span> 条消息 · ${sortLabel}${s.room ? ` · <button type="button" class="small-btn" style="height:24px;padding:0 8px;font-size:11.5px" data-action="search-facet" data-room="">清除会话筛选 ×</button>` : ''}</p>
        ${hits.map((h, i) => {
          const roomName = h.room_title || h.room_id;
          const senderName = h.sender_name || h.sender;
          const snips = h.snippets || [];
          const primaryKind = snips[0] ? snips[0].kind : 'body';
          const kb = KIND_BADGE[primaryKind] || KIND_BADGE.body;
          const anim = i < 10 ? `animation-delay:${i * 45}ms` : '';
          return `<button type="button" class="hit ${i < 10 ? 'rise' : ''}" style="${anim}" data-action="jump-msg" data-id="${Number(h.id)}">
            ${avatarHtml(h.room_avatar || h.sender_avatar, roomName, 40, 12)}
            <div style="flex:1;min-width:0;display:flex;flex-direction:column;gap:6px">
              <div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px;font-size:12.5px;color:var(--muted)">
                <span style="font-weight:600;color:var(--ink)">${esc(roomName)}</span>
                <span>${esc(senderName)}</span>
                <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtTs(h.sent_ts))}</span>
                <span class="kind-pill" style="background:${kb[1]};color:${kb[2]}">${kb[0]}</span>
                ${h.recalled ? '<span class="kind-pill" style="background:var(--warn-bg);color:var(--warn-ink)">已撤回</span>' : ''}
              </div>
              ${snips.map(sn => `<p style="margin:0;font-size:15px;line-height:1.7;color:var(--ink-body);word-break:break-word">${renderMarked(sn.text || '', sn.spans)}</p>`).join('') || '<p style="margin:0;font-size:14px;color:var(--muted)">[附件消息]</p>'}
            </div>
            <span class="ctx" style="align-self:center;display:flex;align-items:center;gap:4px;font-size:12.5px;color:var(--accent);white-space:nowrap">上下文${ICONS.arrowR}</span>
          </button>`;
        }).join('') || '<p style="margin:18px;font-size:14px;color:var(--muted)">没有匹配的消息。</p>'}
        ${res.total > hits.length ? `<button type="button" class="small-btn" data-action="search-more" style="align-self:flex-start;margin:10px 0 0 18px;height:40px;padding:0 16px">再显示 30 条</button>` : ''}`;
    }
  } else if (s.scope === 1) {
    const res = s.momentRes;
    const hits = res ? (res.hits || []) : [];
    resultsHtml = !res
      ? `<p style="margin:12px 18px;font-size:14px;color:var(--muted)">输入关键词检索朋友圈正文、地点与评论。</p>`
      : `<p style="margin:0 0 6px 18px;font-size:13px;color:var(--muted)"><span class="mono" style="color:var(--ink)">${Number(res.total || 0)}</span> 条朋友圈</p>
        ${hits.map((m, i) => `
          <button type="button" class="hit ${i < 10 ? 'rise' : ''}" style="${i < 10 ? `animation-delay:${i * 45}ms` : ''}" data-action="nav" data-route="moments">
            ${avatarHtml(m.author_avatar, m.author_name || m.author, 40, 12)}
            <div style="flex:1;min-width:0;display:flex;flex-direction:column;gap:6px">
              <div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px;font-size:12.5px;color:var(--muted)">
                <span style="font-weight:600;color:var(--ink)">${esc(m.author_name || m.author)}</span>
                <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtTs(m.posted_ts))}</span>
                ${m.location ? `<span>${esc(m.location)}</span>` : ''}
              </div>
              <p style="margin:0;font-size:15px;line-height:1.7;color:var(--ink-body)">${renderWeChatEmoji(esc(m.text || m.link_title || ''))}</p>
            </div>
          </button>
        `).join('') || '<p style="margin:18px;font-size:14px;color:var(--muted)">没有匹配的朋友圈。</p>'}`;
  } else {
    const res = s.articleRes;
    const hits = res ? (res.hits || []) : [];
    resultsHtml = !res
      ? `<p style="margin:12px 18px;font-size:14px;color:var(--muted)">输入关键词检索已归档公众号文章。</p>`
      : `<p style="margin:0 0 6px 18px;font-size:13px;color:var(--muted)"><span class="mono" style="color:var(--ink)">${Number(res.total || 0)}</span> 篇文章</p>
        ${hits.map((a, i) => {
          const sm = ARTICLE_STATE_META[a.capture_state] || ARTICLE_STATE_META.pending;
          return `<button type="button" class="hit ${i < 10 ? 'rise' : ''}" style="${i < 10 ? `animation-delay:${i * 45}ms` : ''}" data-action="open-article-from-search" data-id="${Number(a.id)}">
            <div style="flex:1;min-width:0;display:flex;flex-direction:column;gap:6px">
              <div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px;font-size:12.5px;color:var(--muted)">
                <span style="font-weight:600;color:var(--ink)">${esc(a.publisher_name || a.publisher_id)}</span>
                <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtDate(a.published_ts))}</span>
                <span class="kind-pill" style="background:${sm[1]};color:${sm[2]}">${sm[0]}</span>
              </div>
              <span class="serif" style="font-size:18px;font-weight:600;line-height:1.5">${esc(a.title || a.canonical_key)}</span>
              ${(a.snippets || []).map(sn => `<p style="margin:0;font-size:14px;line-height:1.7;color:var(--ink-sub)">${renderMarked(sn.text || '', sn.spans)}</p>`).join('')}
            </div>
          </button>`;
        }).join('') || '<p style="margin:18px;font-size:14px;color:var(--muted)">没有匹配的文章。</p>'}`;
  }

  // Facets for right sidebar
  const facets = s.msgRes ? Object.entries(s.msgRes.facets || {}).sort((a, b) => b[1] - a[1]).slice(0, 8) : [];
  const facetMax = facets.length ? Math.max(1, facets[0][1]) : 1;
  const facetTitles = (s.msgRes && s.msgRes.facet_titles) || {};

  return `<div class="shell">
    ${renderNavRail('search')}
    <main class="main-scroll">
      <div class="page-wrap">
        <header style="display:flex;flex-wrap:wrap;align-items:flex-end;justify-content:space-between;gap:12px 24px">
          <div style="display:flex;flex-direction:column;gap:8px">
            <h1 class="serif" style="margin:0;font-size:34px;font-weight:600;letter-spacing:.02em">检索</h1>
            <p style="margin:0;font-size:14px;color:var(--muted)">消息正文、图片文字、语音转写与合并转发，一处查找。</p>
          </div>
          <span class="mono" style="font-size:12px;color:var(--muted-2)">${st.last_message_ts ? `索引更新于 ${fmtClock(st.last_message_ts)}` : '本地索引'} · 混合中文分词</span>
        </header>

        <div class="search-field">
          ${ICONS.search}
          <label class="sr" for="searchQInput">检索词</label>
          <input id="searchQInput" type="text" value="${esc(s.q)}" placeholder="输入关键词，或留空按右侧发送人/会话筛选…" autocomplete="off" style="flex:1;min-width:0;border:0;outline:0;background:transparent;font-size:18px;color:var(--ink)">
          ${s.exclude ? `<button type="button" data-action="search-clear-exclude" title="清除排除词" style="display:flex;align-items:center;gap:6px;padding:0 10px;height:32px;border:0;border-radius:10px;background:var(--surface-soft);font-size:12.5px;color:var(--ink-sub);cursor:pointer">排除：<span style="text-decoration:line-through">${esc(s.exclude)}</span> ×</button>` : ''}
          <button type="button" class="btn-dark" data-action="run-search" style="height:46px;padding:0 22px;border-radius:15px">搜索</button>
        </div>

        <div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:12px">
          ${renderSegTrack({
            items: [
              { label: '消息', count: msgTotal },
              { label: '朋友圈', count: momTotal },
              { label: '文章', count: artTotal },
            ],
            activeIdx: s.scope,
            flip: s.scopeFlip,
            lg: true,
            action: 'search-scope',
            ariaLabel: '检索范围',
            widthStyle: 'width:420px;max-width:100%',
          })}
          ${renderSegTrack({
            items: [{ label: '按时间' }, { label: '按相关度' }],
            activeIdx: s.sameImage ? 0 : s.sort,
            flip: s.sortFlip,
            lg: true,
            action: 'search-sort',
            ariaLabel: '排序',
            widthStyle: 'width:200px',
          })}
        </div>

        <div style="display:flex;flex-wrap:wrap;align-items:flex-start;gap:36px">
          <section aria-label="检索结果" style="flex:999 1 520px;min-width:0;display:flex;flex-direction:column;gap:4px">
            ${resultsHtml}
          </section>

          ${s.scope === 0 ? `<aside aria-label="筛选" style="flex:1 1 260px;max-width:320px;display:flex;flex-direction:column;gap:26px">
            <div style="display:flex;flex-direction:column;gap:10px">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">内容类型</span>
              <div role="radiogroup" aria-label="内容类型" class="seg-track vert">
                <span aria-hidden="true" class="lens ${s.kindFlip ? 'lens-va' : 'lens-vb'}" style="left:4px;right:4px;top:4px;height:40px;transform:translateY(${s.kind * 100}%)"></span>
                ${SEARCH_KINDS.map((k, i) => `
                  <button type="button" role="radio" class="vseg" aria-checked="${i === s.kind ? 'true' : 'false'}" data-action="search-kind" data-idx="${i}">
                    <span>${k[1]}</span>
                  </button>
                `).join('')}
              </div>
            </div>

            ${facets.length ? `
              <div style="display:flex;flex-direction:column;gap:6px">
                <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2);margin-bottom:4px">会话</span>
                ${facets.map(([rid, cnt]) => {
                  const pct = Math.max(6, Math.round((cnt / facetMax) * 100));
                  return `<button type="button" class="facet ${s.room === rid ? 'on' : ''}" data-action="search-facet" data-room="${esc(s.room === rid ? '' : rid)}">
                    <span style="display:flex;justify-content:space-between;gap:8px;font-size:13.5px;color:var(--ink)">
                      <span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(facetTitles[rid] || rid)}</span>
                      <span class="mono" style="font-size:12px;color:var(--muted)">${cnt}</span>
                    </span>
                    <span style="height:3px;border-radius:2px;background:var(--ring);overflow:hidden"><span class="fbar" style="width:${pct}%"></span></span>
                  </button>`;
                }).join('')}
              </div>
            ` : ''}

            <div style="display:flex;flex-direction:column;gap:10px">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">发送人与时间</span>
              <div style="position:relative;display:flex;flex-direction:column;gap:6px;font-size:12px;color:var(--muted)">
                <label for="searchSenderInput">发送人（支持拼音）</label>
                <div style="display:flex;gap:6px">
                  <input id="searchSenderInput" type="text" value="${esc(s.senderLabel)}" placeholder="如 chenyz" autocomplete="off" style="flex:1;min-width:0;height:42px;padding:0 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:14px;color:var(--ink);outline:0">
                  ${s.sender ? `<button type="button" class="small-btn" style="height:42px" data-action="search-clear-sender">清除</button>` : ''}
                </div>
                <div id="senderAcMenu" class="ac-menu" hidden></div>
              </div>
              <div style="display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:8px">
                <label style="display:flex;flex-direction:column;gap:6px;font-size:12px;color:var(--muted)">起
                  <input id="searchAfterInput" type="text" value="${esc(s.after)}" placeholder="2026.01.01" class="mono" style="height:42px;padding:0 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;color:var(--ink);outline:0;min-width:0">
                </label>
                <label style="display:flex;flex-direction:column;gap:6px;font-size:12px;color:var(--muted)">止
                  <input id="searchBeforeInput" type="text" value="${esc(s.before)}" placeholder="今天" style="height:42px;padding:0 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;color:var(--ink);outline:0;min-width:0">
                </label>
              </div>
              <label style="display:flex;flex-direction:column;gap:6px;font-size:12px;color:var(--muted)">排除词
                <input id="searchExcludeInput" type="text" value="${esc(s.exclude)}" placeholder="空格分隔要排除的词" style="height:42px;padding:0 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13.5px;color:var(--ink);outline:0">
              </label>
            </div>

            <div style="display:flex;flex-direction:column;gap:2px">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2);margin-bottom:6px">选项</span>
              <label class="check-row"><input id="searchHasImage" type="checkbox" ${s.hasImage ? 'checked' : ''}>仅含图片的消息</label>
              <label class="check-row"><input id="searchSameImage" type="checkbox" ${s.sameImage ? 'checked' : ''}>所有词须出现在同一张图里</label>
              <span style="padding-left:27px;font-size:11.5px;line-height:1.5;color:var(--muted-2)">同图匹配仅按时间排序</span>
            </div>
          </aside>` : ''}
        </div>
      </div>
    </main>
  </div>`;
}

async function runGlobalSearch() {
  const s = STATE.search;
  const q = s.q.trim();
  const hasFilter = !!(s.room || s.sender || s.after || s.before || s.kind > 0 || s.hasImage || s.sameImage);
  if (!q && !hasFilter && s.scope === 0) {
    s.msgRes = null;
    renderApp();
    return;
  }
  s.loading = true;
  renderApp();

  try {
    const mp = new URLSearchParams({ limit: String(s.limit) });
    if (q) mp.set('q', q);
    if (s.room) mp.set('room', s.room);
    if (s.sender) mp.set('sender', s.sender);
    const afterTs = parseDateInput(s.after, false);
    const beforeTs = parseDateInput(s.before, true);
    if (afterTs) mp.set('after', String(afterTs));
    if (beforeTs) mp.set('before', String(beforeTs));
    const kindVal = SEARCH_KINDS[s.kind][0];
    if (kindVal) mp.set('kind', kindVal);
    if (s.hasImage) mp.set('has_image', 'true');
    if (s.sameImage) mp.set('same_image', 'true');
    if (s.exclude.trim()) mp.set('exclude', s.exclude.trim());
    if (s.sort === 1 && !s.sameImage) mp.set('relevance', 'true');

    const tasks = [
      (q || hasFilter) ? apiJson('/api/search?' + mp).catch(() => ({ total: 0, hits: [], facets: {}, facet_titles: {} })) : Promise.resolve(null),
      q ? apiJson('/api/moments/search?' + new URLSearchParams({ q, limit: '30' })).catch(() => ({ total: 0, hits: [] })) : Promise.resolve(null),
      apiJson('/api/articles/search?' + new URLSearchParams({ q, limit: '30', relevance: s.sort === 1 ? 'true' : 'false' })).catch(() => ({ total: 0, hits: [] })),
    ];
    const [mRes, momRes, artRes] = await Promise.all(tasks);
    s.msgRes = mRes;
    s.momentRes = momRes;
    s.articleRes = artRes;
    s.lastQ = q;
    if (q) {
      const meta = [SEARCH_KINDS[s.kind][1], s.senderLabel || '', mRes ? `${mRes.total} 条` : ''].filter(Boolean).join(' · ');
      saveRecentSearch({ q, kind: s.kind, room: s.room, sender: s.sender, senderLabel: s.senderLabel, sameImage: s.sameImage, hasImage: s.hasImage, exclude: s.exclude, meta });
    }
  } finally {
    s.loading = false;
    renderApp();
  }
}

/* ===================== MOMENTS VIEW ===================== */
function renderMomentArticle(m, idx, showYear) {
  const disp = m.author_name || m.author;
  const isMe = STATE.status && m.author === STATE.status.account;
  const media = parseJsonArr(m.media_json).filter(it => safeSha256(it.blob_sha256 || it.sha256));
  let mediaHtml = '';
  if (media.length === 1) {
    const sha = safeSha256(media[0].blob_sha256 || media[0].sha256);
    const url = '/blob/' + sha;
    mediaHtml = media[0].kind === 'video'
      ? `<video class="msg-video" controls src="${url}"></video>`
      : `<button type="button" class="tile" data-action="lightbox" data-url="${url}" style="width:320px;max-width:100%;aspect-ratio:4/3"><img src="${url}" loading="lazy" alt="朋友圈图片"></button>`;
  } else if (media.length > 1) {
    mediaHtml = `<div style="display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:6px;max-width:420px">${media.map(it => {
      const sha = safeSha256(it.blob_sha256 || it.sha256);
      const url = '/blob/' + sha;
      if (it.kind === 'video') return `<video style="width:100%;aspect-ratio:1/1;border-radius:12px;object-fit:cover;background:#111110" controls src="${url}"></video>`;
      return `<button type="button" class="tile" data-action="lightbox" data-url="${url}"><img src="${url}" loading="lazy" alt="朋友圈图片"></button>`;
    }).join('')}</div>`;
  }
  const safeUrl = safeHttpUrl(m.link_url);
  const linkHtml = (m.link_title || safeUrl) ? `
    <${safeUrl ? `a href="${esc(safeUrl)}" target="_blank" rel="noopener noreferrer"` : 'div'} class="sheen" style="display:flex;align-items:center;gap:14px;max-width:460px;padding:12px;border-radius:14px;background:var(--surface-hover);color:var(--ink)">
      <span aria-hidden="true" style="flex:0 0 44px;width:44px;height:44px;border-radius:10px;background:#E1E0D9;display:flex;align-items:center;justify-content:center;color:var(--muted)">${ICONS.extLink}</span>
      <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:3px">
        <span class="serif" style="font-size:14.5px;font-weight:600;line-height:1.45;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(m.link_title || safeUrl)}</span>
        ${safeUrl ? `<span class="mono" style="font-size:11px;color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(safeUrl)}</span>` : ''}
      </span>
    </${safeUrl ? 'a' : 'div'}>` : '';

  const likes = m.like_names || [];
  const cmts = m.comments_resolved || [];
  const socialHtml = (likes.length || cmts.length) ? `
    <div style="display:flex;flex-direction:column;gap:8px;padding:12px 14px;border-radius:14px;background:var(--surface-hover);font-size:13.5px;line-height:1.6">
      ${likes.length ? `<span style="display:flex;align-items:flex-start;gap:8px;color:var(--ink-body)"><span style="flex:0 0 15px;margin-top:3px;color:var(--ink-sub)">${ICONS.heart}</span><span>${esc(likes.join('、'))}</span></span>` : ''}
      ${likes.length && cmts.length ? '<div style="height:1px;background:#E2E2DD"></div>' : ''}
      ${cmts.map(c => `<span><strong style="font-weight:600">${esc(c.name)}</strong>${c.reply_to_name ? ` 回复 <strong style="font-weight:600">${esc(c.reply_to_name)}</strong>` : ''}：${renderWeChatEmoji(esc(c.content || ''))}</span>`).join('')}
    </div>` : '';

  const yrHtml = showYear ? `<div class="rise" style="display:flex;align-items:center;gap:16px;padding:34px 0 6px"><span class="serif" style="font-size:30px;font-weight:600;letter-spacing:.02em">${showYear}</span><span style="flex:1;height:1px;background:#E2E2DD"></span></div>` : '';
  return `${yrHtml}<article class="${idx < 8 ? 'rise' : ''}" style="display:flex;gap:16px;padding:26px 0;border-bottom:1px solid var(--line-soft);${idx < 8 ? `animation-delay:${idx * 55}ms` : ''}">
    ${avatarHtml(m.author_avatar, disp, 44, 14, isMe)}
    <div style="flex:1;min-width:0;display:flex;flex-direction:column;gap:12px">
      <span style="font-size:14px;font-weight:600;color:${isMe ? 'var(--accent)' : 'var(--ink)'}">${esc(isMe ? '我' : disp)}</span>
      ${m.text ? `<p style="margin:0;font-size:15.5px;line-height:1.8;color:var(--ink-body);white-space:pre-wrap;word-break:break-word">${renderWeChatEmoji(esc(m.text))}</p>` : ''}
      ${mediaHtml}${linkHtml}
      ${m.location ? `<span style="display:flex;align-items:center;gap:6px;font-size:12.5px;color:var(--ink-sub)">${ICONS.pinLoc}${esc(m.location)}</span>` : ''}
      <span class="mono" style="font-size:11.5px;color:var(--muted-2)">${esc(fmtTs(m.posted_ts))}</span>
      ${socialHtml}
    </div>
  </article>`;
}

function renderMomentsView() {
  const mv = STATE.moments;
  const totalCount = STATE.status ? STATE.status.moments : mv.rows.length;
  const activeRows = mv.searchRes ? (mv.searchRes.hits || []) : mv.rows;
  let lastYear = null;
  const feedHtml = activeRows.map((m, i) => {
    const yr = m.posted_ts ? new Date(m.posted_ts * 1000).getFullYear() : null;
    const showYr = (lastYear !== null && yr && yr !== lastYear) ? String(yr) : '';
    if (yr) lastYear = yr;
    return renderMomentArticle(m, i, showYr);
  }).join('');
  const earliest = mv.rows.length ? fmtDate(mv.rows[mv.rows.length - 1].posted_ts) : '';

  return `<div class="shell">
    ${renderNavRail('moments')}
    <main style="position:relative;flex:1 1 0%;min-width:0;height:100vh">
      <div id="momentsScroll" style="height:100%;overflow-y:auto">
        <div class="page-wrap narrow">
          <header style="display:flex;flex-wrap:wrap;align-items:flex-end;justify-content:space-between;gap:16px;padding-bottom:22px;border-bottom:1px solid var(--line)">
            <div style="display:flex;flex-direction:column;gap:8px">
              <h1 class="serif" style="margin:0;font-size:34px;font-weight:600;letter-spacing:.02em">朋友圈</h1>
              <p style="margin:0;font-size:14px;color:var(--muted)">${Number(totalCount || 0).toLocaleString('en-US')} 条动态，图片与视频均已离线保存。</p>
            </div>
            <div style="display:flex;align-items:center;gap:8px">
              <label class="search-box" style="width:220px;max-width:100%">
                ${ICONS.searchSm}
                <span class="sr">搜索朋友圈</span>
                <input id="momentsQInput" type="text" value="${esc(mv.q)}" placeholder="文字、地点或评论" autocomplete="off">
              </label>
              <button type="button" class="btn-soft" data-action="open-moment-notifs" style="padding:0 10px 0 12px">
                ${ICONS.heart}赞与评论<span class="mono" style="min-width:22px;height:22px;padding:0 6px;border-radius:11px;display:inline-flex;align-items:center;justify-content:center;background:var(--ink);color:var(--bg);font-size:11px">${mv.notifs.length}</span>
              </button>
            </div>
          </header>

          ${mv.searchRes ? `
            <div style="display:flex;align-items:center;justify-content:space-between;padding:14px 0;border-bottom:1px solid var(--line-soft);font-size:13px;color:var(--muted)">
              <span>搜索「${esc(mv.q)}」命中 <strong class="mono" style="color:var(--ink)">${mv.searchRes.total}</strong> 条</span>
              <button type="button" class="small-btn" data-action="clear-moments-search">返回时间线</button>
            </div>
          ` : ''}

          ${feedHtml || (!mv.loading ? '<p style="margin:48px 0;text-align:center;font-size:14px;color:var(--muted)">暂无朋友圈记录。</p>' : '')}

          ${mv.loading ? `
            <div aria-hidden="true" style="display:flex;gap:16px;padding:26px 0">
              <span class="sk" style="flex:0 0 44px;width:44px;height:44px;border-radius:14px"></span>
              <div style="flex:1;display:flex;flex-direction:column;gap:12px">
                <span class="sk" style="width:72px;height:12px"></span>
                <span class="sk" style="width:88%;height:12px"></span>
                <span class="sk" style="width:56%;height:12px"></span>
              </div>
            </div>
          ` : (!mv.searchRes && mv.hasMore && mv.rows.length ? `
            <button type="button" data-action="load-more-moments" style="margin:26px auto 0;height:40px;padding:0 18px;border:0;border-radius:12px;background:var(--surface-hover);color:var(--ink-sub);font-size:13px;cursor:pointer">载入更早的动态</button>
          ` : (!mv.searchRes && mv.rows.length ? `
            <div class="rise" style="display:flex;flex-direction:column;align-items:center;gap:16px;padding:48px 0 12px">
              <div style="display:flex;align-items:center;gap:14px;width:100%"><span style="flex:1;height:1px;background:#E2E2DD"></span><span class="mono" style="font-size:11.5px;color:var(--muted)">${esc(earliest)}</span><span style="flex:1;height:1px;background:#E2E2DD"></span></div>
              <p class="serif" style="margin:0;font-size:16px;color:var(--ink-sub)">这是最早的一条。已显示全部 ${mv.rows.length} 条动态。</p>
              <button type="button" class="small-btn" data-action="moments-top" style="height:40px;padding:0 16px">回到最新</button>
            </div>
          ` : ''))}
        </div>
      </div>

      ${mv.showTop ? `<button type="button" class="top-btn" data-action="moments-top" aria-label="回到最新">${ICONS.up}</button>` : ''}

      ${mv.notifOpen ? `
        <button type="button" class="scrim" aria-label="关闭赞与评论" data-action="close-moment-notifs" style="position:absolute;inset:0;z-index:20;border:0;background:rgba(17,17,16,.14);cursor:default"></button>
        <aside class="drawer-in" aria-label="赞与评论" style="position:absolute;top:12px;right:12px;bottom:12px;z-index:30;width:380px;max-width:calc(100% - 24px);display:flex;flex-direction:column;border-radius:22px;background:var(--surface);box-shadow:0 0 0 1px var(--ring),0 30px 60px -30px rgba(17,17,16,.45);overflow:hidden">
          <div style="display:flex;align-items:center;gap:10px;padding:16px 12px 10px 20px">
            <h2 style="margin:0;font-size:16px;font-weight:600">赞与评论</h2>
            <span class="mono" style="font-size:11.5px;color:var(--muted-2)">${mv.notifs.length} 条</span>
            <button type="button" class="icon-btn" aria-label="关闭" data-action="close-moment-notifs" style="margin-left:auto">${ICONS.close}</button>
          </div>
          <div style="flex:1;min-height:0;overflow-y:auto;display:flex;flex-direction:column;gap:2px;padding:0 8px 14px">
            ${mv.notifs.map(n => {
              const who = n.from_nick || n.from_user || '好友';
              return `<div style="display:flex;gap:12px;padding:12px;border-radius:14px">
                ${avatarHtml(null, who, 36, 11)}
                <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:4px;font-size:13px;line-height:1.55;color:var(--ink-body)">
                  <span><strong>${esc(who)}</strong> ${n.content ? '评论了你' : '赞了你'}</span>
                  ${n.content ? `<span style="color:var(--ink-sub)">${renderWeChatEmoji(esc(n.content))}</span>` : ''}
                  <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtTs(n.ts))}</span>
                </span>
              </div>`;
            }).join('') || '<p style="padding:24px;text-align:center;font-size:13px;color:var(--muted)">暂无互动通知</p>'}
          </div>
        </aside>
      ` : ''}
    </main>
  </div>`;
}

async function loadMoments(beforeTs) {
  const mv = STATE.moments;
  if (mv.loading) return;
  mv.loading = true;
  renderApp();
  try {
    const params = new URLSearchParams({ limit: '40' });
    if (beforeTs) params.set('before_ts', String(beforeTs));
    const [rows, notifs] = await Promise.all([
      apiJson('/api/moments?' + params),
      beforeTs ? Promise.resolve(mv.notifs) : apiJson('/api/moment-notifications').catch(() => []),
    ]);
    mv.rows = beforeTs ? mv.rows.concat(rows) : rows;
    mv.notifs = notifs || [];
    mv.hasMore = rows.length >= 40;
  } finally {
    mv.loading = false;
    renderApp();
  }
}

/* ===================== ARTICLES VIEW ===================== */
const ARTICLE_NOTICES = {
  blocked: ['正文被验证页拦截', '用浏览器打开原文并另存为 .mhtml，再拖到左下角的区域，即可离线补全正文与图片。'],
  partial: ['部分图片未能保存', '部分外链图片地址已失效，正文与其余图片已完整离线保存。'],
  deleted: ['原文已被发布者删除', '档案中保留了标题与推送记录。删除发生在首次抓取之前，因此没有正文。'],
  pending: ['正在排队抓取', '下一次文章抓取任务运行时会自动保存正文与图片，也可直接拖入 .mhtml 手工补全。'],
};

function filteredArticles() {
  const av = STATE.articles;
  return av.list.filter(a => {
    if (av.filter === 1) return a.capture_state === 'complete';
    if (av.filter === 2) return a.capture_state !== 'complete';
    return true;
  });
}

function renderArticlesView() {
  const av = STATE.articles;
  const st = STATE.status || {};
  const items = filteredArticles();
  const cur = av.current;
  const curMeta = cur ? (ARTICLE_STATE_META[cur.capture_state] || ARTICLE_STATE_META.pending) : null;
  const notice = cur ? ARTICLE_NOTICES[cur.capture_state] : null;
  const curTags = cur ? parseJsonArr(cur.tags_json) : [];
  const origUrl = cur ? safeHttpUrl(cur.canonical_url) : '';
  const shortTitle = cur ? ((cur.title || cur.canonical_key).length > 18 ? (cur.title || cur.canonical_key).slice(0, 18) + '…' : (cur.title || cur.canonical_key)) : '';

  return `<div class="shell ${av.detailMobile ? 'in-detail' : ''}">
    ${renderNavRail('articles')}
    <section aria-label="文章列表" class="list-pane wide">
      <header style="display:flex;flex-direction:column;gap:14px;padding:22px 20px 12px">
        <div style="display:flex;align-items:baseline;justify-content:space-between;gap:12px">
          <h1 class="serif" style="margin:0;font-size:26px;font-weight:600;letter-spacing:.02em">文章</h1>
          <span class="mono" style="font-size:12px;color:var(--muted-2)">${Number(st.articles_total ?? av.list.length).toLocaleString('en-US')} 篇${st.articles_pending ? ` · ${st.articles_pending} 待抓取` : ''}</span>
        </div>
        <label class="search-box">
          ${ICONS.searchSm}
          <span class="sr">搜索文章</span>
          <input id="articlesQInput" type="text" value="${esc(av.q)}" placeholder="标题、正文或公众号" autocomplete="off">
        </label>
        ${renderSegTrack({
          items: [{ label: '全部' }, { label: '已离线' }, { label: '待处理' }],
          activeIdx: av.filter,
          flip: av.filterFlip,
          action: 'article-filter',
          ariaLabel: '保存状态',
        })}
      </header>
      <div role="list" style="flex:1;min-height:0;overflow-y:auto;display:flex;flex-direction:column;gap:2px;padding:2px 10px 10px">
        ${items.map(a => {
          const on = a.id === av.selectedId;
          const sm = ARTICLE_STATE_META[a.capture_state] || ARTICLE_STATE_META.pending;
          return `<button type="button" role="listitem" class="art-row ${on ? 'on' : ''}" data-action="open-article" data-id="${Number(a.id)}" style="display:flex;flex-direction:column;gap:8px;padding:14px">
            <span class="serif" style="font-size:15px;font-weight:600;line-height:1.5;color:var(--ink)">${esc(a.title || a.canonical_key)}</span>
            <span style="display:flex;align-items:center;gap:8px;font-size:12px;color:var(--muted)">
              <span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(a.publisher_name || a.publisher_id)} · <span class="mono" style="font-size:11px">${esc(fmtDate(a.published_ts))}</span></span>
              <span style="flex:0 0 auto;padding:2px 8px;border-radius:7px;font-size:11px;font-weight:500;background:${sm[1]};color:${sm[2]}">${sm[0]}</span>
            </span>
          </button>`;
        }).join('') || '<div style="padding:28px 16px;text-align:center;font-size:13px;color:var(--muted-2)">暂无文章</div>'}
      </div>
      <div style="padding:10px 14px 16px">
        <button type="button" id="mhtmlDropZone" class="drop" data-action="pick-mhtml">
          <span class="drop-icon" aria-hidden="true" style="flex:0 0 36px;width:36px;height:36px;border-radius:11px;display:flex;align-items:center;justify-content:center;background:var(--ink);color:var(--bg)">${ICONS.upload}</span>
          <span style="display:flex;flex-direction:column;gap:3px">
            <span style="font-size:13.5px;font-weight:500;color:var(--ink)">拖入 .mhtml 补全文章</span>
            <span style="font-size:11.5px;color:var(--muted)">适用于被验证页拦截的推送</span>
          </span>
        </button>
      </div>
    </section>

    <section aria-label="阅读" class="detail-pane">
      ${cur ? `
        <header style="flex:0 0 auto;height:64px;display:flex;align-items:center;justify-content:space-between;gap:12px;padding:0 16px 0 32px;border-bottom:1px solid var(--line-soft)">
          <div style="display:flex;align-items:center;gap:4px;min-width:0">
            <button type="button" class="icon-btn back-btn" aria-label="返回文章列表" data-action="article-back" style="margin-left:-10px">${ICONS.back}</button>
            <span style="font-size:13px;color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(cur.publisher_name || cur.publisher_id)}<span style="color:#B4B4AD"> / </span><span style="color:var(--ink)">${esc(shortTitle)}</span></span>
          </div>
          <div style="display:flex;align-items:center;gap:2px">
            ${origUrl ? `<a class="icon-btn" href="${esc(origUrl)}" target="_blank" rel="noopener noreferrer" aria-label="打开原文链接" title="打开原文链接">${ICONS.extLink}</a>` : ''}
            <button type="button" class="icon-btn" data-action="edit-article-note" aria-label="添加备注" title="备注">${ICONS.pen}</button>
            <button type="button" class="icon-btn" data-action="edit-article-tag" aria-label="添加标签" title="标签">${ICONS.tag}</button>
            <button type="button" class="icon-btn danger" data-action="purge-article" data-id="${Number(cur.id)}" aria-label="永久清除此文章" title="永久清除">${ICONS.trash}</button>
          </div>
        </header>
        <div style="flex:1;min-height:0;overflow-y:auto">
          <article class="${av.readFlip ? 'read-a' : 'read-b'}" style="max-width:700px;margin:0 auto;padding:48px 36px 80px;display:flex;flex-direction:column;gap:22px">
            <div style="display:flex;flex-direction:column;gap:14px">
              <span style="font-size:12.5px;letter-spacing:.08em;color:var(--muted)">${esc(cur.publisher_name || cur.publisher_id)}</span>
              <h2 class="serif" style="margin:0;font-size:32px;font-weight:700;line-height:1.35;letter-spacing:.01em;text-wrap:balance">${esc(cur.title || cur.canonical_key)}</h2>
              <div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px 14px;font-size:12.5px;color:var(--muted)">
                ${cur.author ? `<span>${esc(cur.author)}</span>` : ''}
                <span class="mono" style="font-size:11.5px">${esc(fmtDate(cur.published_ts))}</span>
                <span style="padding:2px 8px;border-radius:7px;font-size:11px;font-weight:500;background:${curMeta[1]};color:${curMeta[2]}">${curMeta[0]}</span>
              </div>
              ${(cur.note || curTags.length || av.editingNote || av.editingTag) ? `
                <div style="display:flex;flex-wrap:wrap;align-items:center;gap:6px;margin-top:4px">
                  ${cur.note ? `<span style="display:inline-flex;align-items:center;gap:5px;padding:4px 10px;border-radius:8px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:12px;color:var(--ink-sub)">${ICONS.pen}${esc(cur.note)}</span>` : ''}
                  ${curTags.map(tg => `<button type="button" data-action="remove-article-tag" data-id="${Number(cur.id)}" data-tag="${esc(tg)}" style="height:28px;padding:0 10px;border:0;border-radius:8px;background:var(--surface-hover);font-size:12px;color:var(--ink-sub);cursor:pointer">#${esc(tg)} ×</button>`).join('')}
                </div>
              ` : ''}
              ${av.editingNote ? `
                <div style="display:flex;gap:8px;margin-top:4px">
                  <input id="articleNoteInput" type="text" value="${esc(cur.note || '')}" placeholder="输入文章备注（留空清除）" style="flex:1;height:38px;padding:0 12px;border:0;border-radius:10px;background:var(--surface);box-shadow:inset 0 0 0 1.5px var(--ink);font-size:13px;outline:0">
                  <button type="button" class="small-btn dark" style="height:38px" data-action="save-article-note" data-id="${Number(cur.id)}">保存</button>
                  <button type="button" class="small-btn" style="height:38px" data-action="cancel-article-edit">取消</button>
                </div>
              ` : ''}
              ${av.editingTag ? `
                <div style="display:flex;gap:8px;margin-top:4px">
                  <input id="articleTagInput" type="text" placeholder="添加标签" style="flex:1;height:38px;padding:0 12px;border:0;border-radius:10px;background:var(--surface);box-shadow:inset 0 0 0 1.5px var(--ink);font-size:13px;outline:0">
                  <button type="button" class="small-btn dark" style="height:38px" data-action="save-article-tag" data-id="${Number(cur.id)}">添加</button>
                  <button type="button" class="small-btn" style="height:38px" data-action="cancel-article-edit">取消</button>
                </div>
              ` : ''}
            </div>
            <div style="height:1px;background:#E2E2DD"></div>
            <div class="prose serif">${cur.safe_html || ''}</div>
            ${notice ? `
              <div style="display:flex;gap:14px;padding:18px 20px;border-radius:16px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring)">
                <span style="flex:0 0 20px;margin-top:2px;color:var(--ink-sub)">${ICONS.info}</span>
                <div style="display:flex;flex-direction:column;gap:6px">
                  <span style="font-size:14px;font-weight:600">${notice[0]}</span>
                  <span style="font-size:13.5px;line-height:1.7;color:var(--ink-sub)">${notice[1]}</span>
                </div>
              </div>
            ` : ''}
            <div style="margin-top:16px;display:flex;flex-direction:column;gap:12px;padding-top:20px;border-top:1px solid #E2E2DD">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">归档信息</span>
              <div style="display:grid;grid-template-columns:auto 1fr;gap:8px 20px;font-size:12.5px;line-height:1.6">
                <span style="color:var(--muted)">保存于</span>
                <span class="mono" style="font-size:12px">${cur.captured_ms ? fmtTs(Math.floor(cur.captured_ms / 1000)) : '尚未抓取'}${cur.asset_count ? ` · 离线资源 ${cur.asset_count}` : ''}</span>
                <span style="color:var(--muted)">来源</span>
                <span style="display:flex;flex-wrap:wrap;gap:6px">${(cur.refs || []).length ? cur.refs.map(rf => `<button type="button" class="small-btn" style="height:26px;font-size:12px" data-action="jump-msg" data-id="${Number(rf.message_id)}">${esc(rf.room_title)}（${esc(rf.sender_name)}）</button>`).join('') : esc(cur.publisher_name || cur.publisher_id)}</span>
                <span style="color:var(--muted)">标识</span>
                <span class="mono" style="font-size:11.5px;color:var(--muted);word-break:break-all">${esc(cur.canonical_key)}</span>
              </div>
            </div>
          </article>
        </div>
      ` : `<div style="flex:1;display:flex;align-items:center;justify-content:center;color:var(--muted);font-size:14px">选择左侧文章开始离线阅读</div>`}
    </section>
  </div>`;
}

async function loadArticles(q) {
  const av = STATE.articles;
  av.q = q;
  const res = await apiJson('/api/articles/search?' + new URLSearchParams({ q, limit: '200' }));
  av.list = res.hits || [];
  if (av.list.length && (!av.selectedId || !av.list.some(a => a.id === av.selectedId))) {
    await openArticle(av.list[0].id, false);
  } else {
    renderApp();
  }
}

async function openArticle(id, mobileDetail = true) {
  const av = STATE.articles;
  av.selectedId = Number(id);
  av.detailMobile = mobileDetail;
  av.editingNote = false;
  av.editingTag = false;
  av.readFlip = !av.readFlip;
  av.current = await apiJson(`/api/articles/${Number(id)}`);
  renderApp();
}

/* ===================== LEDGER VIEW (STATEMENTS / TRANSFERS / RED PACKETS) ===================== */
const TX_KIND_ZH = {
  expense: '支出',
  income: '收入',
  refund: '退款',
  internal_transfer: '内部划转',
  investment: '理财',
  reversal: '冲正',
};

function settlementStatusChip(st, txKind) {
  if (st === 'confirmed') {
    if (txKind === 'income') return ['已收款', '#E3F0E8', '#0A6B44'];
    if (txKind === 'refund') return ['已退款', '#E3F0E8', '#0A6B44'];
    if (txKind === 'internal_transfer') return ['内部划转', '#EFEFEC', '#3A3A37'];
    return ['已支付', '#EFEFEC', '#3A3A37'];
  }
  if (st === 'pending') return ['处理中', '#F6EBD8', '#7A4A00'];
  if (st === 'unconfirmed') return ['待确认', '#F6EBD8', '#7A4A00'];
  if (st === 'disputed') return ['有争议', '#FBE4E1', '#8F1D12'];
  return ['已失败', '#EFEFEC', '#6B6B66'];
}

function renderLedgerHeader(stmtCount, trCount, rpCount) {
  const lv = STATE.ledger;
  return `<header style="display:flex;flex-wrap:wrap;align-items:flex-end;justify-content:space-between;gap:16px">
    <div style="display:flex;flex-direction:column;gap:8px">
      <h1 class="serif" style="margin:0;font-size:34px;font-weight:600;letter-spacing:.02em">账单</h1>
      <p style="margin:0;font-size:14px;color:var(--muted)">微信支付账单、转账与红包，全部来自本地档案。</p>
    </div>
    <div style="display:flex;flex-wrap:wrap;gap:8px">
      <button type="button" class="btn-soft" data-action="pick-csv">${ICONS.upload}导入账单 CSV</button>
      <a class="btn-dark" href="/api/ledger/export?format=beancount" download="wx-db-ledger.beancount">${ICONS.download}导出 Beancount</a>
    </div>
  </header>
  ${renderSegTrack({
    items: [
      { label: '账单流水', count: stmtCount },
      { label: '转账', count: trCount },
      { label: '红包', count: rpCount },
    ],
    activeIdx: lv.tab,
    flip: lv.tabFlip,
    lg: true,
    action: 'ledger-tab',
    ariaLabel: '账单分类',
    widthStyle: 'width:440px;max-width:100%',
  })}`;
}

function renderLedgerStatementsTab(report, statements) {
  const lv = STATE.ledger;
  if (!lv.data || lv.data.enabled === false) {
    return `<div style="padding:32px;border-radius:18px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--line);color:var(--muted);font-size:14px">当前构建未启用 <span class="mono">ledger</span> 特性。</div>`;
  }
  const confirmed = (report && report.confirmed_settlements) || [];
  const nonConfirmed = (report && report.non_confirmed_settlements) || [];
  const allRows = confirmed.concat(nonConfirmed).sort((a, b) => (b.occurred_at || 0) - (a.occurred_at || 0));

  const currencies = Object.keys((report && report.totals_by_currency) || {});
  if (!currencies.length && allRows.length) {
    allRows.forEach(r => { if (r.amount && !currencies.includes(r.amount.currency)) currencies.push(r.amount.currency); });
  }
  const activeCur = (lv.currency && currencies.includes(lv.currency)) ? lv.currency : (currencies[0] || 'CNY');

  // Collect distinct YYYY-MM months
  const monthsSet = new Set();
  for (const r of allRows) {
    if (r.occurred_at) {
      const d = new Date(r.occurred_at * 1000);
      monthsSet.add(`${d.getFullYear()}-${pad2(d.getMonth() + 1)}`);
    }
  }
  const months = Array.from(monthsSet).sort().reverse();
  const activeMonth = lv.month; // '' means all
  const monthIdx = activeMonth ? months.indexOf(activeMonth) : -1;
  const monthLabel = activeMonth
    ? `${activeMonth.slice(0, 4)} 年 ${Number(activeMonth.slice(5, 7))} 月`
    : '全部月份';

  const q = lv.q.trim().toLowerCase();
  const filtered = allRows.filter(r => {
    if (r.amount && r.amount.currency !== activeCur) return false;
    if (activeMonth && r.occurred_at) {
      const d = new Date(r.occurred_at * 1000);
      if (`${d.getFullYear()}-${pad2(d.getMonth() + 1)}` !== activeMonth) return false;
    }
    if (!q) return true;
    return (r.counterparty || '').toLowerCase().includes(q)
      || (r.description || '').toLowerCase().includes(q)
      || (r.category || '').toLowerCase().includes(q)
      || (r.remark || '').toLowerCase().includes(q);
  });

  // Compute totals for filtered period (or currency summary when all months + no query)
  const scale = (report && report.totals_by_currency && report.totals_by_currency[activeCur])
    ? report.totals_by_currency[activeCur].scale : 2;
  let expMinor = 0, incMinor = 0, refMinor = 0, unconfMinor = 0;
  for (const r of filtered) {
    const m = r.amount ? r.amount.minor : 0;
    if (r.status === 'confirmed') {
      if (r.tx_kind === 'expense') expMinor += m;
      else if (r.tx_kind === 'income') incMinor += m;
      else if (r.tx_kind === 'refund') refMinor += m;
    } else if (r.status === 'pending' || r.status === 'unconfirmed') {
      unconfMinor += m;
    }
  }
  const netMinor = expMinor - refMinor;
  const shown = filtered.slice(0, lv.showLimit);
  const pendingRefunds = (report && report.pending_refund_allocations) || [];
  const candidates = (report && report.match_candidates) || [];
  const issues = (report && report.issues) || [];
  const reviewCount = pendingRefunds.length + candidates.length;
  const ctrlByFile = {};
  for (const sc of ((report && report.statement_controls) || [])) ctrlByFile[sc.file_id] = sc;

  return `<div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:12px">
    <div style="display:flex;flex-wrap:wrap;align-items:center;gap:12px">
      <div style="display:flex;align-items:center;gap:2px;padding:0 2px;border-radius:13px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring)">
        <button type="button" class="icon-btn" style="width:38px;height:38px" data-action="ledger-month" data-dir="prev" aria-label="上个月">${ICONS.back}</button>
        <button type="button" data-action="ledger-month" data-dir="all" style="min-width:106px;height:38px;border:0;background:transparent;font-size:14px;font-weight:500;cursor:pointer" title="点击切换全部月份">${esc(monthLabel)}</button>
        <button type="button" class="icon-btn" style="width:38px;height:38px" data-action="ledger-month" data-dir="next" aria-label="下个月">${ICONS.next}</button>
      </div>
      <div role="radiogroup" aria-label="币种" style="display:flex;gap:4px">
        ${(currencies.length ? currencies : ['CNY']).map(cur => `
          <button type="button" role="radio" aria-checked="${cur === activeCur}" class="mono" data-action="ledger-currency" data-cur="${esc(cur)}" style="height:36px;padding:0 12px;border:0;border-radius:10px;background:${cur === activeCur ? 'var(--ink)' : 'var(--surface-hover)'};color:${cur === activeCur ? 'var(--bg)' : 'var(--ink-sub)'};font-size:12px;cursor:pointer">${esc(cur)}</button>
        `).join('')}
      </div>
    </div>
    <label class="search-box" style="width:260px;max-width:100%">
      ${ICONS.searchSm}
      <span class="sr">搜索账单</span>
      <input id="ledgerQInput" type="text" value="${esc(lv.q)}" placeholder="交易对方、说明或分类" autocomplete="off">
    </label>
  </div>

  <section aria-label="合计" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(190px,100%),1fr));gap:12px">
    <div class="stat rise" style="animation-delay:40ms"><span style="font-size:12.5px;color:var(--muted)">支出</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em">${esc(fmtMinor(expMinor, scale, activeCur))}</span></div>
    <div class="stat rise" style="animation-delay:90ms"><span style="font-size:12.5px;color:var(--muted)">收入</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em;color:var(--accent-ink)">${esc(fmtMinor(incMinor, scale, activeCur))}</span></div>
    <div class="stat rise" style="animation-delay:140ms"><span style="font-size:12.5px;color:var(--muted)">退款</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em">${esc(fmtMinor(refMinor, scale, activeCur))}</span></div>
    <div class="stat rise" style="background:var(--ink);color:var(--bg);box-shadow:none;animation-delay:190ms"><span style="font-size:12.5px;color:#C9C9C3">净支出</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em">${esc(fmtMinor(netMinor, scale, activeCur))}</span></div>
  </section>

  <div style="display:flex;flex-wrap:wrap;align-items:flex-start;gap:28px">
    <section aria-label="交易明细" class="rise" style="flex:999 1 600px;min-width:0;display:flex;flex-direction:column;gap:12px;animation-delay:220ms">
      <div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:8px">
        <h2 style="margin:0;font-size:15px;font-weight:600">交易明细</h2>
        <span style="display:flex;align-items:center;gap:6px;font-size:12px;color:${report && report.balance_verified ? 'var(--accent-ink)' : 'var(--warn-ink)'}">
          ${ICONS.check}${report && report.balance_verified ? '借贷已平衡' : '等待校验'}${unconfMinor > 0 ? ` · 待确认 ${fmtMinor(unconfMinor, scale, activeCur)} 不计入合计` : ''}
        </span>
      </div>
      <div class="tbl-wrap">
        <table class="t" style="min-width:640px">
          <thead>
            <tr>
              <th style="width:15%">时间</th>
              <th style="width:20%">交易对方</th>
              <th style="width:26%">说明</th>
              <th style="width:12%">分类</th>
              <th style="width:14%;text-align:right">金额</th>
              <th style="width:13%">状态</th>
            </tr>
          </thead>
          <tbody>
            ${shown.map(r => {
              const chip = settlementStatusChip(r.status, r.tx_kind);
              const isIn = r.direction === 'inflow' || r.tx_kind === 'income' || r.tx_kind === 'refund';
              const sign = isIn ? '+' : '−';
              const amtColor = r.status !== 'confirmed' ? 'var(--muted-2)' : (isIn ? 'var(--accent-ink)' : 'var(--ink)');
              const hi = lv.highlightIds.includes(r.id);
              const tsTxt = r.occurred_at ? fmtTs(r.occurred_at).slice(5) : '—';
              return `<tr class="${hi ? 'hi' : ''}">
                <td class="mono" style="font-size:12px;color:var(--ink-sub)">${esc(tsTxt)}</td>
                <th scope="row" style="font-weight:500">${esc(r.counterparty || '—')}</th>
                <td style="color:var(--ink-sub)">${esc(r.description || r.remark || '—')}</td>
                <td style="color:var(--muted)">${esc(r.category || TX_KIND_ZH[r.tx_kind] || r.tx_kind)}</td>
                <td class="mono" style="text-align:right;color:${amtColor}">${r.amount ? esc(sign + fmtMinor(r.amount.minor, r.amount.scale, r.amount.currency)) : '—'}</td>
                <td><span style="display:inline-block;padding:2px 8px;border-radius:7px;background:${chip[1]};color:${chip[2]};font-size:11.5px">${chip[0]}</span></td>
              </tr>`;
            }).join('') || `<tr><td colspan="6" style="padding:36px;text-align:center;color:var(--muted)">暂无流水记录。可点击右上角「导入账单 CSV」导入微信支付对账单。</td></tr>`}
          </tbody>
        </table>
      </div>
      ${filtered.length > shown.length ? `<button type="button" class="small-btn" data-action="ledger-more" style="align-self:flex-start;height:40px;padding:0 16px">还有 ${filtered.length - shown.length} 笔，展开更多</button>` : ''}
    </section>

    <aside aria-label="核对与来源" class="rise" style="flex:1 1 260px;max-width:340px;display:flex;flex-direction:column;gap:16px;animation-delay:280ms">
      <div style="display:flex;flex-direction:column;gap:4px;padding:18px 18px 12px;border-radius:18px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--line)">
        <h2 style="margin:0 0 8px;display:flex;align-items:center;gap:8px;font-size:15px;font-weight:600">待核对
          <span class="mono" style="min-width:20px;height:20px;padding:0 6px;border-radius:10px;display:inline-flex;align-items:center;justify-content:center;background:${reviewCount ? 'var(--warn-bg)' : 'var(--accent-bg)'};color:${reviewCount ? 'var(--warn-ink)' : 'var(--accent-ink)'};font-size:11px">${reviewCount}</span>
        </h2>
        ${pendingRefunds.slice(0, 4).map(pr => `
          <div style="display:flex;flex-direction:column;gap:8px;padding:12px 0;border-top:1px solid var(--line-row)">
            <span style="font-size:13.5px;font-weight:500;line-height:1.5">退款 ${esc(fmtMinor(pr.refund_amount.minor, pr.refund_amount.scale, pr.refund_amount.currency))} 待关联原订单</span>
            <span style="font-size:12.5px;color:var(--muted)">${esc(pr.reason)}</span>
            <div style="display:flex;gap:6px"><button type="button" class="small-btn" data-action="ledger-highlight" data-ids="${esc([pr.refund_settlement_id, ...(pr.candidate_purchase_ids || [])].join(','))}">定位相关记录</button></div>
          </div>
        `).join('')}
        ${candidates.slice(0, 4).map(mc => `
          <div style="display:flex;flex-direction:column;gap:8px;padding:12px 0;border-top:1px solid var(--line-row)">
            <span style="font-size:13.5px;font-weight:500;line-height:1.5">疑似关联记录</span>
            <span style="font-size:12.5px;color:var(--muted)">${esc(mc.reason)}</span>
            <div style="display:flex;gap:6px"><button type="button" class="small-btn" data-action="ledger-highlight" data-ids="${esc([mc.left_settlement_id, mc.right_settlement_id].join(','))}">查看两条</button></div>
          </div>
        `).join('')}
        ${!reviewCount ? `<p style="margin:6px 0 4px;font-size:12.5px;color:var(--muted)">${issues.length ? `另有 ${issues.length} 条校验提示，可通过 CLI 核对。` : '当前没有待核对项。'}</p>` : ''}
      </div>

      <div style="display:flex;flex-direction:column;gap:4px;padding:18px 18px 10px;border-radius:18px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--line)">
        <h2 style="margin:0 0 8px;font-size:15px;font-weight:600">账单文件</h2>
        ${statements.map(sf => {
          const ctrl = ctrlByFile[`statement:${sf.id}`] || ctrlByFile[sf.filename || ''];
          const period = (sf.period_start && sf.period_end) ? `${fmtDate(sf.period_start)} – ${fmtDate(sf.period_end)}` : fmtDate(Math.floor(sf.imported_ms / 1000));
          return `<div style="display:flex;gap:10px;padding:12px 0;border-top:1px solid var(--line-row)">
            <span style="flex:0 0 18px;margin-top:2px;color:var(--ink-sub)">${ICONS.file}</span>
            <span style="display:flex;flex-direction:column;gap:4px;min-width:0">
              <span style="font-size:13px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(sf.filename || `账单 #${sf.id}`)}</span>
              <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(period)}</span>
              ${ctrl ? `<span style="font-size:12px;color:${ctrl.matches_control_totals && !ctrl.unparseable_rows ? 'var(--accent-ink)' : 'var(--warn-ink)'}">${ctrl.observed_total_rows} 行 · ${ctrl.unparseable_rows ? `${ctrl.unparseable_rows} 行无法解析` : (ctrl.matches_control_totals ? '与表头合计一致' : '存在差额')}</span>` : `<span style="font-size:12px;color:var(--muted)">${esc(sf.source)}</span>`}
            </span>
          </div>`;
        }).join('') || '<p style="margin:6px 0;font-size:12.5px;color:var(--muted)">尚未导入对账单 CSV。</p>'}
      </div>
    </aside>
  </div>`;
}

function parseAmountNum(amtStr) {
  if (!amtStr) return null;
  const m = String(amtStr).replace(/,/g, '').match(/([0-9]+(?:\.[0-9]+)?)/);
  return m ? Number(m[1]) : null;
}

function renderLedgerTransfersTab(transfers) {
  const lv = STATE.ledger;
  const q = lv.trQ.trim().toLowerCase();
  const filtered = transfers.filter(t => {
    if (lv.trDir === 1 && t.direction !== 'in') return false;
    if (lv.trDir === 2 && t.direction !== 'out') return false;
    if (!q) return true;
    return (t.room_title || '').toLowerCase().includes(q)
      || (t.payer_name || '').toLowerCase().includes(q)
      || (t.receiver_name || '').toLowerCase().includes(q)
      || (t.memo || '').toLowerCase().includes(q);
  });

  let inCnt = 0, outCnt = 0, retCnt = 0, inSum = 0, outSum = 0;
  for (const t of transfers) {
    const val = parseAmountNum(t.amount) || 0;
    const isRet = (t.status_label || '').includes('退还') || (t.status_label || '').includes('过期');
    if (isRet) retCnt++;
    if (t.direction === 'in') { inCnt++; if (!isRet) inSum += val; }
    else { outCnt++; if (!isRet) outSum += val; }
  }

  const stChip = (label) => {
    if (label === '已收款') return ['#E3F0E8', '#0A6B44'];
    if (label.includes('退还') || label === '待收款') return ['#F6EBD8', '#7A4A00'];
    return ['#EFEFEC', '#3A3A37'];
  };

  return `<div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:12px">
    <div style="display:flex;flex-wrap:wrap;align-items:center;gap:12px">
      ${renderSegTrack({
        items: [{ label: '全部' }, { label: '收到' }, { label: '转出' }],
        activeIdx: lv.trDir,
        flip: lv.trDirFlip,
        action: 'ledger-tr-dir',
        ariaLabel: '方向',
        widthStyle: 'width:260px',
      })}
      <span style="font-size:13px;color:var(--muted)">共 <span class="mono" style="color:var(--ink)">${filtered.length}</span> 笔</span>
    </div>
    <label class="search-box" style="width:260px;max-width:100%">
      ${ICONS.searchSm}
      <span class="sr">搜索转账</span>
      <input id="ledgerTrQInput" type="text" value="${esc(lv.trQ)}" placeholder="联系人、会话或备注" autocomplete="off">
    </label>
  </div>

  <section aria-label="转账合计" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(220px,100%),1fr));gap:12px">
    <div class="stat rise" style="animation-delay:40ms"><span style="font-size:12.5px;color:var(--muted)">收到 · ${inCnt} 笔</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em;color:var(--accent-ink)">¥${inSum.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}</span></div>
    <div class="stat rise" style="animation-delay:90ms"><span style="font-size:12.5px;color:var(--muted)">转出 · ${outCnt} 笔</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em">¥${outSum.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}</span></div>
    <div class="stat rise" style="animation-delay:140ms"><span style="font-size:12.5px;color:var(--muted)">已退还或过期</span><span class="mono" style="font-size:26px;font-weight:500;letter-spacing:-.02em;color:var(--muted)">${retCnt} 笔</span></div>
  </section>

  <section aria-label="转账记录" class="rise" style="display:flex;flex-direction:column;gap:12px;animation-delay:200ms">
    <div class="tbl-wrap">
      <table class="t" style="min-width:740px">
        <thead>
          <tr>
            <th style="width:16%">时间</th>
            <th style="width:22%">会话</th>
            <th style="width:16%">对方</th>
            <th style="width:14%;text-align:right">金额</th>
            <th style="width:19%">备注</th>
            <th style="width:13%">状态</th>
          </tr>
        </thead>
        <tbody>
          ${filtered.map(t => {
            const isIn = t.direction === 'in';
            const who = isIn ? (t.payer_name || t.room_title || '—') : (t.receiver_name || t.room_title || '—');
            const [cbg, cfg] = stChip(t.status_label || '');
            const isRet = (t.status_label || '').includes('退还') || (t.status_label || '').includes('过期');
            const amtColor = isRet ? 'var(--muted-2)' : (isIn ? 'var(--accent-ink)' : 'var(--ink)');
            const amtDisp = t.amount ? ((isIn ? '+' : '−') + t.amount) : '—';
            const jumpAttr = t.message_id
              ? `data-action="jump-msg" data-id="${Number(t.message_id)}"`
              : (t.room_id ? `data-action="open-room-from-other" data-room="${esc(t.room_id)}"` : '');
            return `<tr>
              <td class="mono" style="font-size:12px;color:var(--ink-sub)">${esc(fmtTs(t.begin_ts || t.modified_ts))}</td>
              <td><button type="button" class="room-link" ${jumpAttr}>${esc(t.room_title || t.room_id || '—')}${ICONS.arrowR}</button></td>
              <th scope="row" style="font-weight:500"><span style="display:flex;align-items:center;gap:6px"><span style="font-size:11.5px;font-weight:400;color:var(--muted-2)">${isIn ? '来自' : '给'}</span>${esc(who)}</span></th>
              <td class="mono" style="text-align:right;color:${amtColor}">${esc(amtDisp)}</td>
              <td style="color:var(--ink-sub)">${esc(t.memo || '—')}</td>
              <td><span style="display:inline-block;padding:2px 8px;border-radius:7px;background:${cbg};color:${cfg};font-size:11.5px">${esc(t.status_label)}</span></td>
            </tr>`;
          }).join('') || '<tr><td colspan="6" style="padding:36px;text-align:center;color:var(--muted)">暂无转账记录</td></tr>'}
        </tbody>
      </table>
    </div>
    <span style="font-size:12.5px;color:var(--muted)">点会话名回到那条转账消息所在的聊天。</span>
  </section>`;
}

function renderLedgerRedPacketsTab(packets) {
  const lv = STATE.ledger;
  const q = lv.rpQ.trim().toLowerCase();
  const inCnt = packets.filter(p => p.direction === 'in').length;
  const outCnt = packets.filter(p => p.direction === 'out').length;
  const filtered = packets.filter(p => {
    if (lv.rpDir === 1 && p.direction !== 'in') return false;
    if (lv.rpDir === 2 && p.direction !== 'out') return false;
    if (!q) return true;
    return (p.memo || '').toLowerCase().includes(q)
      || (p.room_title || '').toLowerCase().includes(q)
      || (p.payer_name || '').toLowerCase().includes(q);
  });

  const stChip = (label) => {
    if (label === '已领取') return ['#E3F0E8', '#0A6B44'];
    if (label === '待领取') return ['#F6EBD8', '#7A4A00'];
    if (label.includes('过期') || label.includes('结束')) return ['#F2F2EF', '#6B6B66'];
    return ['#EFEFEC', '#3A3A37'];
  };

  return `<div style="display:flex;flex-wrap:wrap;align-items:center;justify-content:space-between;gap:12px">
    <div style="display:flex;flex-wrap:wrap;align-items:center;gap:12px">
      ${renderSegTrack({
        items: [{ label: '全部' }, { label: '收到的' }, { label: '发出的' }],
        activeIdx: lv.rpDir,
        flip: lv.rpDirFlip,
        action: 'ledger-rp-dir',
        ariaLabel: '方向',
        widthStyle: 'width:280px',
      })}
      <span style="font-size:13px;color:var(--muted)">收到 <span class="mono" style="color:var(--ink)">${inCnt}</span> · 发出 <span class="mono" style="color:var(--ink)">${outCnt}</span></span>
    </div>
    <label class="search-box" style="width:260px;max-width:100%">
      ${ICONS.searchSm}
      <span class="sr">搜索红包</span>
      <input id="ledgerRpQInput" type="text" value="${esc(lv.rpQ)}" placeholder="祝福语、群聊或发红包的人" autocomplete="off">
    </label>
  </div>

  <section aria-label="红包" style="display:grid;grid-template-columns:repeat(auto-fill,minmax(min(260px,100%),1fr));gap:14px">
    ${filtered.map((p, i) => {
      const expired = (p.status_label || '').includes('过期') || (p.status_label || '').includes('结束');
      const [cbg, cfg] = stChip(p.status_label || '');
      const isOut = p.direction === 'out';
      const where = (isOut || !p.payer_name || p.payer_name === p.room_title)
        ? (p.room_title || p.room_id || '会话')
        : `${p.room_title || p.room_id} · ${p.payer_name}`;
      const jumpAttr = p.message_id
        ? `data-action="jump-msg" data-id="${Number(p.message_id)}"`
        : (p.room_id ? `data-action="open-room-from-other" data-room="${esc(p.room_id)}"` : '');
      return `<button type="button" class="packet ${i < 12 ? 'rise' : ''}" style="${i < 12 ? `animation-delay:${i * 45}ms` : ''}" ${jumpAttr}>
        <div style="display:flex;align-items:flex-start;justify-content:space-between;gap:12px">
          <svg class="env" width="32" height="40" viewBox="0 0 32 40" aria-hidden="true">
            <rect x="1" y="1" width="30" height="38" rx="6" fill="${expired ? '#D6D6D0' : '#B4442B'}"></rect>
            <path d="M1 13 Q16 23 31 13" fill="none" stroke="${expired ? '#BDBDB6' : '#8E3220'}" stroke-width="1.6"></path>
            <circle cx="16" cy="18" r="4.5" fill="${expired ? '#ECECE8' : '#E8C27A'}"></circle>
          </svg>
          <span style="display:flex;gap:6px">
            ${isOut ? '<span style="padding:3px 9px;border-radius:8px;box-shadow:inset 0 0 0 1px #BFDCCB;color:var(--accent-ink);font-size:11.5px;font-weight:500">我发出</span>' : ''}
            <span style="padding:3px 9px;border-radius:8px;background:${cbg};color:${cfg};font-size:11.5px;font-weight:500">${esc(p.status_label)}</span>
          </span>
        </div>
        <p class="serif" style="margin:0;font-size:18px;font-weight:600;line-height:1.5;color:${expired ? 'var(--muted-2)' : 'var(--ink)'}">${esc(p.memo || '恭喜发财，大吉大利')}</p>
        <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;font-size:12.5px;color:var(--muted)">
          <span style="min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(where)}</span>
          <span class="mono" style="flex:0 0 auto;font-size:11px;color:var(--muted-2)">${esc(fmtTs(p.begin_ts || p.modified_ts))}</span>
        </div>
      </button>`;
    }).join('') || '<p style="margin:24px 0;font-size:14px;color:var(--muted)">暂无红包记录。</p>'}
  </section>
  <span style="font-size:12.5px;color:var(--muted)">点开红包回到它所在的聊天。档案里只保存红包状态和祝福语，不含金额。</span>`;
}

function renderLedgerView() {
  const lv = STATE.ledger;
  const report = lv.data && lv.data.report ? lv.data.report : null;
  const statements = (lv.data && lv.data.statements) || [];
  const stmtCount = report ? ((report.confirmed_settlements || []).length + (report.non_confirmed_settlements || []).length) : 0;
  const transfers = lv.transfers.filter(t => t.kind !== 'red_envelope');
  const packets = lv.transfers.filter(t => t.kind === 'red_envelope');

  let body = '';
  if (!lv.loaded) {
    body = `<div style="display:flex;flex-direction:column;gap:14px"><span class="sk" style="height:120px;border-radius:18px"></span><span class="sk" style="height:260px;border-radius:18px"></span></div>`;
  } else if (lv.tab === 0) {
    body = renderLedgerStatementsTab(report, statements);
  } else if (lv.tab === 1) {
    body = renderLedgerTransfersTab(transfers);
  } else {
    body = renderLedgerRedPacketsTab(packets);
  }

  return `<div class="shell">
    ${renderNavRail('ledger')}
    <main class="main-scroll">
      <div class="page-wrap" style="gap:24px">
        ${renderLedgerHeader(stmtCount, transfers.length, packets.length)}
        ${body}
      </div>
    </main>
  </div>`;
}

async function loadLedger() {
  const lv = STATE.ledger;
  const [ledgerData, transfers] = await Promise.all([
    apiJson('/api/ledger').catch(() => ({ enabled: false })),
    apiJson('/api/transfers?limit=500').catch(() => []),
  ]);
  lv.data = ledgerData;
  lv.transfers = transfers;
  lv.loaded = true;
  renderApp();
}

/* ===================== ARCHIVE STATUS VIEW ===================== */
function renderArchiveView() {
  const st = STATE.status || {};
  const ar = STATE.archive;
  const offlineEms = ar.emoticons.filter(e => safeSha256(e.blob_sha256));
  const shownEms = ar.showAllStickers ? offlineEms : offlineEms.slice(0, 7);
  const restEm = Math.max(0, offlineEms.length - shownEms.length);
  const verifyDot = st.corrupt_blobs > 0 ? 'var(--danger)' : (st.last_verify_ms ? 'var(--accent)' : '#C77700');
  const verifyTxt = st.last_verify_ms
    ? `${fmtRelMs(st.last_verify_ms)} · ${st.corrupt_blobs > 0 ? `${st.corrupt_blobs} 处损坏` : '全部通过'}`
    : '尚未校验';
  const backupDot = st.last_backup_ms ? 'var(--accent)' : '#C77700';
  const backupTxt = st.last_backup_ms ? `${fmtRelMs(st.last_backup_ms)} · 已备份` : '尚未备份';
  const healthDot = (st.corrupt_blobs > 0 || st.blobs_missing > 0) ? '#C77700' : 'var(--accent)';
  const idxDot = st.index_dirty > 0 ? '#C77700' : 'var(--accent)';

  const counts = [
    ['消息', Number(st.messages || 0)],
    ['联系人与群', Number(st.contacts || 0)],
    ['媒体文件', Number(st.blobs_present || 0)],
    ['朋友圈', Number(st.moments || 0)],
    ['文章', Number(st.articles_total || 0), st.articles_pending || 0],
  ];

  return `<div class="shell">
    ${renderNavRail('archive')}
    <main class="main-scroll">
      <div class="page-wrap archive">
        <header style="display:flex;flex-wrap:wrap;align-items:flex-end;justify-content:space-between;gap:16px">
          <div style="display:flex;flex-direction:column;gap:8px">
            <h1 class="serif" style="margin:0;font-size:34px;font-weight:600;letter-spacing:.02em">档案</h1>
            <p style="margin:0;font-size:14px;color:var(--muted)">账户 <span class="mono" style="color:var(--ink)">${esc(st.account || 'local')}</span> · 只读访问 · 数据只在你自己的机器上</p>
          </div>
          <span style="display:flex;align-items:center;gap:10px;height:40px;padding:0 16px;border-radius:13px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;color:var(--ink-body)">
            <span class="pulse ${st.corrupt_blobs > 0 ? 'bad' : ''}" aria-hidden="true"></span>
            ${st.last_message_ts ? `已同步 · 最新消息 ${esc(fmtTs(st.last_message_ts))}` : '本地档案就绪'}
          </span>
        </header>

        <section aria-label="数量" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(170px,100%),1fr));gap:12px">
          ${counts.map(([label, val, pending], i) => `
            <div class="stat rise" style="animation-delay:${40 + i * 50}ms">
              <span style="display:flex;justify-content:space-between;font-size:12.5px;color:var(--muted)">
                <span>${label}</span>
                ${pending ? `<button type="button" data-action="nav" data-route="articles" style="border:0;background:none;padding:0;color:var(--warn-ink);font-size:12px;cursor:pointer">${pending} 待抓取</button>` : ''}
              </span>
              <span class="mono" data-roll-target="${val}" style="font-size:32px;font-weight:500;letter-spacing:-.03em">${ar.animated ? val.toLocaleString('en-US') : '0'}</span>
            </div>
          `).join('')}
        </section>

        <section aria-label="完整性" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(400px,100%),1fr));gap:16px">
          <div class="rise" style="display:flex;flex-direction:column;gap:4px;padding:22px 24px;border-radius:20px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--line);animation-delay:280ms">
            <h2 style="margin:0 0 10px;font-size:15px;font-weight:600">校验与备份</h2>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:${verifyDot}"></span><span style="flex:1;font-size:14px">SHA-256 全量校验</span><span style="font-size:13px;color:var(--ink-sub)">${esc(verifyTxt)}</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:${backupDot}"></span><span style="flex:1;font-size:14px">Restic 加密备份</span><span style="font-size:13px;color:${st.last_backup_ms ? 'var(--ink-sub)' : 'var(--warn-ink)'}">${esc(backupTxt)}</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:${healthDot}"></span><span style="flex:1;font-size:14px">损坏 / 缺失 / 已清除</span><span class="mono" style="font-size:13px;color:var(--ink-sub)">${st.corrupt_blobs || 0} / ${st.blobs_missing || 0} / ${st.blobs_purged || 0}</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px"><span style="width:8px;height:8px;border-radius:50%;background:${idxDot}"></span><span style="flex:1;font-size:14px">检索索引待同步</span><span class="mono" style="font-size:13px;color:var(--ink-sub)">${st.index_dirty || 0}</span></div>
            ${!st.last_backup_ms ? `<p style="margin:12px 0 0;padding:12px 14px;border-radius:12px;background:#FBF4E8;font-size:12.5px;line-height:1.7;color:#5C3A00">建议尽快运行一次备份：<span class="mono" style="font-size:12px">ops/backup-restic.sh</span></p>` : ''}
          </div>
          <div class="rise" style="display:flex;flex-direction:column;gap:4px;padding:22px 24px;border-radius:20px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--line);animation-delay:330ms">
            <h2 style="margin:0 0 10px;font-size:15px;font-weight:600">本地增强与存储</h2>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:var(--accent)"></span><span style="flex:1;font-size:14px">档案标识</span><span class="mono" style="font-size:12px;color:var(--ink-sub)">${esc((st.archive_uid || '').slice(0, 16))}</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:var(--accent)"></span><span style="flex:1;font-size:14px">已导入对账单</span><span class="mono" style="font-size:13px;color:var(--ink-sub)">${st.statements || 0} 份</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px;border-bottom:1px solid var(--line-row)"><span style="width:8px;height:8px;border-radius:50%;background:var(--accent)"></span><span style="flex:1;font-size:14px">商店表情包</span><span class="mono" style="font-size:13px;color:var(--ink-sub)">${ar.packages.length} 套</span></div>
            <div style="display:flex;align-items:center;gap:12px;min-height:44px"><span style="width:8px;height:8px;border-radius:50%;background:var(--accent)"></span><span style="flex:1;font-size:14px">离线播放转码</span><span style="font-size:13px;color:var(--ink-sub)">SILK → Opus · 图片本地缓存</span></div>
            <p style="margin:12px 0 0;font-size:12.5px;line-height:1.7;color:var(--muted)">所有识别、转写与检索都在本机完成，不会上传任何内容。</p>
          </div>
        </section>

        <section aria-label="其他档案" style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(300px,100%),1fr));gap:32px">
          <div class="rise" style="display:flex;flex-direction:column;gap:14px;animation-delay:380ms">
            <div style="display:flex;align-items:baseline;justify-content:space-between">
              <h2 style="margin:0;font-size:15px;font-weight:600">表情</h2>
              <span style="font-size:12.5px;color:var(--muted)">原图已离线 <span class="mono">${offlineEms.length} / ${ar.emoticons.length}</span></span>
            </div>
            ${offlineEms.length ? `
              <div style="display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px">
                ${shownEms.map(e => {
                  const sha = safeSha256(e.blob_sha256);
                  return `<button type="button" class="sticker" data-action="lightbox" data-url="/blob/${sha}" title="${esc(e.caption || e.md5.slice(0, 8))}"><img src="/blob/${sha}" loading="lazy" alt="${esc(e.caption || '表情')}"></button>`;
                }).join('')}
                ${restEm > 0 ? `<button type="button" class="sticker" data-action="toggle-all-stickers" style="background:var(--surface-soft);box-shadow:none"><span class="mono" style="font-size:12px;color:var(--muted)">+${restEm}</span></button>` : ''}
              </div>
            ` : `<p style="margin:0;font-size:13px;color:var(--muted)">暂未下载离线表情原图，可运行 <span class="mono">wx-db fetch-emoticons</span> 固化。</p>`}
          </div>

          <div class="rise" style="display:flex;flex-direction:column;gap:8px;animation-delay:420ms">
            <h2 style="margin:0 0 4px;font-size:15px;font-weight:600">好友申请</h2>
            ${ar.friendRequests.slice(0, 8).map(f => `
              <button type="button" class="row-link" data-action="open-room-from-other" data-room="${esc(f.username)}">
                ${avatarHtml(f.avatar_sha256, f.display_name, 36, 11)}
                <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:3px">
                  <span style="font-size:14px;font-weight:500">${esc(f.display_name)}${f.is_sender ? ' <span style="font-weight:400;font-size:12px;color:var(--muted)">· 我发起</span>' : ''}</span>
                  <span style="font-size:12.5px;color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(f.content || f.remark || '好友验证')}</span>
                </span>
                <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtDate(f.ts))}</span>
              </button>
            `).join('') || '<p style="margin:0;font-size:13px;color:var(--muted)">暂无好友验证记录。</p>'}
          </div>

          <div class="rise" style="display:flex;flex-direction:column;gap:8px;animation-delay:460ms">
            <h2 style="margin:0 0 4px;font-size:15px;font-weight:600">群接龙</h2>
            ${ar.solitaires.slice(0, 8).map(s => `
              <button type="button" class="row-link" ${s.room_id ? `data-action="open-room-from-other" data-room="${esc(s.room_id)}"` : ''}>
                <span aria-hidden="true" style="flex:0 0 36px;width:36px;height:36px;border-radius:11px;display:flex;align-items:center;justify-content:center;background:var(--ink);color:var(--bg)">${ICONS.listCheck}</span>
                <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:3px">
                  <span style="font-size:14px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(s.title || s.header || '群接龙')}</span>
                  <span style="font-size:12.5px;color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(s.room_title || s.room_id || '群聊')}</span>
                </span>
                <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(fmtDate(s.active_ts).slice(5))}</span>
              </button>
            `).join('') || '<p style="margin:0;font-size:13px;color:var(--muted)">暂无群接龙记录。</p>'}
          </div>
        </section>
      </div>
    </main>
  </div>`;
}

function animateArchiveNumbers() {
  if (STATE.archive.animated) return;
  const nodes = Array.from(document.querySelectorAll('[data-roll-target]'));
  if (!nodes.length) return;
  const reduced = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  STATE.archive.animated = true;
  if (reduced) {
    nodes.forEach(n => { n.textContent = Number(n.dataset.rollTarget || 0).toLocaleString('en-US'); });
    return;
  }
  const start = performance.now();
  const dur = 1200;
  function tick(now) {
    const t = Math.min(1, (now - start) / dur);
    const e = 1 - Math.pow(1 - t, 4);
    nodes.forEach(n => {
      const target = Number(n.dataset.rollTarget || 0);
      n.textContent = Math.round(target * e).toLocaleString('en-US');
    });
    if (t < 1) requestAnimationFrame(tick);
  }
  requestAnimationFrame(tick);
}

async function loadArchiveData() {
  const [st, ems, pkgs, freqs, sols] = await Promise.all([
    apiJson('/api/status'),
    apiJson('/api/emoticons?limit=160').catch(() => []),
    apiJson('/api/emoticons/packages').catch(() => []),
    apiJson('/api/friend-requests').catch(() => []),
    apiJson('/api/solitaires').catch(() => []),
  ]);
  STATE.status = st;
  STATE.archive.emoticons = ems;
  STATE.archive.packages = pkgs;
  STATE.archive.friendRequests = freqs;
  STATE.archive.solitaires = sols;
  STATE.solitaires = sols;
  STATE.archive.loaded = true;
  renderApp();
  animateArchiveNumbers();
}

/* ===================== LOGIN VIEW ===================== */
let cachedHashCols = null;
function getHashCols() {
  if (cachedHashCols) return cachedHashCols;
  let seed = 20190602;
  const rnd = () => (seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648;
  const hex = (n) => { let s = ''; for (let i = 0; i < n; i++) s += '0123456789abcdef'[Math.floor(rnd() * 16)]; return s; };
  const cols = [];
  for (let i = 0; i < 14; i++) {
    const lines = [];
    for (let j = 0; j < 46; j++) lines.push(hex(12));
    const blk = lines.join('\n');
    cols.push({ text: blk + '\n' + blk, left: (i * 7.3 + 0.6) + '%', dur: (46 + (i % 5) * 9) + 's', delay: (-i * 4.5) + 's' });
  }
  cachedHashCols = cols;
  return cols;
}

function renderLoginView() {
  const lg = STATE.login;
  const islandW = lg.phase === 'verifying' ? '64px' : '420px';
  const host = (typeof location !== 'undefined' && location.host) ? location.host : '127.0.0.1:8787';
  return `<div class="login-shell">
    <div aria-hidden="true" class="hash-bg mono">
      ${getHashCols().map(c => `<div class="hash-col" style="left:${c.left};animation-duration:${c.dur};animation-delay:${c.delay}">${c.text}</div>`).join('')}
    </div>
    <div style="position:relative;z-index:1;width:100%;max-width:680px;padding:48px 24px;display:flex;flex-direction:column;align-items:center;gap:36px;text-align:center">
      <div class="rise" style="display:flex;flex-direction:column;align-items:center;gap:22px">
        <span class="mono" aria-hidden="true" style="display:flex;align-items:center;justify-content:center;width:56px;height:56px;border-radius:17px;background:#F4F4F2;color:#111110;font-size:18px;font-weight:500;letter-spacing:-.02em">wx</span>
        <h1 class="serif" style="margin:0;font-size:40px;font-weight:600;line-height:1.3;letter-spacing:.02em">你的微信，只存在你这里。</h1>
        <p style="margin:0;font-size:15px;line-height:1.7;color:#A9A9A3">wx-db 个人档案 · 只读 · 本地优先</p>
      </div>
      <div class="rise" style="display:flex;flex-direction:column;align-items:center;gap:16px;width:100%;animation-delay:160ms">
        <div class="login-island" style="width:${islandW}">
          ${lg.phase === 'idle' ? `
            <form id="loginForm" style="height:100%;display:flex;align-items:center;gap:12px;padding:0 10px 0 24px">
              ${ICONS.key}
              <label class="sr" for="tokInput">访问令牌</label>
              <input id="tokInput" type="password" placeholder="访问令牌" autocomplete="current-password" style="flex:1;min-width:0;border:0;outline:0;background:transparent;font-size:16px;letter-spacing:.04em;color:#F4F4F2;text-align:left">
              <button type="submit" aria-label="进入档案" style="flex:0 0 44px;width:44px;height:44px;display:flex;align-items:center;justify-content:center;border:0;border-radius:50%;background:#F4F4F2;color:#111110;cursor:pointer">${ICONS.arrowR}</button>
            </form>
          ` : lg.phase === 'verifying' ? `
            <div role="status" aria-label="正在验证" style="height:100%;display:flex;align-items:center;justify-content:center">
              <svg class="spin" width="26" height="26" viewBox="0 0 26 26" aria-hidden="true"><circle cx="13" cy="13" r="10" fill="none" stroke="rgba(244,244,242,.16)" stroke-width="2.2"></circle><path d="M13 3a10 10 0 0 1 10 10" fill="none" stroke="#F4F4F2" stroke-width="2.2" stroke-linecap="round"></path></svg>
            </div>
          ` : `
            <div class="island-in" role="status" style="height:100%;display:flex;align-items:center;gap:12px;padding:0 10px 0 22px">
              <span aria-hidden="true" style="flex:0 0 28px;width:28px;height:28px;border-radius:50%;display:flex;align-items:center;justify-content:center;background:#0A7D4F"><svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="#FFFFFF" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"><path class="check-draw" d="m5 12 5 5 9-10"></path></svg></span>
              <span style="flex:1;text-align:left;font-size:15px">欢迎回来</span>
              <button type="button" data-action="enter-archive" style="display:flex;align-items:center;gap:8px;height:44px;padding:0 18px;border:0;border-radius:22px;background:#F4F4F2;color:#111110;font-size:14px;font-weight:500;cursor:pointer">进入档案${ICONS.arrowR}</button>
            </div>
          `}
        </div>
        ${lg.error ? `<p style="margin:0;font-size:13px;color:#F59E8E">${esc(lg.error)}</p>` : ''}
        <p style="margin:0;max-width:400px;font-size:13px;line-height:1.75;color:#A9A9A3">令牌即启动时设置的 <span class="mono" style="font-size:12px;color:#D6D6D0">WX_DB_API_TOKEN</span>。验证通过后，浏览器会记住你 30 天。</p>
      </div>
    </div>
    <footer class="mono" style="position:absolute;left:0;right:0;bottom:28px;z-index:1;display:flex;flex-wrap:wrap;justify-content:center;gap:8px 22px;font-size:11.5px;letter-spacing:.06em;color:#8E8E88">
      <span>${esc(host)}</span><span>archive.db · WAL</span><span>objects/ · sha256</span>
    </footer>
  </div>`;
}
