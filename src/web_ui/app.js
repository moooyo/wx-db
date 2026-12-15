/* wx-db Ink & White Archive — app renderer, event router, keyboard & upload handlers */
let senderAcTimer = null;
let momentsSearchTimer = null;
let articlesSearchTimer = null;

function renderApp() {
  const root = document.getElementById('app');
  if (!root) return;
  const activeEl = document.activeElement;
  const focusId = activeEl && activeEl.id ? activeEl.id : null;
  const selStart = activeEl && typeof activeEl.selectionStart === 'number' ? activeEl.selectionStart : null;
  const selEnd = activeEl && typeof activeEl.selectionEnd === 'number' ? activeEl.selectionEnd : null;

  let html = '';
  if (STATE.route === 'login') html = renderLoginView();
  else if (STATE.route === 'search') html = renderSearchView();
  else if (STATE.route === 'moments') html = renderMomentsView();
  else if (STATE.route === 'articles') html = renderArticlesView();
  else if (STATE.route === 'ledger') html = renderLedgerView();
  else if (STATE.route === 'archive') html = renderArchiveView();
  else html = renderChatView();

  root.innerHTML = html;

  // Bind moments infinite scroll if active
  const mScroll = document.getElementById('momentsScroll');
  if (mScroll) {
    mScroll.addEventListener('scroll', () => {
      const mv = STATE.moments;
      const showTop = mScroll.scrollTop > 520;
      if (showTop !== mv.showTop) {
        mv.showTop = showTop;
        renderApp();
      }
      if (!mv.searchRes && mv.hasMore && !mv.loading && mv.rows.length) {
        if (mScroll.scrollHeight - mScroll.scrollTop - mScroll.clientHeight < 360) {
          loadMoments(mv.rows[mv.rows.length - 1].posted_ts);
        }
      }
    });
  }

  // Bind MHTML drag-and-drop on articles dropzone
  const dz = document.getElementById('mhtmlDropZone');
  if (dz) {
    dz.addEventListener('dragover', ev => { ev.preventDefault(); dz.classList.add('over'); });
    dz.addEventListener('dragleave', () => dz.classList.remove('over'));
    dz.addEventListener('drop', ev => {
      ev.preventDefault();
      dz.classList.remove('over');
      const file = ev.dataTransfer && ev.dataTransfer.files && ev.dataTransfer.files[0];
      if (file) uploadMhtmlFile(file);
    });
  }

  // Clickable lightbox for article prose images
  root.querySelectorAll('.prose img').forEach(img => {
    img.addEventListener('click', () => {
      if (img.src) openLightbox(img.src);
    });
  });

  if (focusId) {
    const next = document.getElementById(focusId);
    if (next && typeof next.focus === 'function') {
      next.focus();
      if (selStart != null && typeof next.setSelectionRange === 'function') {
        try { next.setSelectionRange(selStart, selEnd ?? selStart); } catch {}
      }
    }
  }
}

async function navigate(route, opts = {}) {
  STATE.route = route;
  if (!opts.skipHash) {
    const hashMap = { chat: '#chat', search: '#search', moments: '#moments', articles: '#articles', ledger: '#ledger', archive: '#archive' };
    if (hashMap[route]) history.replaceState(null, '', hashMap[route]);
  }
  renderApp();
  if (route === 'moments' && !STATE.moments.rows.length) {
    await loadMoments(null);
  } else if (route === 'articles' && !STATE.articles.list.length) {
    await loadArticles('');
  } else if (route === 'ledger' && !STATE.ledger.loaded) {
    await loadLedger();
  } else if (route === 'archive') {
    await loadArchiveData();
  }
}

async function uploadMhtmlFile(file) {
  try {
    const buf = await file.arrayBuffer();
    const resp = await apiFetch('/api/articles/import-mhtml', { method: 'POST', body: buf });
    if (!resp.ok) throw new Error(await resp.text());
    const rep = await resp.json();
    showToast(`MHTML 导入成功（${rep.capture_state || 'complete'}）`);
    await loadArticles(STATE.articles.q);
    if (rep.article_id) await openArticle(rep.article_id, true);
  } catch (e) {
    if (e.message !== 'unauthorized') showToast('MHTML 导入失败：' + e.message);
  }
}

