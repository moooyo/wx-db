/* wx-db Chat main view — room list, dynamic island, timeline, 4-mode info drawer */
const VOICE_BAR_HEIGHTS = [6,10,16,12,20,26,18,12,8,14,22,28,24,16,10,6,12,18,26,30,22,14,10,8,12,16,20,14,10,8,6,10,14,10,6,4];

let chatAnchorTimer = null;
let roomContactTimer = null;

function filteredRooms() {
  const c = STATE.chat;
  const q = c.roomQuery.trim().toLowerCase();
  const matchSet = c.contactMatches;
  return STATE.rooms.filter(r => {
    if (c.filter === 1 && !r.pinned_ts) return false;
    if (c.filter === 2 && r.kind !== 'group') return false;
    if (c.filter === 3 && r.kind !== 'biz') return false;
    if (!q) return true;
    if ((r.title || '').toLowerCase().includes(q) || (r.room_id || '').toLowerCase().includes(q)) return true;
    if (matchSet && matchSet.has(r.room_id)) return true;
    return false;
  });
}

function renderChatRoomList() {
  const c = STATE.chat;
  const list = filteredRooms();
  const st = STATE.status || {};
  const dotCls = st.corrupt_blobs > 0 ? 'bad' : (st.articles_pending > 0 ? 'warn' : '');
  const syncClock = st.last_message_ts ? fmtClock(st.last_message_ts) : '—';
  const verifyLabel = st.last_verify_ms
    ? (st.corrupt_blobs > 0 ? `校验异常 ${st.corrupt_blobs}` : `校验通过 ${fmtRelMs(st.last_verify_ms)}`)
    : '查看档案状态';
  return `<section aria-label="会话列表" class="list-pane">
    <header style="display:flex;flex-direction:column;gap:14px;padding:22px 20px 14px">
      <div style="display:flex;align-items:baseline;justify-content:space-between;gap:12px">
        <h1 class="serif" style="margin:0;font-size:26px;font-weight:600;letter-spacing:.02em">聊天</h1>
        <span class="mono" style="font-size:12px;color:var(--muted-2)">${STATE.rooms.length.toLocaleString('en-US')} 个会话</span>
      </div>
      <label class="search-box">
        ${ICONS.searchSm}
        <span class="sr">查找会话</span>
        <input id="roomFilterInput" type="text" value="${esc(c.roomQuery)}" placeholder="名称、拼音或首字母，如 lzx" autocomplete="off">
      </label>
      ${renderSegTrack({
        items: [{ label: '全部' }, { label: '置顶' }, { label: '群聊' }, { label: '公众号' }],
        activeIdx: c.filter,
        flip: c.filterFlip,
        action: 'chat-filter',
        ariaLabel: '会话筛选',
      })}
    </header>
    <div id="roomListBody" role="list" style="flex:1;min-height:0;overflow-y:auto;display:flex;flex-direction:column;gap:2px;padding:2px 10px 12px">
      ${list.map(r => {
        const on = r.room_id === c.activeRoom;
        const preview = r.last_preview || `${Number(r.message_count || 0).toLocaleString('en-US')} 条消息`;
        return `<button type="button" role="listitem" class="room ${on ? 'on' : ''}" data-action="open-room" data-room="${esc(r.room_id)}" style="display:flex;align-items:center;gap:12px;padding:10px 12px">
          ${avatarHtml(r.avatar_sha256, r.title, 40, 12)}
          <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:4px">
            <span style="display:flex;align-items:center;gap:8px">
              <span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:14px;font-weight:${on ? 600 : 500};color:var(--ink)">${esc(r.title)}</span>
              <span class="mono" style="flex:0 0 auto;font-size:11px;color:var(--muted-2)">${esc(fmtRoomTime(r.last_ts))}</span>
            </span>
            <span style="display:flex;align-items:center;gap:6px">
              <span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:12.5px;color:var(--muted-2)">${esc(preview)}</span>
              ${r.pinned_ts ? ICONS.pin : ''}
            </span>
          </span>
        </button>`;
      }).join('') || '<div style="padding:28px 16px;text-align:center;font-size:13px;color:var(--muted-2)">没有匹配的会话</div>'}
    </div>
    <footer style="display:flex;align-items:center;gap:10px;padding:14px 20px;border-top:1px solid var(--line-soft);font-size:12px;color:var(--muted)">
      <span class="pulse ${dotCls}" aria-hidden="true"></span>
      <span>已同步 · ${esc(syncClock)}</span>
      <button type="button" data-action="nav" data-route="archive" style="margin-left:auto;display:flex;align-items:center;gap:6px;border:0;background:none;padding:0;color:var(--muted);cursor:pointer;font-size:12px">${ICONS.shield}<span>${esc(verifyLabel)}</span></button>
    </footer>
  </section>`;
}

function renderDynamicIsland(curRoom) {
  const c = STATE.chat;
  const open = c.islandOpen;
  const w = open ? '600px' : '224px';
  const h = open ? '424px' : '40px';
  const rad = open ? '26px' : '20px';
  const recents = loadRecentSearches();
  const roomTitle = curRoom ? curRoom.title : '';
  return `${open ? `<button type="button" class="scrim" aria-label="关闭搜索" data-action="close-island" style="position:absolute;inset:0;z-index:20;border:0;background:rgba(247,247,245,.62);backdrop-filter:blur(6px);-webkit-backdrop-filter:blur(6px);cursor:default"></button>` : ''}
  <div class="island ${open ? '' : 'is-closed'}" style="width:${w};height:${h};border-radius:${rad}">
    ${!open ? `
      <button type="button" data-action="open-island" style="width:100%;height:40px;display:flex;align-items:center;gap:10px;padding:0 8px 0 14px;border:0;background:transparent;color:#F4F4F2;cursor:pointer">
        <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="7"></circle><path d="m20 20-3.5-3.5"></path></svg>
        <span style="flex:1;text-align:left;font-size:13px;color:#CFCFC9">搜索全部档案</span>
        <span class="mono" style="font-size:11px;color:#CFCFC9;padding:3px 7px;border-radius:7px;background:rgba(255,255,255,.10)">⌘K</span>
      </button>
    ` : `
      <div class="island-in" style="height:100%;display:flex;flex-direction:column;gap:14px;padding:14px 14px 16px">
        <div style="display:flex;align-items:center;gap:10px;height:46px;padding:0 4px 0 14px;border-radius:15px;background:rgba(255,255,255,.07);box-shadow:inset 0 0 0 1px rgba(255,255,255,.09)">
          <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="#CFCFC9" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="7"></circle><path d="m20 20-3.5-3.5"></path></svg>
          <label class="sr" for="islandQ">搜索档案</label>
          <input id="islandQ" type="text" value="${esc(c.islandQuery)}" placeholder="搜索消息、图片文字、语音转写…" autocomplete="off" style="flex:1;min-width:0;border:0;outline:0;background:transparent;font-size:15px;color:#F4F4F2">
          <button type="button" aria-label="关闭搜索" data-action="close-island" style="display:flex;align-items:center;justify-content:center;width:40px;height:40px;border:0;border-radius:12px;background:transparent;color:#CFCFC9;cursor:pointer">${ICONS.close}</button>
        </div>
        ${renderSegTrack({
          items: [{ label: '全部' }, { label: '正文' }, { label: '图片文字' }, { label: '语音' }, { label: '转发' }],
          activeIdx: c.islandKind,
          flip: c.islandKindFlip,
          dark: true,
          action: 'island-kind',
          ariaLabel: '内容类型',
        })}
        <div style="display:flex;flex-wrap:wrap;gap:6px">
          ${roomTitle ? `<button type="button" class="dchip ${c.islandThisRoom ? 'active' : ''}" data-action="island-toggle" data-key="islandThisRoom">本会话 · ${esc(roomTitle.slice(0, 12))}${c.islandThisRoom ? ICONS.closeXs : ''}</button>` : ''}
          <button type="button" class="dchip ${c.islandHasImage ? 'active' : ''}" data-action="island-toggle" data-key="islandHasImage">仅含图片</button>
          <button type="button" class="dchip ${c.islandSameImage ? 'active' : ''}" data-action="island-toggle" data-key="islandSameImage">同图 OCR</button>
          <button type="button" class="dchip ${c.islandExclude ? 'active' : ''}" data-action="island-exclude">${c.islandExclude ? `排除：${esc(c.islandExclude)}` : '排除词'}</button>
          <button type="button" class="dchip" data-action="island-submit">全部筛选 →</button>
        </div>
        <div style="height:1px;background:rgba(255,255,255,.08)"></div>
        <div style="display:flex;flex-direction:column;gap:2px;flex:1;min-height:0;overflow-y:auto">
          <span style="padding:0 10px 6px;font-size:11px;letter-spacing:.08em;color:#A3A39D">最近检索</span>
          ${recents.length ? recents.map((r, i) => `
            <button type="button" class="recent" data-action="island-recent" data-idx="${i}">
              ${ICONS.clock}
              <span style="flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(r.q)}</span>
              <span style="font-size:11px;color:#A3A39D">${esc(r.meta || '全部')}</span>
              <span class="enter mono" style="font-size:12px;color:#CFCFC9">↵</span>
            </button>
          `).join('') : '<div style="padding:10px;font-size:12.5px;color:#8E8E88">输入关键词后按回车检索全部档案，支持拼音与中英混排。</div>'}
        </div>
        <div style="margin-top:auto;display:flex;align-items:center;justify-content:space-between;gap:12px;padding:0 10px;font-size:12px;color:#A3A39D">
          <span>按时间排序 · 支持拼音与中英混排</span>
          <button type="button" data-action="island-submit" style="border:0;background:none;color:#F4F4F2;display:flex;align-items:center;gap:6px;cursor:pointer;font-size:12px">查看全部结果<span class="mono" style="padding:2px 6px;border-radius:6px;background:rgba(255,255,255,.10)">↵</span></button>
        </div>
      </div>
    `}
  </div>`;
}