async function uploadCsvFile(file) {
  try {
    const buf = await file.arrayBuffer();
    const resp = await apiFetch('/api/ledger/import-csv', {
      method: 'POST',
      headers: { 'x-filename': file.name || 'statement.csv' },
      body: buf,
    });
    if (!resp.ok) throw new Error(await resp.text());
    showToast(`账单「${file.name}」导入成功`);
    STATE.ledger.loaded = false;
    await loadLedger();
  } catch (e) {
    if (e.message !== 'unauthorized') showToast('账单导入失败：' + e.message);
  }
}

async function submitLogin() {
  const inp = document.getElementById('tokInput');
  const token = (inp ? inp.value : '').trim();
  if (!token) {
    STATE.login.error = '请输入访问令牌';
    renderApp();
    return;
  }
  STATE.login.phase = 'verifying';
  STATE.login.error = '';
  renderApp();
  try {
    const resp = await fetch('/api/auth/login', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ token }),
    });
    if (resp.ok) {
      STATE.login.phase = 'done';
      renderApp();
      setTimeout(() => {
        if (STATE.route === 'login' && STATE.login.phase === 'done') init();
      }, 950);
    } else if (resp.status === 429) {
      STATE.login.phase = 'idle';
      STATE.login.error = '失败次数过多，请 60 秒后再试';
      renderApp();
    } else {
      STATE.login.phase = 'idle';
      STATE.login.error = '令牌无效，请检查 WX_DB_API_TOKEN';
      renderApp();
    }
  } catch (e) {
    STATE.login.phase = 'idle';
    STATE.login.error = '网络错误：' + e.message;
    renderApp();
  }
}

function submitIslandSearch() {
  const c = STATE.chat;
  const s = STATE.search;
  const inp = document.getElementById('islandQ');
  if (inp) c.islandQuery = inp.value;
  s.q = c.islandQuery.trim();
  s.kind = c.islandKind;
  s.room = c.islandThisRoom ? c.activeRoom : '';
  s.hasImage = c.islandHasImage;
  s.sameImage = c.islandSameImage;
  s.exclude = c.islandExclude;
  s.scope = 0;
  s.limit = 30;
  c.islandOpen = false;
  STATE.route = 'search';
  history.replaceState(null, '', '#search');
  runGlobalSearch();
}

function getLedgerMonths() {
  const report = STATE.ledger.data && STATE.ledger.data.report;
  if (!report) return [];
  const rows = (report.confirmed_settlements || []).concat(report.non_confirmed_settlements || []);
  const set = new Set();
  for (const r of rows) {
    if (r.occurred_at) {
      const d = new Date(r.occurred_at * 1000);
      set.add(`${d.getFullYear()}-${pad2(d.getMonth() + 1)}`);
    }
  }
  return Array.from(set).sort().reverse();
}

/* Unified click dispatcher */
document.addEventListener('click', async ev => {
  const lb = document.getElementById('lightbox');
  if (ev.target === lb) { closeLightbox(); return; }

  const el = ev.target && ev.target.closest ? ev.target.closest('[data-action]') : null;
  if (!el) {
    const ac = document.getElementById('senderAcMenu');
    if (ac && !ev.target.closest('#searchSenderInput')) ac.hidden = true;
    return;
  }
  const act = el.dataset.action;

  try {
    if (act === 'nav') {
      await navigate(el.dataset.route || 'chat');
    } else if (act === 'logout') {
      await fetch('/api/auth/logout', { method: 'POST' });
      const check = await fetch('/api/status');
      if (check.status === 401) {
        STATE.route = 'login';
        STATE.login.phase = 'idle';
        STATE.login.error = '';
        renderApp();
      } else {
        showToast('当前服务未启用访问令牌鉴权');
      }
    } else if (act === 'login-submit') {
      await submitLogin();
    } else if (act === 'enter-archive') {
      await init();
    } else if (act === 'close-lightbox') {
      closeLightbox();
    } else if (act === 'lightbox') {
      if (el.dataset.url) openLightbox(el.dataset.url);
    } else if (act === 'copy-text') {
      await navigator.clipboard.writeText(el.dataset.text || '');
      showToast(el.dataset.label || '已复制');
    } else if (act === 'copy-msg-link') {
      const url = `${location.origin}/#chat/msg/${Number(el.dataset.id)}`;
      await navigator.clipboard.writeText(url);
      showToast('已复制消息档案链接');
    }

    /* Chat actions */
    else if (act === 'chat-filter') {
      STATE.chat.filter = Number(el.dataset.idx || 0);
      STATE.chat.filterFlip = !STATE.chat.filterFlip;
      renderApp();
    } else if (act === 'open-room') {
      await openRoom(el.dataset.room || '');
    } else if (act === 'open-room-from-other') {
      STATE.route = 'chat';
      history.replaceState(null, '', '#chat');
      await openRoom(el.dataset.room || '');
    } else if (act === 'chat-back') {
      STATE.chat.detailMobile = false;
      STATE.chat.islandOpen = false;
      STATE.chat.infoOpen = false;
      renderApp();
    } else if (act === 'load-older-msgs') {
      await loadOlderMessages();
    } else if (act === 'open-island') {
      STATE.chat.islandOpen = true;
      renderApp();
      setTimeout(() => { const i = document.getElementById('islandQ'); if (i) i.focus(); }, 60);
    } else if (act === 'close-island') {
      STATE.chat.islandOpen = false;
      renderApp();
    } else if (act === 'island-kind') {
      STATE.chat.islandKind = Number(el.dataset.idx || 0);
      STATE.chat.islandKindFlip = !STATE.chat.islandKindFlip;
      renderApp();
    } else if (act === 'island-toggle') {
      const k = el.dataset.key;
      STATE.chat[k] = !STATE.chat[k];
      if (k === 'islandSameImage' && STATE.chat.islandSameImage) STATE.chat.islandHasImage = true;
      renderApp();
    } else if (act === 'island-exclude') {
      const val = prompt('输入要排除的词（留空清除）：', STATE.chat.islandExclude || '');
      if (val !== null) {
        STATE.chat.islandExclude = val.trim();
        renderApp();
      }
    } else if (act === 'island-submit') {
      submitIslandSearch();
    } else if (act === 'island-recent') {
      const rec = loadRecentSearches()[Number(el.dataset.idx || 0)];
      if (rec) {
        Object.assign(STATE.search, {
          q: rec.q || '', kind: rec.kind || 0, room: rec.room || '',
          sender: rec.sender || '', senderLabel: rec.senderLabel || '',
          sameImage: !!rec.sameImage, hasImage: !!rec.hasImage, exclude: rec.exclude || '',
          scope: 0, limit: 30,
        });
        STATE.chat.islandOpen = false;
        STATE.route = 'search';
        history.replaceState(null, '', '#search');
        await runGlobalSearch();
      }
    } else if (act === 'toggle-info') {
      STATE.chat.infoOpen = !STATE.chat.infoOpen;
      if (STATE.chat.infoOpen) STATE.chat.panel = 'info';
      renderApp();
    } else if (act === 'panel-info') {
      STATE.chat.infoOpen = true;
      STATE.chat.panel = 'info';
      STATE.chat.panelFlip = !STATE.chat.panelFlip;
      renderApp();
    } else if (act === 'open-members') {
      STATE.chat.infoOpen = true;
      STATE.chat.panel = 'members';
      STATE.chat.panelFlip = !STATE.chat.panelFlip;
      renderApp();
    } else if (act === 'open-member') {
      await openMemberProfile(el.dataset.handle || '');
    } else if (act === 'filter-sender-in-room') {
      STATE.chat.senderFilter = {
        handle: el.dataset.handle || '',
        name: el.dataset.name || el.dataset.handle || '',
        avatar: el.dataset.avatar || null,
      };
      await openRoom(STATE.chat.activeRoom, { keepSender: true, keepPanel: true });
    } else if (act === 'clear-sender-filter') {
      STATE.chat.senderFilter = null;
      await openRoom(STATE.chat.activeRoom, { keepPanel: true });
    } else if (act === 'search-sender-global') {
      STATE.search.q = '';
      STATE.search.room = '';
      STATE.search.sender = el.dataset.handle || '';
      STATE.search.senderLabel = el.dataset.name || el.dataset.handle || '';
      STATE.search.scope = 0;
      STATE.search.limit = 30;
      STATE.route = 'search';
      history.replaceState(null, '', '#search');
      await runGlobalSearch();
    } else if (act === 'open-msg-detail' || act === 'open-msg-note' || act === 'ask-delete-msg') {
      const id = Number(el.dataset.id);
      STATE.chat.infoOpen = true;
      STATE.chat.panel = 'msg';
      STATE.chat.activeMsgId = id;
      STATE.chat.panelFlip = !STATE.chat.panelFlip;
      STATE.chat.confirmDelete = act === 'ask-delete-msg';
      STATE.chat.editingNote = act === 'open-msg-note';
      STATE.chat.editingTag = false;
      renderApp();
      if (act === 'open-msg-note') {
        setTimeout(() => { const i = document.getElementById('msgNoteInput'); if (i) i.focus(); }, 40);
      }
    } else if (act === 'locate-msg' || act === 'jump-msg') {
      const id = Number(el.dataset.id);
      const existsInChat = STATE.route === 'chat' && STATE.chat.messages.some(m => m.id === id);
      if (existsInChat && !STATE.chat.senderFilter) {
        STATE.chat.anchorId = id;
        renderApp();
        setTimeout(() => { const node = document.getElementById('msg-' + id); if (node) node.scrollIntoView({ behavior: 'smooth', block: 'center' }); }, 30);
        clearTimeout(chatAnchorTimer);
        chatAnchorTimer = setTimeout(() => {
          STATE.chat.anchorId = null;
          const node = document.getElementById('msg-' + id);
          if (node) node.classList.remove('anchor');
        }, 2400);
      } else {
        await openMessageContext(id);
      }
    } else if (act === 'toggle-ocr') {
      const k = el.dataset.key;
      STATE.chat.expandedOcr[k] = !STATE.chat.expandedOcr[k];
      renderApp();
    } else if (act === 'toggle-voice-text') {
      const id = Number(el.dataset.id);
      STATE.chat.collapsedVoice[id] = !STATE.chat.collapsedVoice[id];
      renderApp();
    } else if (act === 'toggle-voice-play') {
      toggleVoicePlayback(el.dataset.target);
    } else if (act === 'seek-voice-bar') {
      const audio = document.getElementById(el.dataset.target);
      if (audio && audio.duration) {
        const rect = el.getBoundingClientRect();
        const ratio = Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width));
        audio.currentTime = ratio * audio.duration;
        if (audio.paused) toggleVoicePlayback(el.dataset.target);
      }
    } else if (act === 'seek-audio') {
      const audio = document.getElementById(el.dataset.target);
      if (audio) {
        audio.currentTime = Number(el.dataset.sec || 0);
        if (audio.paused) toggleVoicePlayback(el.dataset.target);
      }
    } else if (act === 'edit-msg-note') {
      STATE.chat.editingNote = true;
      renderApp();
      setTimeout(() => { const i = document.getElementById('msgNoteInput'); if (i) i.focus(); }, 30);
    } else if (act === 'cancel-msg-note') {
      STATE.chat.editingNote = false;
      renderApp();
    } else if (act === 'save-msg-note') {
      const id = Number(el.dataset.id);
      const val = (document.getElementById('msgNoteInput')?.value || '').trim();
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'message', id, note: val || null }),
      });
      const msg = STATE.chat.messages.find(x => x.id === id);
      if (msg) msg.note = val || null;
      STATE.chat.editingNote = false;
      showToast(val ? '备注已保存' : '备注已清除');
      renderApp();
    } else if (act === 'edit-msg-tag') {
      STATE.chat.editingTag = true;
      renderApp();
      setTimeout(() => { const i = document.getElementById('msgTagInput'); if (i) i.focus(); }, 30);
    } else if (act === 'cancel-msg-tag') {
      STATE.chat.editingTag = false;
      renderApp();
    } else if (act === 'save-msg-tag') {
      const id = Number(el.dataset.id);
      const val = (document.getElementById('msgTagInput')?.value || '').trim().replace(/^#/, '');
      if (!val) return;
      const msg = STATE.chat.messages.find(x => x.id === id);
      const curTags = msg ? parseJsonArr(msg.tags_json) : [];
      const nextTags = Array.from(new Set(curTags.concat([val])));
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'message', id, tags: nextTags }),
      });
      if (msg) msg.tags_json = JSON.stringify(nextTags);
      STATE.chat.editingTag = false;
      showToast('标签已添加');
      renderApp();
    } else if (act === 'remove-msg-tag') {
      const id = Number(el.dataset.id);
      const rm = el.dataset.tag;
      const msg = STATE.chat.messages.find(x => x.id === id);
      const nextTags = parseJsonArr(msg ? msg.tags_json : null).filter(t => t !== rm);
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'message', id, tags: nextTags }),
      });
      if (msg) msg.tags_json = JSON.stringify(nextTags);
      renderApp();
    } else if (act === 'purge-blob') {
      const sha = el.dataset.sha;
      if (!confirm('确认永久清除该附件原件？清除后无法恢复，消息文字仍会保留。')) return;
      await apiJson('/api/purge-blob', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ sha256: sha, block_rescan: true }),
      });
      showToast('附件原件已清除');
      await openRoom(STATE.chat.activeRoom, { keepSender: true, keepPanel: true });
    } else if (act === 'toggle-block-rescan') {
      STATE.chat.blockRescan = !STATE.chat.blockRescan;
      renderApp();
    } else if (act === 'cancel-delete-msg') {
      STATE.chat.confirmDelete = false;
      renderApp();
    } else if (act === 'confirm-delete-msg') {
      const id = Number(el.dataset.id);
      await apiJson('/api/purge-record', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'message', id, block_rescan: STATE.chat.blockRescan }),
      });
      STATE.chat.messages = STATE.chat.messages.filter(m => m.id !== id);
      STATE.chat.confirmDelete = false;
      STATE.chat.panel = 'info';
      showToast('消息已永久删除');
      renderApp();
    }

    /* Search actions */
    else if (act === 'run-search') {
      STATE.search.limit = 30;
      await runGlobalSearch();
    } else if (act === 'search-scope') {
      const next = Number(el.dataset.idx || 0);
      STATE.search.scope = next;
      STATE.search.scopeFlip = !STATE.search.scopeFlip;
      const dirty = STATE.search.q.trim() !== STATE.search.lastQ;
      const missing = (next === 0 && !STATE.search.msgRes)
        || (next === 1 && !STATE.search.momentRes && !!STATE.search.q.trim())
        || (next === 2 && !STATE.search.articleRes);
      if (dirty || missing) {
        await runGlobalSearch();
      } else {
        renderApp();
      }
    } else if (act === 'search-sort') {
      if (STATE.search.sameImage) { showToast('同图匹配仅按时间排序'); return; }
      STATE.search.sort = Number(el.dataset.idx || 0);
      STATE.search.sortFlip = !STATE.search.sortFlip;
      await runGlobalSearch();
    } else if (act === 'search-kind') {
      STATE.search.kind = Number(el.dataset.idx || 0);
      STATE.search.kindFlip = !STATE.search.kindFlip;
      STATE.search.limit = 30;
      await runGlobalSearch();
    } else if (act === 'search-facet') {
      STATE.search.room = el.dataset.room || '';
      STATE.search.limit = 30;
      await runGlobalSearch();
    } else if (act === 'search-more') {
      STATE.search.limit += 30;
      await runGlobalSearch();
    } else if (act === 'search-pick-sender') {
      STATE.search.sender = el.dataset.handle || '';
      STATE.search.senderLabel = el.dataset.label || '';
      const ac = document.getElementById('senderAcMenu');
      if (ac) ac.hidden = true;
      STATE.search.limit = 30;
      await runGlobalSearch();
    } else if (act === 'search-clear-sender') {
      STATE.search.sender = '';
      STATE.search.senderLabel = '';
      await runGlobalSearch();
    } else if (act === 'search-clear-exclude') {
      STATE.search.exclude = '';
      await runGlobalSearch();
    } else if (act === 'open-article-from-search') {
      STATE.route = 'articles';
      history.replaceState(null, '', '#articles');
      if (!STATE.articles.list.length) await loadArticles('');
      await openArticle(Number(el.dataset.id), true);
    }

    /* Moments actions */
    else if (act === 'open-moment-notifs') {
      STATE.moments.notifOpen = true;
      renderApp();
    } else if (act === 'close-moment-notifs') {
      STATE.moments.notifOpen = false;
      renderApp();
    } else if (act === 'load-more-moments') {
      const last = STATE.moments.rows[STATE.moments.rows.length - 1];
      if (last) await loadMoments(last.posted_ts);
    } else if (act === 'clear-moments-search') {
      STATE.moments.q = '';
      STATE.moments.searchRes = null;
      renderApp();
    } else if (act === 'moments-top') {
      const sc = document.getElementById('momentsScroll');
      if (sc) sc.scrollTo({ top: 0, behavior: 'smooth' });
    }

    /* Articles actions */
    else if (act === 'article-filter') {
      STATE.articles.filter = Number(el.dataset.idx || 0);
      STATE.articles.filterFlip = !STATE.articles.filterFlip;
      renderApp();
    } else if (act === 'open-article') {
      await openArticle(Number(el.dataset.id), true);
    } else if (act === 'article-back') {
      STATE.articles.detailMobile = false;
      renderApp();
    } else if (act === 'pick-mhtml') {
      const inp = document.getElementById('mhtmlFileInput');
      if (inp) { inp.value = ''; inp.click(); }
    } else if (act === 'edit-article-note') {
      STATE.articles.editingNote = !STATE.articles.editingNote;
      STATE.articles.editingTag = false;
      renderApp();
      if (STATE.articles.editingNote) setTimeout(() => { const i = document.getElementById('articleNoteInput'); if (i) i.focus(); }, 30);
    } else if (act === 'edit-article-tag') {
      STATE.articles.editingTag = !STATE.articles.editingTag;
      STATE.articles.editingNote = false;
      renderApp();
      if (STATE.articles.editingTag) setTimeout(() => { const i = document.getElementById('articleTagInput'); if (i) i.focus(); }, 30);
    } else if (act === 'cancel-article-edit') {
      STATE.articles.editingNote = false;
      STATE.articles.editingTag = false;
      renderApp();
    } else if (act === 'save-article-note') {
      const id = Number(el.dataset.id);
      const val = (document.getElementById('articleNoteInput')?.value || '').trim();
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'article', id, note: val || null }),
      });
      if (STATE.articles.current && STATE.articles.current.id === id) STATE.articles.current.note = val || null;
      STATE.articles.editingNote = false;
      showToast(val ? '文章备注已保存' : '备注已清除');
      renderApp();
    } else if (act === 'save-article-tag') {
      const id = Number(el.dataset.id);
      const val = (document.getElementById('articleTagInput')?.value || '').trim().replace(/^#/, '');
      if (!val) return;
      const cur = STATE.articles.current;
      const nextTags = Array.from(new Set(parseJsonArr(cur ? cur.tags_json : null).concat([val])));
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'article', id, tags: nextTags }),
      });
      if (cur && cur.id === id) cur.tags_json = JSON.stringify(nextTags);
      STATE.articles.editingTag = false;
      showToast('标签已添加');
      renderApp();
    } else if (act === 'remove-article-tag') {
      const id = Number(el.dataset.id);
      const rm = el.dataset.tag;
      const cur = STATE.articles.current;
      const nextTags = parseJsonArr(cur ? cur.tags_json : null).filter(t => t !== rm);
      await apiJson('/api/annotate', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'article', id, tags: nextTags }),
      });
      if (cur && cur.id === id) cur.tags_json = JSON.stringify(nextTags);
      renderApp();
    } else if (act === 'purge-article') {
      const id = Number(el.dataset.id);
      if (!confirm('确认永久清除这篇归档文章？清除后将从数据库与搜索中移除。')) return;
      await apiJson('/api/purge-record', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind: 'article', id, block_rescan: true }),
      });
      STATE.articles.current = null;
      STATE.articles.selectedId = null;
      showToast('文章已永久清除');
      await loadArticles(STATE.articles.q);
    }

    /* Ledger actions */
    else if (act === 'open-ledger-tab') {
      STATE.ledger.tab = Number(el.dataset.tab || 0);
      STATE.ledger.tabFlip = !STATE.ledger.tabFlip;
      await navigate('ledger');
    } else if (act === 'ledger-tab') {
      STATE.ledger.tab = Number(el.dataset.idx || 0);
      STATE.ledger.tabFlip = !STATE.ledger.tabFlip;
      renderApp();
    } else if (act === 'pick-csv') {
      const inp = document.getElementById('csvFileInput');
      if (inp) { inp.value = ''; inp.click(); }
    } else if (act === 'ledger-currency') {
      STATE.ledger.currency = el.dataset.cur || 'CNY';
      renderApp();
    } else if (act === 'ledger-month') {
      const months = getLedgerMonths();
      const dir = el.dataset.dir;
      if (dir === 'all' || !months.length) {
        STATE.ledger.month = '';
      } else if (!STATE.ledger.month) {
        STATE.ledger.month = months[0];
      } else {
        const idx = months.indexOf(STATE.ledger.month);
        if (dir === 'prev') STATE.ledger.month = months[Math.min(months.length - 1, idx + 1)];
        else STATE.ledger.month = idx <= 0 ? '' : months[idx - 1];
      }
      renderApp();
    } else if (act === 'ledger-more') {
      STATE.ledger.showLimit += 60;
      renderApp();
    } else if (act === 'ledger-highlight') {
      STATE.ledger.highlightIds = (el.dataset.ids || '').split(',').filter(Boolean);
      STATE.ledger.showLimit = Math.max(STATE.ledger.showLimit, 500);
      renderApp();
      const row = document.querySelector('.t tbody tr.hi');
      if (row) row.scrollIntoView({ behavior: 'smooth', block: 'center' });
    } else if (act === 'ledger-tr-dir') {
      STATE.ledger.trDir = Number(el.dataset.idx || 0);
      STATE.ledger.trDirFlip = !STATE.ledger.trDirFlip;
      renderApp();
    } else if (act === 'ledger-rp-dir') {
      STATE.ledger.rpDir = Number(el.dataset.idx || 0);
      STATE.ledger.rpDirFlip = !STATE.ledger.rpDirFlip;
      renderApp();
    }

    /* Archive actions */
    else if (act === 'toggle-all-stickers') {
      STATE.archive.showAllStickers = !STATE.archive.showAllStickers;
      renderApp();
    }
  } catch (err) {
    if (err && err.message !== 'unauthorized') showToast('操作失败：' + err.message);
  }
});