function renderMessageBody(m) {
  const c = STATE.chat;
  const parts = [];
  if (m.reply_preview) {
    const rp = m.reply_preview;
    const who = rp.sender_name ? `${esc(rp.sender_name)}：` : '';
    const act = rp.msg_id ? ` data-action="jump-msg" data-id="${Number(rp.msg_id)}"` : '';
    parts.push(`<button type="button" class="quote"${act} aria-label="定位到被引用的原消息">${ICONS.reply}<span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${who}${renderWeChatEmoji(esc(rp.text || ''))}</span></button>`);
  }

  const text = (m.text || '').trim();
  const rich = parseRichPrefix(text);
  if (rich && rich.tag === '转账') {
    const amtMatch = !rich.amount ? rich.rest.match(/(¥|￥|\$)?\s*([0-9]+(?:\.[0-9]+)?)/) : null;
    const amt = rich.amount || (amtMatch ? ('¥' + amtMatch[2]) : '转账');
    const memo = rich.amount
      ? rich.rest
      : rich.rest.replace(/(¥|￥|\$)?\s*[0-9]+(?:\.[0-9]+)?/, '').replace(/^[·\-\s]+/, '').trim();
    const stLabel = m.transfer_status || (rich.sub && rich.sub !== '转账' ? rich.sub : '已记录');
    const stGood = stLabel === '已收款' || stLabel === '已领取';
    parts.push(`<button type="button" class="sheen" data-action="open-ledger-tab" data-tab="1" style="width:310px;max-width:100%;display:flex;align-items:center;gap:14px;padding:14px 16px;border:0;border-radius:16px;background:var(--surface-soft);color:var(--ink);text-align:left;cursor:pointer">
      <span aria-hidden="true" style="flex:0 0 40px;width:40px;height:40px;border-radius:50%;display:flex;align-items:center;justify-content:center;background:var(--ink);color:var(--bg)">${ICONS.yen}</span>
      <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:3px">
        <span class="mono" style="font-size:18px;font-weight:500;letter-spacing:-.01em">${esc(amt)}</span>
        <span style="font-size:12px;color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(memo || (m.outgoing ? '我发起的转账' : '转账给我'))}</span>
      </span>
      <span style="flex:0 0 auto;padding:4px 8px;border-radius:8px;background:${stGood ? 'var(--accent-bg)' : 'var(--warn-bg)'};color:${stGood ? 'var(--accent-ink)' : 'var(--warn-ink)'};font-size:11.5px;font-weight:500">${esc(stLabel)}</span>
    </button>`);
  } else if (rich && rich.tag === '微信红包') {
    const stLabel = m.transfer_status || '红包';
    const expired = stLabel.includes('过期') || stLabel.includes('结束');
    parts.push(`<button type="button" class="sheen" data-action="open-ledger-tab" data-tab="2" style="width:310px;max-width:100%;display:flex;align-items:center;gap:14px;padding:14px 16px;border:0;border-radius:16px;background:var(--surface-soft);color:var(--ink);text-align:left;cursor:pointer">
      <svg width="28" height="34" viewBox="0 0 32 40" aria-hidden="true" style="flex:0 0 28px"><rect x="1" y="1" width="30" height="38" rx="6" fill="${expired ? '#D6D6D0' : '#B4442B'}"></rect><path d="M1 13 Q16 23 31 13" fill="none" stroke="${expired ? '#BDBDB6' : '#8E3220'}" stroke-width="1.6"></path><circle cx="16" cy="18" r="4.5" fill="${expired ? '#ECECE8' : '#E8C27A'}"></circle></svg>
      <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:3px">
        <span class="serif" style="font-size:15px;font-weight:600;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(rich.rest || '恭喜发财，大吉大利')}</span>
        <span style="font-size:12px;color:var(--muted)">微信红包</span>
      </span>
      <span style="flex:0 0 auto;padding:4px 8px;border-radius:8px;background:${expired ? '#E4E4DF' : 'var(--accent-bg)'};color:${expired ? 'var(--muted)' : 'var(--accent-ink)'};font-size:11.5px;font-weight:500">${esc(stLabel)}</span>
    </button>`);
  } else if (rich && (rich.tag === '链接' || rich.tag === '公众号文章')) {
    parts.push(`<div class="sheen" style="width:400px;max-width:100%;display:flex;flex-direction:column;gap:6px;padding:14px 16px;border-radius:16px;background:var(--surface-soft);color:var(--ink)">
      <span style="font-size:11.5px;color:var(--muted)">${esc(rich.tag)}</span>
      <span class="serif" style="font-size:15.5px;font-weight:600;line-height:1.5;word-break:break-word">${renderWeChatEmoji(esc(rich.rest || text))}</span>
    </div>`);
  } else if (text) {
    const color = m.recalled ? 'var(--muted-2)' : 'var(--ink-body)';
    const badge = rich ? `<span style="display:inline-block;margin-right:6px;padding:1px 7px;border-radius:7px;background:var(--surface-hover);color:var(--ink-sub);font-size:11.5px;font-weight:500">${esc(rich.tag)}</span>` : '';
    const bodyTxt = rich ? rich.rest : text;
    const payBadge = m.transfer_status ? ` <span style="display:inline-block;margin-left:6px;padding:1px 8px;border-radius:7px;background:var(--accent-bg);color:var(--accent-ink);font-size:11px;font-weight:500">${esc(m.transfer_status)}</span>` : '';
    parts.push(`<p style="margin:0;font-size:15px;line-height:1.7;color:${color};white-space:pre-wrap;word-break:break-word">${badge}${renderWeChatEmoji(esc(bodyTxt))}${payBadge}</p>`);
  }

  const cleanSticker = safeSha256(m.sticker_sha256);
  if (cleanSticker) {
    parts.push(`<div><img class="msg-sticker" src="/blob/${cleanSticker}" loading="lazy" alt="表情" data-action="lightbox" data-url="/blob/${cleanSticker}"></div>`);
  }

  for (const a of (m.attachments || [])) {
    if (a.blob_status === 'purged') {
      parts.push(`<span class="kind-pill" style="align-self:flex-start;background:var(--surface-hover);color:var(--muted)">原件已由主人清理</span>`);
      continue;
    }
    const sha = safeSha256(a.blob_sha256);
    if (!sha) {
      parts.push(`<span class="kind-pill" style="align-self:flex-start;background:var(--surface-hover);color:var(--muted)">附件未下载</span>`);
      continue;
    }
    const url = '/blob/' + sha;
    if (a.role === 'image') {
      const ocrKey = `${m.id}:${sha}`;
      const ocrOpen = !!c.expandedOcr[ocrKey];
      const ocrLines = (a.ocr_text || '').trim() ? a.ocr_text.trim().split(/\r?\n/).filter(Boolean) : [];
      const qual = a.quality === 'thumb' ? '缩略图' : '原图';
      const metaBits = [qual, a.bytes ? fmtBytes(a.bytes) : '', a.mime ? a.mime.replace('image/', '').toUpperCase() : ''].filter(Boolean).join(' · ');
      parts.push(`<figure class="msg-img-wrap sheen" data-action="lightbox" data-url="${url}"><img src="${url}" loading="lazy" alt="${esc(a.filename || '图片')}"></figure>`);
      parts.push(`<div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px">
        ${ocrLines.length ? `<button type="button" class="chip ${ocrOpen ? 'on' : ''}" data-action="toggle-ocr" data-key="${esc(ocrKey)}" aria-expanded="${ocrOpen}">${ICONS.ocr}图片文字 · ${ocrLines.length} 行</button>` : ''}
        <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc(metaBits)}</span>
      </div>`);
      if (ocrLines.length && ocrOpen) {
        parts.push(`<div class="island-in" style="max-width:440px;padding:12px 14px;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;line-height:1.8;color:var(--ink-sub);white-space:pre-wrap">${esc(a.ocr_text.trim())}</div>`);
      }
    } else if (a.role === 'voice') {
      const audId = `aud-${Number(m.id)}`;
      const isPlaying = c.playingVoiceId === audId;
      const vCollapsed = !!c.collapsedVoice[m.id];
      const segs = parseJsonArr(a.transcript_segments_json);
      const hasTranscript = segs.length > 0 || !!(a.transcript_text && a.transcript_text.trim());
      parts.push(`<div class="voice-card" data-voice-wrap="${audId}">
        <audio id="${audId}" preload="none" src="${url}"></audio>
        <button type="button" class="voice-play" data-action="toggle-voice-play" data-target="${audId}" aria-label="${isPlaying ? '暂停语音' : '播放语音'}">${isPlaying ? ICONS.pause : ICONS.play}</button>
        <div class="voice-bars" data-action="seek-voice-bar" data-target="${audId}" aria-hidden="true">
          ${VOICE_BAR_HEIGHTS.map((h, i) => `<span class="bar ${isPlaying ? 'live' : ''}" data-bar-idx="${i}" style="height:${h}px;animation-delay:${(i % 7) * 90}ms"></span>`).join('')}
        </div>
        <span class="mono" data-voice-dur="${audId}" style="font-size:12px;color:var(--muted)">${esc(fmtDuration(a.duration_ms))}</span>
      </div>`);
      if (hasTranscript) {
        parts.push(`<button type="button" data-action="toggle-voice-text" data-id="${Number(m.id)}" aria-expanded="${!vCollapsed}" style="align-self:flex-start;display:flex;align-items:center;gap:6px;height:30px;padding:0 4px;border:0;background:transparent;color:var(--muted);font-size:12.5px;cursor:pointer">语音转写${a.enrich_model ? ` · ${esc(a.enrich_model)}` : ''}<span style="display:inline-flex;transform:rotate(${vCollapsed ? '0deg' : '180deg'});transition:transform .45s var(--press)">${ICONS.chevDown}</span></button>`);
        if (!vCollapsed) {
          const segHtml = segs.length
            ? segs.map(sg => `<div style="display:flex;gap:8px;align-items:baseline"><button type="button" class="seg-time mono" style="font-size:11.5px" data-action="seek-audio" data-target="${audId}" data-sec="${Number(sg.start_ms || 0) / 1000}">${esc(fmtSecClock((sg.start_ms || 0) / 1000))}</button><span>${esc(sg.text || '')}</span></div>`).join('')
            : `<div>${esc(a.transcript_text)}</div>`;
          parts.push(`<div class="island-in" style="display:flex;flex-direction:column;gap:4px;max-width:520px;font-size:14px;line-height:1.7;color:var(--ink-sub)">${segHtml}</div>`);
        }
      }
    } else if (a.role === 'video') {
      const isThumb = a.quality === 'thumb' || (a.mime && a.mime.startsWith('image/'));
      if (isThumb) {
        parts.push(`<figure class="msg-img-wrap sheen" data-action="lightbox" data-url="${url}"><img src="${url}" loading="lazy" alt="视频封面"></figure><span class="kind-pill" style="align-self:flex-start;background:var(--surface-hover);color:var(--muted)">视频封面 · 原视频未下载</span>`);
      } else {
        const tsha = safeSha256(a.thumb_sha256);
        const poster = tsha ? ` poster="/blob/${tsha}"` : '';
        parts.push(`<video class="msg-video" controls preload="metadata"${poster} src="${url}"></video>`);
      }
    } else {
      parts.push(`<a class="sheen" href="${url}?raw=1" target="_blank" rel="noopener noreferrer" style="display:inline-flex;align-items:center;gap:12px;max-width:380px;padding:12px 14px;border-radius:14px;background:var(--surface-soft);color:var(--ink)">
        <span style="flex:0 0 36px;width:36px;height:36px;border-radius:10px;display:flex;align-items:center;justify-content:center;background:var(--surface);color:var(--ink-sub)">${ICONS.file}</span>
        <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:2px">
          <span style="font-size:13.5px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(a.filename || sha.slice(0, 12))}</span>
          <span class="mono" style="font-size:11px;color:var(--muted-2)">${esc([a.bytes ? fmtBytes(a.bytes) : '', a.mime || '文件'].filter(Boolean).join(' · '))}</span>
        </span>
      </a>`);
    }
  }

  if (m.forwarded_json) {
    const items = parseJsonArr(m.forwarded_json);
    if (items.length) {
      const previewItems = items.slice(0, 4).map(it =>
        `<span><span style="color:var(--muted-2)">${esc(it.sender || '未知')}：</span>${renderWeChatEmoji(esc((it.text || '').slice(0, 140)))}</span>`
      ).join('');
      const extra = items.length > 4
        ? `<details style="margin-top:4px"><summary style="cursor:pointer;font-size:12px;color:var(--muted)">展开其余 ${items.length - 4} 条</summary><div style="display:flex;flex-direction:column;gap:6px;margin-top:6px;font-size:13px;line-height:1.6;color:var(--ink-sub)">${items.slice(4).map(it => `<span><span style="color:var(--muted-2)">${esc(it.sender || '未知')}：</span>${renderWeChatEmoji(esc(it.text || ''))}</span>`).join('')}</div></details>`
        : '';
      parts.push(`<div class="sheen" style="width:420px;max-width:100%;padding:14px 16px;border-radius:16px;background:var(--surface-soft);display:flex;flex-direction:column;gap:10px">
        <div style="display:flex;align-items:center;gap:8px;color:var(--ink-sub)">${ICONS.layers}<span style="font-size:14px;font-weight:600;color:var(--ink)">合并转发</span><span class="mono" style="margin-left:auto;font-size:11px;color:var(--muted-2)">${items.length} 条</span></div>
        <div style="display:flex;flex-direction:column;gap:6px;font-size:13px;line-height:1.6;color:var(--ink-sub)">${previewItems}</div>
        ${extra}
      </div>`);
    }
  }

  const tags = parseJsonArr(m.tags_json);
  if (m.note || tags.length) {
    parts.push(`<div style="display:flex;flex-wrap:wrap;align-items:center;gap:6px;margin-top:2px">
      ${m.note ? `<span style="display:inline-flex;align-items:center;gap:5px;padding:4px 10px;border-radius:8px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:12px;color:var(--ink-sub)">${ICONS.pen}${esc(m.note)}</span>` : ''}
      ${tags.map(t => `<span style="padding:4px 9px;border-radius:8px;background:var(--surface-hover);font-size:12px;color:var(--ink-sub)">#${esc(t)}</span>`).join('')}
    </div>`);
  }

  return parts.join('');
}

function renderChatTimeline(curRoom) {
  const c = STATE.chat;
  if (!curRoom) {
    return `<section aria-label="会话内容" class="convo detail-pane" style="align-items:center;justify-content:center;color:var(--muted)">
      ${renderDynamicIsland(null)}
      <div style="text-align:center;display:flex;flex-direction:column;gap:10px;padding:24px">
        <p class="serif" style="margin:0;font-size:22px;color:var(--ink)">选择左侧会话开始阅读</p>
        <p style="margin:0;font-size:13.5px;color:var(--muted)">按 <span class="mono">⌘K</span> 随时检索全部离线档案</p>
      </div>
    </section>`;
  }
  const meta = curRoom.kind === 'group'
    ? `${curRoom.member_count || 0} 位成员 · ${Number(curRoom.message_count || 0).toLocaleString('en-US')} 条消息`
    : curRoom.kind === 'person'
      ? `${curRoom.region ? curRoom.region + ' · ' : ''}${Number(curRoom.message_count || 0).toLocaleString('en-US')} 条消息`
      : curRoom.kind === 'biz'
        ? `公众号 · ${Number(curRoom.message_count || 0).toLocaleString('en-US')} 条推送`
        : `服务 · ${Number(curRoom.message_count || 0).toLocaleString('en-US')} 条`;

  const playRise = !!c.animateTimeline;
  c.animateTimeline = false;
  let lastDay = '';
  const rowsHtml = c.messages.map((m, i) => {
    const day = fmtDayDivider(m.sent_ts);
    let divider = '';
    if (day !== lastDay) {
      lastDay = day;
      divider = `<div aria-hidden="true" style="display:flex;align-items:center;gap:14px;margin:12px 0 10px;color:var(--muted-2)">
        <span style="flex:1;height:1px;background:var(--line)"></span>
        <span class="mono" style="font-size:11px;letter-spacing:.06em">${esc(day)}</span>
        <span style="flex:1;height:1px;background:var(--line)"></span>
      </div>`;
    }
    const isSys = m.msg_type === 10000 || m.msg_type === 10002;
    if (isSys) {
      return `${divider}<p style="align-self:center;margin:4px 0 8px;font-size:12px;color:var(--muted-2);text-align:center">${renderWeChatEmoji(esc(m.text || ''))}</p>`;
    }
    const isMe = !!m.outgoing;
    const dispName = isMe ? '我' : (m.sender_name || m.sender);
    const animDelay = (playRise && i < 10) ? `animation-delay:${i * 45}ms` : '';
    const isAnchor = c.anchorId === m.id;
    const isSel = c.infoOpen && c.panel === 'msg' && c.activeMsgId === m.id;
    const msgCls = isAnchor ? 'msg anchor' : (isSel ? 'msg selmsg' : ((playRise && i < 10) ? 'msg rise' : 'msg'));
    return `${divider}<article id="msg-${Number(m.id)}" class="${msgCls}" style="${animDelay}">
      ${isMe
        ? avatarHtml(m.sender_avatar, '我', 36, 11, true)
        : `<button type="button" class="av-btn" data-action="open-member" data-handle="${esc(m.sender)}" aria-label="查看${esc(dispName)}的资料">${avatarHtml(m.sender_avatar, dispName, 36, 11)}</button>`}
      <div style="flex:1;min-width:0;display:flex;flex-direction:column;gap:6px">
        <div style="display:flex;flex-wrap:wrap;align-items:baseline;gap:8px">
          ${isMe
            ? `<span class="nm me" style="cursor:default">我</span>`
            : `<button type="button" class="nm" data-action="open-member" data-handle="${esc(m.sender)}">${esc(dispName)}</button>`}
          <button type="button" class="ts" data-action="open-msg-detail" data-id="${Number(m.id)}" aria-label="消息详情">${esc(fmtClock(m.sent_ts))}</button>
          ${m.recalled ? `<span style="padding:2px 8px;border-radius:7px;background:var(--warn-bg);color:var(--warn-ink);font-size:11px">已撤回 · 原文已保留</span>` : ''}
        </div>
        ${renderMessageBody(m)}
      </div>
      <div class="msg-tools" role="toolbar" aria-label="消息操作">
        <button type="button" aria-label="消息详情" data-action="open-msg-detail" data-id="${Number(m.id)}">${ICONS.info}</button>
        <button type="button" aria-label="备注与标签" data-action="open-msg-note" data-id="${Number(m.id)}">${ICONS.pen}</button>
        <button type="button" aria-label="定位并高亮" data-action="locate-msg" data-id="${Number(m.id)}">${ICONS.locate}</button>
        <button type="button" class="danger" aria-label="永久删除此消息" data-action="ask-delete-msg" data-id="${Number(m.id)}">${ICONS.trash}</button>
      </div>
    </article>`;
  }).join('');

  return `<section aria-label="会话内容" class="convo detail-pane">
    <header class="convo-head" style="flex:0 0 auto;height:72px;display:flex;align-items:center;justify-content:space-between;gap:12px;padding:0 16px 0 28px;border-bottom:1px solid var(--line-soft)">
      <div style="flex:1;display:flex;align-items:center;gap:10px;min-width:0">
        <button type="button" class="icon-btn back-btn" aria-label="返回会话列表" data-action="chat-back" style="flex:0 0 40px;width:40px;height:40px;margin-left:-6px">${ICONS.back}</button>
        ${avatarHtml(curRoom.avatar_sha256, curRoom.title, 36, 11)}
        <div style="flex:1;display:flex;flex-direction:column;gap:3px;min-width:0">
          <h2 style="margin:0;font-size:16px;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis">${esc(curRoom.title)}</h2>
          <span class="mono" style="font-size:11px;color:var(--muted-2);white-space:nowrap;overflow:hidden;text-overflow:ellipsis">${esc(meta)}</span>
        </div>
      </div>
      <div style="flex:0 0 auto;display:flex;align-items:center;gap:2px">
        <button type="button" class="icon-btn" aria-label="在本会话中搜索" data-action="open-island">${ICONS.search}</button>
        ${curRoom.kind === 'group' ? `<button type="button" class="icon-btn ${c.infoOpen && c.panel === 'members' ? 'on' : ''}" aria-label="群成员" data-action="open-members">${ICONS.users}</button>` : ''}
        <button type="button" class="icon-btn ${c.infoOpen ? 'on' : ''}" aria-label="会话信息" aria-pressed="${c.infoOpen}" data-action="toggle-info">${ICONS.sidebar}</button>
      </div>
    </header>
    ${renderDynamicIsland(curRoom)}
    <div id="chatScroll" style="flex:1;min-height:0;overflow-y:auto">
      <div style="max-width:760px;margin:0 auto;padding:28px 28px 56px;display:flex;flex-direction:column;gap:4px">
        ${c.senderFilter ? `
          <div class="island-in" role="status" style="display:flex;align-items:center;gap:12px;margin-bottom:12px;padding:8px 8px 8px 12px;border-radius:16px;background:var(--ink);color:var(--dark-fg)">
            ${avatarHtml(c.senderFilter.avatar, c.senderFilter.name, 28, 9)}
            <span style="flex:1;min-width:0;font-size:13.5px">只看 <strong>${esc(c.senderFilter.name)}</strong> 在本群的发言</span>
            <button type="button" data-action="clear-sender-filter" style="display:flex;align-items:center;gap:6px;height:36px;padding:0 12px;border:0;border-radius:11px;background:rgba(255,255,255,.10);color:var(--dark-fg);font-size:12.5px;cursor:pointer">显示全部${ICONS.closeXs}</button>
          </div>
        ` : ''}
        ${c.hasOlder ? `<button type="button" data-action="load-older-msgs" style="align-self:center;height:32px;padding:0 14px;border:0;border-radius:10px;background:transparent;color:var(--muted-2);font-size:12.5px;cursor:pointer">加载更早的消息</button>` : ''}
        ${rowsHtml || `<p class="island-in" style="align-self:center;margin:48px 0;font-size:14px;color:var(--muted)">${c.senderFilter ? `${esc(c.senderFilter.name)} 在本群暂无发言记录。` : '暂无消息记录。'}</p>`}
      </div>
    </div>
  </section>`;
}

function renderChatInfoDrawer(curRoom) {
  const c = STATE.chat;
  if (!c.infoOpen || !curRoom) return '';
  const viewCls = c.panelFlip ? 'view-a' : 'view-b';
  let inner = '';

  if (c.panel === 'info') {
    const kindLabel = curRoom.kind === 'group'
      ? `群聊 · ${curRoom.member_count || c.members.length || 0} 位成员`
      : curRoom.kind === 'person'
        ? `个人${curRoom.region ? ' · ' + curRoom.region : ''}`
        : curRoom.kind === 'biz' ? '公众号' : '系统服务';
    const labels = parseJsonArr(curRoom.labels_json);
    const roomSol = STATE.solitaires.find(s => s.room_id === curRoom.room_id);
    const gridMembers = c.members.slice(0, 7);
    const extraCount = Math.max(0, (curRoom.member_count || c.members.length) - gridMembers.length);

    inner = `<div class="${viewCls}" style="display:flex;flex-direction:column;gap:24px;padding:26px 22px">
      <div style="display:flex;flex-direction:column;align-items:flex-start;gap:10px">
        ${avatarHtml(curRoom.avatar_sha256, curRoom.title, 56, 17)}
        <div style="display:flex;flex-direction:column;gap:4px">
          <span class="serif" style="font-size:19px;font-weight:600">${esc(curRoom.title)}</span>
          <span style="font-size:12.5px;color:var(--muted)">${esc(kindLabel)}</span>
        </div>
      </div>
      ${curRoom.announcement ? `
        <div style="display:flex;flex-direction:column;gap:8px">
          <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">群公告</span>
          <p style="margin:0;font-size:13.5px;line-height:1.75;color:var(--ink-body);white-space:pre-wrap">${esc(curRoom.announcement)}</p>
          ${(curRoom.announcement_editor || curRoom.announcement_ts) ? `<span class="mono" style="font-size:11px;color:var(--muted-2)">${esc([curRoom.announcement_editor, curRoom.announcement_ts ? fmtTs(curRoom.announcement_ts) : ''].filter(Boolean).join(' · '))}</span>` : ''}
        </div>
      ` : ''}
      ${curRoom.kind === 'group' && c.members.length ? `
        <div style="display:flex;flex-direction:column;gap:10px">
          <div style="display:flex;align-items:center;justify-content:space-between">
            <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">成员 ${curRoom.member_count || c.members.length}</span>
            <button type="button" data-action="open-members" style="display:flex;align-items:center;gap:2px;height:30px;padding:0 6px 0 10px;border:0;border-radius:9px;background:transparent;font-size:12px;color:var(--ink-sub);cursor:pointer">全部${ICONS.next}</button>
          </div>
          <div style="display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:8px 6px">
            ${gridMembers.map(mb => `
              <button type="button" class="tile-btn" data-action="open-member" data-handle="${esc(mb.member_id)}" aria-label="查看${esc(mb.display_name)}的资料">
                ${avatarHtml(mb.avatar_sha256, mb.display_name, 44, 14)}
                <span style="font-size:11.5px;color:var(--ink-sub);max-width:100%;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(mb.display_name)}</span>
              </button>
            `).join('')}
            ${extraCount > 0 ? `
              <button type="button" class="tile-btn" data-action="open-members" aria-label="查看全部成员">
                <span class="av-box" style="width:44px;height:44px;border-radius:14px;font-size:12px;font-weight:500;background:var(--surface);color:var(--muted);box-shadow:inset 0 0 0 1px var(--ring)">+${extraCount}</span>
                <span style="font-size:11.5px;color:var(--ink-sub)">全部</span>
              </button>
            ` : ''}
          </div>
        </div>
      ` : ''}
      ${roomSol ? `
        <button type="button" class="sheen" data-action="nav" data-route="archive" style="display:flex;align-items:center;gap:12px;padding:12px 14px;border:0;border-radius:14px;background:var(--surface-soft);color:var(--ink);text-align:left;cursor:pointer">
          ${ICONS.listCheck}
          <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:2px">
            <span style="font-size:13.5px;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">群接龙 · ${esc(roomSol.title || roomSol.header || '接龙')}</span>
            <span style="font-size:11.5px;color:var(--muted)">${esc(fmtDate(roomSol.active_ts))}</span>
          </span>
        </button>
      ` : ''}
      <div style="display:flex;flex-direction:column;gap:10px">
        <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">归档</span>
        <div class="kv">
          <span>消息</span><span class="mono">${Number(curRoom.message_count || 0).toLocaleString('en-US')}</span>
          ${curRoom.first_ts ? `<span>最早</span><span class="mono">${esc(fmtDate(curRoom.first_ts))}</span>` : ''}
          ${curRoom.signature ? `<span>签名</span><span>${esc(curRoom.signature)}</span>` : ''}
          ${curRoom.region ? `<span>地区</span><span>${esc(curRoom.region)}</span>` : ''}
          ${labels.length ? `<span>标签</span><span>${esc(labels.join('、'))}</span>` : ''}
          ${curRoom.owner ? `<span>群主</span><span>${esc(curRoom.owner)}</span>` : ''}
          <span>会话 ID</span><span class="mono" style="font-size:11px;color:var(--muted)">${esc(curRoom.room_id)}</span>
        </div>
      </div>
      ${curRoom.kind === 'person' ? `<button type="button" class="btn-soft fill" data-action="open-member" data-handle="${esc(curRoom.room_id)}">查看联系人资料与共同群</button>` : ''}
    </div>`;
  } else if (c.panel === 'members') {
    const mq = c.memberQuery.trim().toLowerCase();
    const list = c.members.filter(mb => {
      if (!mq) return true;
      return (mb.display_name || '').toLowerCase().includes(mq)
        || (mb.room_nickname || '').toLowerCase().includes(mq)
        || (mb.member_id || '').toLowerCase().includes(mq);
    });
    inner = `<div class="${viewCls}" style="display:flex;flex-direction:column">
      <div style="display:flex;align-items:center;gap:4px;padding:14px 14px 8px 10px">
        <button type="button" class="icon-btn" aria-label="返回会话信息" data-action="panel-info">${ICONS.back}</button>
        <span style="font-size:15px;font-weight:600">群成员</span>
        <span class="mono" style="margin-left:6px;font-size:12px;color:var(--muted-2)">${c.members.length}</span>
      </div>
      <div style="padding:0 16px 10px">
        <label class="search-box" style="height:40px;border-radius:12px">
          ${ICONS.searchSm}
          <span class="sr">查找成员</span>
          <input id="memberFilterInput" type="text" value="${esc(c.memberQuery)}" placeholder="名字、群昵称或 ID" autocomplete="off">
        </label>
      </div>
      <div role="list" style="display:flex;flex-direction:column;gap:2px;padding:0 10px 16px">
        ${list.map(mb => `
          <button type="button" role="listitem" class="mrow" data-action="open-member" data-handle="${esc(mb.member_id)}">
            ${avatarHtml(mb.avatar_sha256, mb.display_name, 36, 11)}
            <span style="flex:1;min-width:0;display:flex;flex-direction:column;gap:2px">
              <span style="display:flex;align-items:center;gap:6px;font-size:14px;font-weight:500;color:var(--ink)">
                <span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(mb.display_name)}</span>
                ${mb.is_owner ? '<span style="padding:1px 6px;border-radius:6px;background:var(--ink);color:var(--bg);font-size:10.5px;font-weight:500">群主</span>' : ''}
              </span>
              <span style="font-size:12px;color:var(--muted-2);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${esc(mb.room_nickname ? '群昵称 · ' + mb.room_nickname : mb.member_id)}</span>
            </span>
            <span class="chev">${ICONS.next}</span>
          </button>
        `).join('') || '<div style="padding:18px;text-align:center;font-size:13px;color:var(--muted-2)">未找到成员</div>'}
      </div>
    </div>`;
  } else if (c.panel === 'member' && c.activeMember) {
    const p = c.activeMember;
    const name = p.remark || p.nickname || p.display_name || p.handle;
    const labels = parseJsonArr(p.labels_json);
    const hasDm = !!STATE.roomById[p.handle] && p.handle !== curRoom.room_id;
    const memberEntry = c.members.find(x => x.member_id === p.handle);
    const isOwner = memberEntry ? memberEntry.is_owner : (curRoom.owner === p.handle);
    const roomNick = memberEntry ? memberEntry.room_nickname : null;
    const hasProfile = !!(p.alias_id || p.region || p.signature || labels.length || p.nickname || p.remark);
    inner = `<div class="${viewCls}" style="display:flex;flex-direction:column">
      <div style="display:flex;align-items:center;gap:4px;padding:14px 14px 0 10px">
        <button type="button" class="icon-btn" aria-label="返回" data-action="${curRoom.kind === 'group' ? 'open-members' : 'panel-info'}">${ICONS.back}</button>
        <span style="font-size:13px;color:var(--muted)">${curRoom.kind === 'group' ? '群成员' : '会话信息'}</span>
      </div>
      <div style="display:flex;flex-direction:column;gap:22px;padding:10px 22px 28px">
        <div style="display:flex;flex-direction:column;align-items:flex-start;gap:12px">
          ${avatarHtml(p.avatar_sha256, name, 64, 19)}
          <div style="display:flex;flex-direction:column;gap:5px">
            <span style="display:flex;align-items:center;gap:8px">
              <span class="serif" style="font-size:21px;font-weight:600">${esc(name)}</span>
              ${isOwner ? '<span style="padding:2px 7px;border-radius:6px;background:var(--ink);color:var(--bg);font-size:11px;font-weight:500">群主</span>' : ''}
            </span>
            ${roomNick ? `<span style="font-size:12.5px;color:var(--muted)">群昵称 · ${esc(roomNick)}</span>` : `<span class="mono" style="font-size:11.5px;color:var(--muted-2)">${esc(p.handle)}</span>`}
          </div>
        </div>
        ${hasProfile ? `
          <div class="kv">
            ${p.alias_id ? `<span>微信号</span><span class="mono" style="font-size:12px">${esc(p.alias_id)}</span>` : ''}
            ${p.nickname && p.remark ? `<span>昵称</span><span>${esc(p.nickname)}</span>` : ''}
            ${p.region ? `<span>地区</span><span>${esc(p.region)}</span>` : ''}
            ${p.signature ? `<span>签名</span><span>${esc(p.signature)}</span>` : ''}
            ${labels.length ? `<span>标签</span><span>${esc(labels.join('、'))}</span>` : ''}
          </div>
        ` : `<p style="margin:0;padding:12px 14px;border-radius:12px;background:var(--surface-hover);font-size:12.5px;line-height:1.7;color:var(--ink-sub)">不在你的通讯录中，只有群内资料。</p>`}
        <div style="display:flex;flex-direction:column;gap:8px">
          ${curRoom.kind === 'group' ? `<button type="button" class="btn-dark" data-action="filter-sender-in-room" data-handle="${esc(p.handle)}" data-name="${esc(name)}" data-avatar="${esc(p.avatar_sha256 || '')}">${ICONS.chat}只看 TA 在本群的发言</button>` : ''}
          ${hasDm ? `<button type="button" class="btn-soft fill" data-action="open-room" data-room="${esc(p.handle)}">打开与 TA 的聊天记录</button>` : ''}
          <button type="button" class="btn-soft fill" data-action="search-sender-global" data-handle="${esc(p.handle)}" data-name="${esc(name)}">在全部档案中搜 TA 的消息</button>
        </div>
        ${(p.shared_rooms || []).length ? `
          <div style="display:flex;flex-direction:column;gap:6px">
            <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">共同群聊 ${p.shared_rooms.length}</span>
            ${p.shared_rooms.map(([rid, title]) => {
              const rm = STATE.roomById[rid];
              return `<button type="button" class="mrow" data-action="open-room" data-room="${esc(rid)}" style="padding:8px">
                ${avatarHtml(rm ? rm.avatar_sha256 : null, title, 32, 10)}
                <span style="flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-size:13.5px;color:var(--ink)">${esc(title)}</span>
                ${rid === curRoom.room_id ? '<span style="font-size:11.5px;color:var(--muted-2)">当前</span>' : ''}
                <span class="chev">${ICONS.next}</span>
              </button>`;
            }).join('')}
          </div>
        ` : ''}
      </div>
    </div>`;
  } else if (c.panel === 'msg') {
    const m = c.messages.find(x => x.id === c.activeMsgId);
    if (!m) {
      inner = `<div style="padding:26px 22px;font-size:13px;color:var(--muted)">未选中消息</div>`;
    } else {
      const dispName = m.outgoing ? '我' : (m.sender_name || m.sender);
      const tags = parseJsonArr(m.tags_json);
      const att = (m.attachments || []).find(a => safeSha256(a.blob_sha256)) || (m.attachments || [])[0];
      const attSha = att ? safeSha256(att.blob_sha256) : '';
      const recLabel = att && att.ocr_text ? `图片文字${att.enrich_model ? ' · ' + att.enrich_model : ''}`
        : (att && att.transcript_text ? `语音转写${att.enrich_model ? ' · ' + att.enrich_model : ''}` : '');
      const recText = att ? (att.ocr_text || att.transcript_text || '') : '';
      inner = `<div class="${viewCls}" style="display:flex;flex-direction:column">
        <div style="display:flex;align-items:center;gap:4px;padding:14px 14px 0 10px">
          <button type="button" class="icon-btn" aria-label="返回会话信息" data-action="panel-info">${ICONS.back}</button>
          <span style="font-size:15px;font-weight:600">消息详情</span>
        </div>
        <div style="display:flex;flex-direction:column;gap:20px;padding:12px 22px 28px">
          <div style="display:flex;align-items:center;gap:12px">
            ${avatarHtml(m.sender_avatar, dispName, 40, 12, !!m.outgoing)}
            <div style="display:flex;flex-direction:column;gap:3px;min-width:0">
              <span style="font-size:14px;font-weight:600">${esc(dispName)}</span>
              <span style="font-size:12px;color:var(--muted)">${m.outgoing ? '我发出的消息' : esc(m.sender)}</span>
            </div>
          </div>
          ${m.text ? `<p style="margin:0;padding:12px 14px;border-radius:12px;background:var(--surface-hover);font-size:13.5px;line-height:1.7;color:var(--ink-body);white-space:pre-wrap;word-break:break-word">${renderWeChatEmoji(esc(m.text))}</p>` : ''}
          ${m.recalled ? `<p style="margin:0;padding:10px 12px;border-radius:10px;background:var(--warn-bg);font-size:12.5px;line-height:1.6;color:#5C3A00">对方撤回了这条消息。撤回前它已被归档，档案保留了原文。</p>` : ''}
          <div style="display:flex;flex-direction:column;gap:10px">
            <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">消息</span>
            <div class="kv">
              <span>类型</span><span>${esc(msgKindLabel(m))}</span>
              <span>发送时间</span><span class="mono" style="font-size:12px">${esc(fmtTsFull(m.sent_ts))}</span>
              <span>服务器 ID</span><span class="mono" style="font-size:11.5px">${m.server_id != null ? esc(m.server_id) : '—'}</span>
              <span>消息键</span><span class="mono" style="font-size:11px;color:var(--muted)">${esc(m.msg_key)}</span>
            </div>
          </div>
          ${att ? `
            <div style="display:flex;flex-direction:column;gap:10px">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">附件</span>
              <div style="display:flex;flex-direction:column;gap:12px;padding:14px;border-radius:14px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring)">
                <div style="display:flex;align-items:center;gap:10px">
                  <span style="flex:0 0 36px;width:36px;height:36px;border-radius:10px;display:flex;align-items:center;justify-content:center;background:var(--surface-hover);color:var(--ink-sub)">${ICONS.file}</span>
                  <span style="display:flex;flex-direction:column;gap:3px;min-width:0">
                    <span class="mono" style="font-size:12.5px;overflow-wrap:anywhere">${esc(att.filename || (attSha ? attSha.slice(0, 16) : att.role))}</span>
                    <span style="font-size:11.5px;color:var(--muted)">${esc([att.bytes ? fmtBytes(att.bytes) : '', att.mime || att.role].filter(Boolean).join(' · '))}</span>
                  </span>
                </div>
                <div class="kv">
                  <span>品质</span><span><span style="padding:2px 8px;border-radius:7px;background:${att.quality === 'thumb' ? 'var(--warn-bg)' : 'var(--accent-bg)'};color:${att.quality === 'thumb' ? 'var(--warn-ink)' : 'var(--accent-ink)'};font-size:11.5px">${att.quality === 'thumb' ? '缩略图' : '原件'}</span></span>
                  ${attSha ? `<span>SHA-256</span><span class="mono" style="font-size:11px">${esc(attSha.slice(0, 14) + '…' + attSha.slice(-8))}</span>` : ''}
                  <span>状态</span><span>${att.blob_status === 'purged' ? '已清除' : (attSha ? '已存档' : '缺失')}</span>
                </div>
                ${attSha ? `<div style="display:flex;gap:6px">
                  <a class="small-btn" href="/blob/${attSha}?raw=1" target="_blank" rel="noopener noreferrer">下载原件</a>
                  <button type="button" class="small-btn" data-action="copy-text" data-text="${esc(attSha)}" data-label="已复制 SHA-256">复制哈希</button>
                </div>` : ''}
              </div>
            </div>
          ` : ''}
          ${recText ? `
            <div style="display:flex;flex-direction:column;gap:8px">
              <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">${esc(recLabel)}</span>
              <p style="margin:0;padding:12px 14px;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;line-height:1.8;color:var(--ink-sub);white-space:pre-line">${esc(recText)}</p>
            </div>
          ` : ''}
          <div style="display:flex;flex-direction:column;gap:10px">
            <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">备注与标签</span>
            ${c.editingNote ? `
              <div style="display:flex;flex-direction:column;gap:8px">
                <input id="msgNoteInput" type="text" value="${esc(m.note || '')}" placeholder="输入备注（留空保存即清除）" style="height:40px;padding:0 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1.5px var(--ink);font-size:13px;outline:0">
                <div style="display:flex;gap:6px">
                  <button type="button" class="small-btn dark" data-action="save-msg-note" data-id="${Number(m.id)}">保存备注</button>
                  <button type="button" class="small-btn" data-action="cancel-msg-note">取消</button>
                </div>
              </div>
            ` : (m.note ? `
              <button type="button" data-action="edit-msg-note" style="display:flex;align-items:center;gap:8px;min-height:40px;padding:8px 12px;border:0;border-radius:12px;background:var(--surface);box-shadow:inset 0 0 0 1px var(--ring);font-size:13px;color:var(--ink-body);text-align:left;cursor:pointer">${ICONS.pen}<span>${esc(m.note)}</span></button>
            ` : `
              <button type="button" data-action="edit-msg-note" style="display:flex;align-items:center;gap:8px;height:40px;padding:0 12px;border:1px dashed #CFCFC9;border-radius:12px;background:transparent;font-size:13px;color:var(--muted);text-align:left;cursor:pointer">${ICONS.pen}<span>添加备注</span></button>
            `)}
            <div style="display:flex;flex-wrap:wrap;gap:6px">
              ${tags.map(tg => `
                <button type="button" data-action="remove-msg-tag" data-id="${Number(m.id)}" data-tag="${esc(tg)}" title="点击移除标签" style="display:inline-flex;align-items:center;gap:4px;height:30px;padding:0 10px;border:0;border-radius:9px;background:var(--surface-hover);font-size:12px;color:var(--ink-sub);cursor:pointer">#${esc(tg)} ×</button>
              `).join('')}
              ${c.editingTag ? `
                <div style="display:flex;gap:6px;width:100%">
                  <input id="msgTagInput" type="text" placeholder="新标签名" style="flex:1;min-width:0;height:32px;padding:0 10px;border:0;border-radius:9px;background:var(--surface);box-shadow:inset 0 0 0 1.5px var(--ink);font-size:12.5px;outline:0">
                  <button type="button" class="small-btn dark" style="height:32px" data-action="save-msg-tag" data-id="${Number(m.id)}">添加</button>
                  <button type="button" class="small-btn" style="height:32px" data-action="cancel-msg-tag">取消</button>
                </div>
              ` : `<button type="button" data-action="edit-msg-tag" style="height:30px;padding:0 10px;border:0;border-radius:9px;background:transparent;box-shadow:inset 0 0 0 1px var(--ring);font-size:12px;color:var(--muted);cursor:pointer">+ 标签</button>`}
            </div>
          </div>
          <div style="display:flex;flex-direction:column;gap:8px">
            <button type="button" class="line-btn" data-action="locate-msg" data-id="${Number(m.id)}">${ICONS.locate}在时间线中定位</button>
            <button type="button" class="line-btn" data-action="copy-msg-link" data-id="${Number(m.id)}">复制这条消息的档案链接</button>
          </div>
          <div style="display:flex;flex-direction:column;gap:8px;padding-top:18px;border-top:1px solid var(--line-soft)">
            <span style="font-size:11px;letter-spacing:.1em;color:var(--muted-2)">清理</span>
            ${attSha ? `<button type="button" class="line-btn" data-action="purge-blob" data-sha="${esc(attSha)}" data-id="${Number(m.id)}">清除附件原件，保留文字</button>` : ''}
            ${!c.confirmDelete ? `
              <button type="button" class="line-btn danger" data-action="ask-delete-msg" data-id="${Number(m.id)}">永久删除这条消息</button>
            ` : `
              <div class="island-in" role="alertdialog" aria-label="确认永久删除" style="display:flex;flex-direction:column;gap:10px;padding:14px;border-radius:14px;background:var(--danger-bg)">
                <span style="font-size:13.5px;font-weight:600;color:var(--danger-ink)">永久删除后无法恢复</span>
                <span style="font-size:12.5px;line-height:1.6;color:#5C1A10">消息文字、只被它引用的附件和检索记录都会一起删除。</span>
                <button type="button" data-action="toggle-block-rescan" role="checkbox" aria-checked="${c.blockRescan}" style="display:flex;align-items:center;gap:10px;min-height:36px;padding:0;border:0;background:none;font-size:12.5px;color:var(--ink-sub);text-align:left;cursor:pointer">
                  <span aria-hidden="true" style="flex:0 0 18px;width:18px;height:18px;border-radius:5px;display:flex;align-items:center;justify-content:center;background:${c.blockRescan ? 'var(--danger-ink)' : '#FFFFFF'};box-shadow:inset 0 0 0 1.5px var(--danger-ink);color:#FFFFFF">${c.blockRescan ? ICONS.check : ''}</span>
                  以后重新导入时也跳过它
                </button>
                <div style="display:flex;gap:8px">
                  <button type="button" class="small-btn" data-action="cancel-delete-msg" style="flex:1;background:#FFFFFF">取消</button>
                  <button type="button" class="small-btn" data-action="confirm-delete-msg" data-id="${Number(m.id)}" style="flex:1;background:var(--danger);color:#FFFFFF">删除</button>
                </div>
              </div>
            `}
          </div>
        </div>
      </div>`;
    }
  }

  return `<aside aria-label="会话信息" class="info-in info-pane">
    <button type="button" class="icon-btn drawer-close" aria-label="关闭侧栏" data-action="toggle-info" style="position:absolute;top:10px;right:10px;z-index:2">${ICONS.close}</button>
    ${inner}
  </aside>`;
}

function renderChatView() {
  const c = STATE.chat;
  const curRoom = c.activeRoom ? STATE.roomById[c.activeRoom] : null;
  return `<div class="shell ${c.detailMobile ? 'in-detail' : ''}">
    ${renderNavRail('chat')}
    ${renderChatRoomList()}
    ${renderChatTimeline(curRoom)}
    ${renderChatInfoDrawer(curRoom)}
  </div>`;
}

async function openRoom(roomId, opts = {}) {
  const c = STATE.chat;
  c.activeRoom = roomId;
  c.detailMobile = true;
  c.islandOpen = false;
  c.playingVoiceId = null;
  c.confirmDelete = false;
  c.editingNote = false;
  c.editingTag = false;
  if (!opts.keepSender) c.senderFilter = null;
  if (!opts.keepPanel) {
    c.panel = 'info';
    c.panelFlip = !c.panelFlip;
  }
  const params = new URLSearchParams({ limit: '60' });
  if (c.senderFilter && c.senderFilter.handle) params.set('sender', c.senderFilter.handle);
  const [rows, members] = await Promise.all([
    apiJson(`/api/rooms/${encodeURIComponent(roomId)}/messages?${params}`),
    (STATE.roomById[roomId] && STATE.roomById[roomId].kind === 'group')
      ? apiJson(`/api/rooms/${encodeURIComponent(roomId)}/members`).catch(() => [])
      : Promise.resolve([]),
  ]);
  c.messages = rows;
  c.hasOlder = rows.length >= 60;
  c.members = members;
  c.animateTimeline = true;
  renderApp();
  const sc = document.getElementById('chatScroll');
  if (sc && !opts.anchorId) sc.scrollTop = sc.scrollHeight;
}

async function loadOlderMessages() {
  const c = STATE.chat;
  if (!c.activeRoom || !c.messages.length) return;
  const first = c.messages[0];
  const params = new URLSearchParams({
    limit: '60',
    before_ts: String(first.sent_ts),
    before_seq: String(first.sort_seq),
    before_id: String(first.id),
  });
  if (c.senderFilter && c.senderFilter.handle) params.set('sender', c.senderFilter.handle);
  const sc = document.getElementById('chatScroll');
  const prevHeight = sc ? sc.scrollHeight : 0;
  const older = await apiJson(`/api/rooms/${encodeURIComponent(c.activeRoom)}/messages?${params}`);
  c.hasOlder = older.length >= 60;
  if (older.length) {
    c.messages = older.concat(c.messages);
    renderApp();
    const sc2 = document.getElementById('chatScroll');
    if (sc2) sc2.scrollTop = sc2.scrollHeight - prevHeight;
  } else {
    renderApp();
  }
}

async function openMessageContext(msgId, opts = {}) {
  const rows = await apiJson(`/api/messages/${Number(msgId)}/context?before=25&after=25`);
  if (!rows.length) {
    showToast('未找到该消息');
    return;
  }
  const target = rows.find(r => r.id === Number(msgId)) || rows[0];
  const c = STATE.chat;
  STATE.route = 'chat';
  history.replaceState(null, '', '#chat/msg/' + Number(msgId));
  c.activeRoom = target.room_id;
  c.detailMobile = true;
  c.senderFilter = null;
  c.messages = rows;
  c.hasOlder = true;
  c.anchorId = Number(msgId);
  c.animateTimeline = true;
  if (opts.openDetail) {
    c.infoOpen = true;
    c.panel = 'msg';
    c.activeMsgId = Number(msgId);
  }
  if (STATE.roomById[target.room_id] && STATE.roomById[target.room_id].kind === 'group') {
    c.members = await apiJson(`/api/rooms/${encodeURIComponent(target.room_id)}/members`).catch(() => []);
  }
  renderApp();
  setTimeout(() => {
    const el = document.getElementById('msg-' + Number(msgId));
    if (el) el.scrollIntoView({ behavior: 'smooth', block: 'center' });
  }, 40);
  clearTimeout(chatAnchorTimer);
  chatAnchorTimer = setTimeout(() => {
    STATE.chat.anchorId = null;
    const el = document.getElementById('msg-' + Number(msgId));
    if (el) el.classList.remove('anchor');
  }, 2600);
}

async function openMemberProfile(handle) {
  const c = STATE.chat;
  c.infoOpen = true;
  c.panel = 'member';
  c.panelFlip = !c.panelFlip;
  const fallback = c.members.find(m => m.member_id === handle);
  try {
    const prof = await apiJson(`/api/contacts/${encodeURIComponent(handle)}/profile`);
    c.activeMember = prof;
  } catch {
    c.activeMember = {
      handle,
      display_name: fallback ? fallback.display_name : handle,
      avatar_sha256: fallback ? fallback.avatar_sha256 : null,
      shared_rooms: [],
    };
  }
  renderApp();
}

function toggleVoicePlayback(audId) {
  const audio = document.getElementById(audId);
  if (!audio) return;
  if (STATE.chat.playingVoiceId && STATE.chat.playingVoiceId !== audId) {
    const prev = document.getElementById(STATE.chat.playingVoiceId);
    if (prev) prev.pause();
  }
  if (audio.paused) {
    audio.play().catch(() => showToast('音频无法播放'));
    STATE.chat.playingVoiceId = audId;
  } else {
    audio.pause();
    STATE.chat.playingVoiceId = null;
  }
  syncVoiceUi(audId, !audio.paused);
  audio.onended = () => {
    STATE.chat.playingVoiceId = null;
    syncVoiceUi(audId, false);
  };
  audio.ontimeupdate = () => {
    const wrap = document.querySelector(`[data-voice-wrap="${audId}"]`);
    if (!wrap || !audio.duration) return;
    const ratio = audio.currentTime / audio.duration;
    const bars = wrap.querySelectorAll('.bar');
    const lit = Math.round(ratio * bars.length);
    bars.forEach((b, i) => b.classList.toggle('played', i < lit));
  };
}

function syncVoiceUi(audId, playing) {
  const wrap = document.querySelector(`[data-voice-wrap="${audId}"]`);
  if (!wrap) return;
  const btn = wrap.querySelector('.voice-play');
  if (btn) {
    btn.innerHTML = playing ? ICONS.pause : ICONS.play;
    btn.setAttribute('aria-label', playing ? '暂停语音' : '播放语音');
  }
  wrap.querySelectorAll('.bar').forEach(b => b.classList.toggle('live', playing));
}