/* Input handlers */
document.addEventListener('input', ev => {
  const id = ev.target && ev.target.id;
  if (!id) return;
  const val = ev.target.value;

  if (id === 'roomFilterInput') {
    STATE.chat.roomQuery = val;
    clearTimeout(roomContactTimer);
    if (!val.trim()) {
      STATE.chat.contactMatches = null;
      renderApp();
    } else {
      renderApp();
      roomContactTimer = setTimeout(async () => {
        try {
          const hits = await apiJson('/api/contacts?q=' + encodeURIComponent(val.trim()) + '&limit=30');
          const set = new Set();
          hits.forEach(h => { if (h.handle) set.add(h.handle); if (h.room_id) set.add(h.room_id); });
          STATE.chat.contactMatches = set;
          renderApp();
        } catch {}
      }, 180);
    }
  } else if (id === 'memberFilterInput') {
    STATE.chat.memberQuery = val;
    renderApp();
  } else if (id === 'islandQ') {
    STATE.chat.islandQuery = val;
  } else if (id === 'searchQInput') {
    STATE.search.q = val;
  } else if (id === 'searchExcludeInput') {
    STATE.search.exclude = val;
  } else if (id === 'searchAfterInput') {
    STATE.search.after = val;
  } else if (id === 'searchBeforeInput') {
    STATE.search.before = val;
  } else if (id === 'searchSenderInput') {
    STATE.search.senderLabel = val;
    if (!val.trim()) {
      STATE.search.sender = '';
      const ac = document.getElementById('senderAcMenu');
      if (ac) ac.hidden = true;
      return;
    }
    clearTimeout(senderAcTimer);
    senderAcTimer = setTimeout(async () => {
      try {
        const hits = await apiJson('/api/contacts?q=' + encodeURIComponent(val.trim()) + '&limit=12');
        const ac = document.getElementById('senderAcMenu');
        if (!ac) return;
        if (!hits.length) { ac.hidden = true; return; }
        ac.innerHTML = hits.map(h => `
          <button type="button" class="ac-item" data-action="search-pick-sender" data-handle="${esc(h.handle)}" data-label="${esc(h.display_name)}">
            <strong>${esc(h.display_name)}</strong>
            <span style="font-size:11.5px;color:var(--muted)">${esc(h.matched_name)}${h.is_historical ? ' · 曾用' : ''}</span>
          </button>
        `).join('');
        ac.hidden = false;
      } catch {}
    }, 180);
  } else if (id === 'momentsQInput') {
    STATE.moments.q = val;
    clearTimeout(momentsSearchTimer);
    if (!val.trim()) {
      STATE.moments.searchRes = null;
      renderApp();
      return;
    }
    momentsSearchTimer = setTimeout(async () => {
      try {
        STATE.moments.searchRes = await apiJson('/api/moments/search?' + new URLSearchParams({ q: val.trim(), limit: '40' }));
        renderApp();
      } catch {}
    }, 260);
  } else if (id === 'articlesQInput') {
    STATE.articles.q = val;
    clearTimeout(articlesSearchTimer);
    articlesSearchTimer = setTimeout(() => { loadArticles(val.trim()); }, 260);
  } else if (id === 'ledgerQInput') {
    STATE.ledger.q = val;
    renderApp();
  } else if (id === 'ledgerTrQInput') {
    STATE.ledger.trQ = val;
    renderApp();
  } else if (id === 'ledgerRpQInput') {
    STATE.ledger.rpQ = val;
    renderApp();
  }
});

document.addEventListener('change', async ev => {
  const id = ev.target && ev.target.id;
  if (id === 'searchHasImage') {
    STATE.search.hasImage = !!ev.target.checked;
    await runGlobalSearch();
  } else if (id === 'searchSameImage') {
    STATE.search.sameImage = !!ev.target.checked;
    if (STATE.search.sameImage) STATE.search.hasImage = true;
    await runGlobalSearch();
  } else if (id === 'mhtmlFileInput') {
    const file = ev.target.files && ev.target.files[0];
    if (file) await uploadMhtmlFile(file);
  } else if (id === 'csvFileInput') {
    const file = ev.target.files && ev.target.files[0];
    if (file) await uploadCsvFile(file);
  }
});

document.addEventListener('keydown', ev => {
  if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === 'k') {
    ev.preventDefault();
    if (STATE.route === 'login') return;
    if (STATE.route === 'chat') {
      STATE.chat.islandOpen = !STATE.chat.islandOpen;
      renderApp();
      if (STATE.chat.islandOpen) setTimeout(() => { const i = document.getElementById('islandQ'); if (i) i.focus(); }, 60);
    } else {
      navigate('search').then(() => { const i = document.getElementById('searchQInput'); if (i) i.focus(); });
    }
    return;
  }
  if (ev.key === 'Escape') {
    const lb = document.getElementById('lightbox');
    if (lb && !lb.hidden) { closeLightbox(); return; }
    if (STATE.chat.islandOpen) { STATE.chat.islandOpen = false; renderApp(); return; }
    if (STATE.moments.notifOpen) { STATE.moments.notifOpen = false; renderApp(); return; }
  }
  if (ev.key === 'Enter') {
    const id = ev.target && ev.target.id;
    if (id === 'tokInput') { ev.preventDefault(); submitLogin(); }
    else if (id === 'islandQ') { ev.preventDefault(); submitIslandSearch(); }
    else if (id === 'searchQInput' || id === 'searchAfterInput' || id === 'searchBeforeInput' || id === 'searchExcludeInput') {
      ev.preventDefault();
      STATE.search.limit = 30;
      runGlobalSearch();
    } else if (id === 'msgNoteInput') {
      ev.preventDefault();
      document.querySelector('[data-action="save-msg-note"]')?.click();
    } else if (id === 'msgTagInput') {
      ev.preventDefault();
      document.querySelector('[data-action="save-msg-tag"]')?.click();
    } else if (id === 'articleNoteInput') {
      ev.preventDefault();
      document.querySelector('[data-action="save-article-note"]')?.click();
    } else if (id === 'articleTagInput') {
      ev.preventDefault();
      document.querySelector('[data-action="save-article-tag"]')?.click();
    }
  }
});

document.addEventListener('submit', ev => {
  if (ev.target && ev.target.id === 'loginForm') {
    ev.preventDefault();
    submitLogin();
  }
});

async function init() {
  try {
    const st = await apiJson('/api/status');
    const [rooms, sols] = await Promise.all([
      apiJson('/api/rooms'),
      apiJson('/api/solitaires').catch(() => []),
    ]);
    STATE.status = st;
    STATE.rooms = rooms || [];
    STATE.roomById = {};
    for (const r of STATE.rooms) STATE.roomById[r.room_id] = r;
    STATE.solitaires = sols || [];

    // Resolve hash deep link if present
    const hash = (location.hash || '').trim();
    const msgMatch = hash.match(/^#chat\/msg\/(\d+)$/);
    if (msgMatch) {
      await openMessageContext(Number(msgMatch[1]), { openDetail: true });
      return;
    }
    if (hash === '#search') { await navigate('search', { skipHash: true }); return; }
    if (hash === '#moments') { await navigate('moments', { skipHash: true }); return; }
    if (hash === '#articles') { await navigate('articles', { skipHash: true }); return; }
    if (hash === '#ledger') { await navigate('ledger', { skipHash: true }); return; }
    if (hash === '#archive') { await navigate('archive', { skipHash: true }); return; }

    STATE.route = 'chat';
    if (STATE.rooms.length) {
      await openRoom(STATE.rooms[0].room_id);
    } else {
      renderApp();
    }
  } catch (e) {
    if (e && e.message !== 'unauthorized') {
      showToast('初始化失败：' + e.message);
    }
  }
}

init();
