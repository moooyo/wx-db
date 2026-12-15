/* wx-db Ink & White Archive — shared core, icons, formatters, routing */
const TONES = [
  ['#111110', '#F7F7F5'],
  ['#E3E3DE', '#2A2A27'],
  ['#D3E6DA', '#0D4A30'],
  ['#C8C8C1', '#1F1F1D'],
  ['#F0EEE8', '#3A3A37'],
];

const WECHAT_EMOJI_MAP = {
  '微笑':'🙂','Smile':'🙂','撇嘴':'😒','Grimace':'😒','色':'😍','Drool':'😍',
  '发呆':'😳','發呆':'😳','Scowl':'😳','得意':'😎','CoolGuy':'😎',
  '流泪':'😢','流淚':'😢','Sob':'😢','害羞':'😊','Shy':'😊',
  '闭嘴':'🤐','閉嘴':'🤐','Silent':'🤐','睡':'😴','Sleep':'😴',
  '大哭':'😭','Cry':'😭','尴尬':'😅','尷尬':'😅','Awkward':'😅',
  '发怒':'😠','發怒':'😠','Angry':'😠','调皮':'😜','調皮':'😜','Tongue':'😜',
  '呲牙':'😁','Grin':'😁','惊讶':'😲','驚訝':'😲','Surprise':'😲',
  '难过':'☹️','難過':'☹️','Frown':'☹️','囧':'😳','Blush':'😳',
  '抓狂':'😫','Scream':'😫','吐':'🤮','Puke':'🤮','偷笑':'🤭','Chuckle':'🤭',
  '愉快':'😄','Joyful':'😄','白眼':'🙄','Slight':'🙄','傲慢':'😤','Smug':'😤',
  '困':'😪','Drowsy':'😪','惊恐':'😱','驚恐':'😱','Panic':'😱',
  '憨笑':'😄','Laugh':'😄','悠闲':'😌','悠閒':'😌','Commando':'😌',
  '咒骂':'🤬','咒罵':'🤬','Scold':'🤬','疑问':'❓','疑問':'❓','Question':'❓',
  '嘘':'🤫','噓':'🤫','Shhh':'🤫','晕':'😵','暈':'😵','Dizzy':'😵',
  '衰':'😣','Toasted':'😣','骷髅':'💀','骷髏':'💀','Skull':'💀',
  '敲打':'🔨','Hammer':'🔨','再见':'👋','再見':'👋','Wave':'👋',
  '擦汗':'😓','Wipe':'😓','抠鼻':'🤧','摳鼻':'🤧','Dig':'🤧',
  '鼓掌':'👏','Clap':'👏','坏笑':'😏','壞笑':'😏','Trick':'😏',
  '右哼哼':'😤','Bah！R':'😤','左哼哼':'😤','Bah！L':'😤',
  '鄙视':'😒','鄙視':'😒','Duh':'😒','委屈':'🥺','Pout':'🥺',
  '快哭了':'😢','TearingUp':'😢','阴险':'😈','陰險':'😈','Sly':'😈',
  '亲亲':'😘','親親':'😘','Kiss':'😘','可怜':'🥺','可憐':'🥺','Pity':'🥺','Whimper':'🥺',
  '笑脸':'😄','笑臉':'😄','Happy':'😄','生病':'😷','Sick':'😷',
  '脸红':'😳','臉紅':'😳','Flushed':'😳','破涕为笑':'😂','破涕為笑':'😂','Lol':'😂',
  '恐惧':'😨','恐懼':'😨','Terror':'😨','失望':'😞','LetDown':'😞',
  '无语':'😑','無語':'😑','Dull':'😑','嘿哈':'🤣','Hey':'🤣',
  '捂脸':'🤦','掩面':'🤦','Facepalm':'🤦','奸笑':'😏','Smirk':'😏',
  '机智':'🧐','機智':'🧐','Smart':'🧐','皱眉':'😟','皺眉':'😟','Concerned':'😟',
  '耶':'✌️','Yeah!':'✌️','吃瓜':'🍉','Onlooker':'🍉',
  '加油':'💪','GoForIt':'💪','汗':'😅','Sweats':'😅',
  '天啊':'😱','OMG':'😱','Emm':'🤔','社会社会':'😎','社會社會':'😎','Respect':'😎',
  '旺柴':'🐶','Doge':'🐶','好的':'👌','NoProb':'👌',
  '打脸':'🤦','打臉':'🤦','MyBad':'🤦','哇':'🤩','Wow':'🤩',
  '翻白眼':'🙄','Boring':'🙄','666':'🤙','Awesome':'🤙',
  '让我看看':'🫣','讓我看看':'🫣','LetMeSee':'🫣','叹气':'😮‍💨','嘆氣':'😮‍💨','Sigh':'😮‍💨',
  '苦涩':'🥲','苦澀':'🥲','Hurt':'🥲','裂开':'😵‍💫','裂開':'😵‍💫','Broken':'😵‍💫',
  '嘴唇':'💋','Lips':'💋','爱心':'❤️','愛心':'❤️','Heart':'❤️',
  '心碎':'💔','BrokenHeart':'💔','拥抱':'🤗','擁抱':'🤗','Hug':'🤗',
  '强':'👍','強':'👍','ThumbsUp':'👍','弱':'👎','ThumbsDown':'👎',
  '握手':'🤝','Shake':'🤝','胜利':'✌️','勝利':'✌️','Peace':'✌️',
  '抱拳':'🙏','Fight':'🙏','勾引':'🤙','Beckon':'🤙',
  '拳头':'✊','拳頭':'✊','Fist':'✊','OK':'👌','合十':'🙏','Bless':'🙏',
  '啤酒':'🍺','Beer':'🍺','咖啡':'☕','Coffee':'☕','蛋糕':'🎂','Cake':'🎂',
  '玫瑰':'🌹','Rose':'🌹','凋谢':'🥀','凋謝':'🥀','Wilt':'🥀',
  '菜刀':'🔪','Cleaver':'🔪','炸弹':'💣','炸彈':'💣','Bomb':'💣',
  '便便':'💩','Poop':'💩','月亮':'🌙','Moon':'🌙','太阳':'☀️','太陽':'☀️','Sun':'☀️',
  '庆祝':'🎉','慶祝':'🎉','Party':'🎉','礼物':'🎁','禮物':'🎁','Gift':'🎁',
  '红包':'🧧','紅包':'🧧','Packet':'🧧','發':'🀄','Rich':'🀄','福':'🧧','Blessing':'🧧',
  '烟花':'🎆','煙花':'🎆','Fireworks':'🎆','爆竹':'🧨','Firecracker':'🧨',
  '猪头':'🐷','豬頭':'🐷','Pig':'🐷','跳跳':'🤸','Waddle':'🤸',
  '发抖':'🥶','發抖':'🥶','Tremble':'🥶','转圈':'💫','轉圈':'💫','Twirl':'💫',
  '闪电':'⚡','閃電':'⚡','西瓜':'🍉','Watermelon':'🍉','累':'😩','汗颜':'😓',
  '笑哭':'😂','狗头':'🐶','赞':'👍','贊':'👍','怄火':'😡','發火':'😡',
};

const ICONS = {
  chat: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path></svg>',
  search: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="7"></circle><path d="m20 20-3.5-3.5"></path></svg>',
  searchSm: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="11" cy="11" r="7"></circle><path d="m20 20-3.5-3.5"></path></svg>',
  moments: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"></circle><path d="M14.3 3.3 9 12.5M20.6 8.5H10M18.6 17.5l-5.3-9.2M9.7 20.7 15 11.5M3.4 15.5H14M5.4 6.5l5.3 9.2"></path></svg>',
  articles: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"></path><path d="M14 3v6h6M8 13h8M8 17h5"></path></svg>',
  ledger: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 3h12v18l-2-1.5-2 1.5-2-1.5-2 1.5-2-1.5-2 1.5z"></path><path d="M9 8h6M9 12h6M9 16h4"></path></svg>',
  archive: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><ellipse cx="12" cy="5" rx="8" ry="3"></ellipse><path d="M4 5v14c0 1.7 3.6 3 8 3s8-1.3 8-3V5M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3"></path></svg>',
  logout: '<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4M16 17l5-5-5-5M21 12H9"></path></svg>',
  close: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true"><path d="M18 6 6 18M6 6l12 12"></path></svg>',
  closeXs: '<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" aria-hidden="true"><path d="M18 6 6 18M6 6l12 12"></path></svg>',
  back: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m15 6-6 6 6 6"></path></svg>',
  next: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m9 6 6 6-6 6"></path></svg>',
  arrowR: '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M5 12h14M13 6l6 6-6 6"></path></svg>',
  users: '<svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="9" cy="8" r="3.5"></circle><path d="M2.5 20c.8-3.5 3.4-5.5 6.5-5.5s5.7 2 6.5 5.5M16 4.5a3.5 3.5 0 0 1 0 7M18 14.8c1.8.8 3 2.6 3.5 5.2"></path></svg>',
  sidebar: '<svg width="19" height="19" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="16" rx="2"></rect><path d="M15 4v16"></path></svg>',
  pin: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="#8A8A84" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 17v5M9 3h6l-1 6 3 3v2H7v-2l3-3z"></path></svg>',
  shield: '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3 4 6v6c0 5 3.5 8 8 9 4.5-1 8-4 8-9V6z"></path><path d="m9 12 2 2 4-4"></path></svg>',
  info: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"></circle><path d="M12 11v5M12 8h.01"></path></svg>',
  pen: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 20h4L19 9l-4-4L4 16z"></path></svg>',
  tag: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M3 12V4a1 1 0 0 1 1-1h8l9 9-9 9z"></path><circle cx="7.5" cy="7.5" r="1.5"></circle></svg>',
  locate: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="7"></circle><path d="M12 2v4M12 18v4M2 12h4M18 12h4"></path></svg>',
  trash: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 7h16M10 11v6M14 11v6M6 7l1 13h10l1-13M9 7V4h6v3"></path></svg>',
  reply: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 14 4 9l5-5"></path><path d="M4 9h11a5 5 0 0 1 5 5v6"></path></svg>',
  ocr: '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4 8V6a2 2 0 0 1 2-2h2M16 4h2a2 2 0 0 1 2 2v2M20 16v2a2 2 0 0 1-2 2h-2M8 20H6a2 2 0 0 1-2-2v-2M8 10h8M8 14h5"></path></svg>',
  play: '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M8 5.5v13a1 1 0 0 0 1.5.86l10.5-6.5a1 1 0 0 0 0-1.72L9.5 4.64A1 1 0 0 0 8 5.5z"></path></svg>',
  pause: '<svg width="16" height="16" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="5" width="4" height="14" rx="1"></rect><rect x="14" y="5" width="4" height="14" rx="1"></rect></svg>',
  layers: '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m12 3 9 5-9 5-9-5z"></path><path d="m3 13 9 5 9-5"></path></svg>',
  yen: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M6 4l6 8 6-8M12 12v8M8 13h8M8 17h8"></path></svg>',
  check: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m5 12 5 5 9-10"></path></svg>',
  heart: '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 20s-7-4.4-7-10a4 4 0 0 1 7-2.6A4 4 0 0 1 19 10c0 5.6-7 10-7 10z"></path></svg>',
  pinLoc: '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 21s-7-6.2-7-11a7 7 0 0 1 14 0c0 4.8-7 11-7 11z"></path><circle cx="12" cy="10" r="2.5"></circle></svg>',
  upload: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 15V3M7 8l5-5 5 5M4 15v4a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-4"></path></svg>',
  download: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3v12M7 10l5 5 5-5M4 15v4a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-4"></path></svg>',
  extLink: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"></path></svg>',
  clock: '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#A3A39D" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"></circle><path d="M12 7v5l3 2"></path></svg>',
  file: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V9z"></path><path d="M14 3v6h6"></path></svg>',
  listCheck: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m3 6 2 2 3-3M3 13l2 2 3-3M12 7h9M12 14h9M12 20h9"></path></svg>',
  up: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 19V5M6 11l6-6 6 6"></path></svg>',
  key: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#A9A9A3" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="8" cy="15" r="4"></circle><path d="m11 12 9-9M17 6l3 3"></path></svg>',
  chevDown: '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"></path></svg>',
};

function esc(s) {
  return String(s == null ? '' : s).replace(/[&<>"']/g, c => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  }[c]));
}

function safeSha256(s) {
  return (typeof s === 'string' && /^[0-9a-fA-F]{64}$/.test(s)) ? s.toLowerCase() : '';
}

function safeHttpUrl(u) {
  if (typeof u !== 'string') return '';
  try {
    const parsed = new URL(u);
    return (parsed.protocol === 'http:' || parsed.protocol === 'https:') ? parsed.href : '';
  } catch { return ''; }
}

function parseJsonArr(s) {
  if (!s) return [];
  try { const a = JSON.parse(s); return Array.isArray(a) ? a : []; } catch { return []; }
}

function pad2(n) { return String(n).padStart(2, '0'); }

function fmtDate(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}.${pad2(d.getMonth() + 1)}.${pad2(d.getDate())}`;
}

function fmtTs(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}.${pad2(d.getMonth() + 1)}.${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

function fmtTsFull(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function fmtClock(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
}

function fmtRoomTime(ts) {
  if (!ts) return '';
  const d = new Date(ts * 1000);
  const now = new Date();
  const sameDay = d.getFullYear() === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate();
  if (sameDay) return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  const diffDays = Math.floor((now - d) / 86400000);
  if (diffDays === 1) return '昨天';
  if (d.getFullYear() === now.getFullYear()) return `${pad2(d.getMonth() + 1)}/${pad2(d.getDate())}`;
  return `${d.getFullYear()}.${pad2(d.getMonth() + 1)}`;
}

function fmtDayDivider(ts) {
  const d = new Date(ts * 1000);
  const days = ['周日', '周一', '周二', '周三', '周四', '周五', '周六'];
  return `${d.getFullYear()}.${pad2(d.getMonth() + 1)}.${pad2(d.getDate())} · ${days[d.getDay()]}`;
}

function fmtRelMs(ms) {
  if (!ms) return '';
  const diff = Math.max(0, Date.now() - ms);
  const mins = Math.floor(diff / 60000);
  if (mins < 1) return '刚刚';
  if (mins < 60) return `${mins} 分钟前`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs} 小时前`;
  const days = Math.floor(hrs / 24);
  if (days < 30) return `${days} 天前`;
  return fmtDate(Math.floor(ms / 1000));
}

function fmtBytes(b) {
  if (b == null || isNaN(b)) return '';
  if (b < 1024) return `${b} B`;
  if (b < 1048576) return `${(b / 1024).toFixed(1)} KB`;
  return `${(b / 1048576).toFixed(2)} MB`;
}

function fmtDuration(ms) {
  if (!ms || ms <= 0) return '0:01';
  const sec = Math.max(1, Math.round(ms / 1000));
  const m = Math.floor(sec / 60);
  const s = sec % 60;
  return `${m}:${pad2(s)}`;
}

function fmtSecClock(sec) {
  const s = Math.max(0, Math.floor(sec || 0));
  return `${pad2(Math.floor(s / 60))}:${pad2(s % 60)}`;
}

function currencySymbol(cur) {
  const map = { CNY: '¥', JPY: '¥', USD: '$', EUR: '€', GBP: '£', HKD: 'HK$' };
  return map[(cur || 'CNY').toUpperCase()] || ((cur || '') + ' ');
}

function fmtMinor(minor, scale, cur) {
  const s = Number.isFinite(scale) ? scale : 2;
  const val = Number(minor || 0);
  const neg = val < 0;
  const abs = Math.abs(val);
  const factor = Math.pow(10, s);
  const whole = Math.floor(abs / factor).toLocaleString('en-US');
  const frac = s > 0 ? '.' + String(abs % factor).padStart(s, '0') : '';
  return (neg ? '−' : '') + (cur ? currencySymbol(cur) : '') + whole + frac;
}

function toneFor(seedStr) {
  const s = String(seedStr || '');
  let h = 0;
  for (let i = 0; i < s.length; i++) h = (h * 31 + s.charCodeAt(i)) >>> 0;
  return TONES[h % TONES.length];
}

function avatarHtml(sha, label, size = 40, radius = 12, isMe = false) {
  const text = String(label || '?').trim();
  const initial = esc((isMe ? '我' : text.slice(0, 1)) || '?');
  const [bg, fg] = isMe ? TONES[0] : toneFor(text);
  const clean = safeSha256(sha);
  const fs = Math.round(size * 0.38);
  if (clean) {
    return `<span class="av-box" style="width:${size}px;height:${size}px;border-radius:${radius}px;background:${bg};color:${fg}"><img src="/blob/${clean}" loading="lazy" alt="${initial}"></span>`;
  }
  const ring = bg === '#F0EEE8' ? ';box-shadow:inset 0 0 0 1px #E2E0D8' : '';
  return `<span class="av-box" aria-hidden="true" style="width:${size}px;height:${size}px;border-radius:${radius}px;font-size:${fs}px;background:${bg};color:${fg}${ring}">${initial}</span>`;
}

function renderWeChatEmoji(escapedHtml) {
  return escapedHtml.replace(/\[([^\[\]<>]{1,12})\]/g, (full, key) => {
    const emoji = WECHAT_EMOJI_MAP[key];
    return emoji ? `<span class="wx-emoji" title="${full}">${emoji}</span>` : full;
  });
}

function renderMarked(text, spans) {
  if (!spans || !spans.length) return renderWeChatEmoji(esc(text));
  const bytes = new TextEncoder().encode(text);
  const dec = new TextDecoder();
  let out = '', cur = 0, idx = 0;
  for (const [s, e] of spans) {
    if (s > cur) out += renderWeChatEmoji(esc(dec.decode(bytes.slice(cur, s))));
    const delay = Math.min(idx * 90, 450);
    out += `<mark style="animation-delay:${delay}ms">` + renderWeChatEmoji(esc(dec.decode(bytes.slice(s, e)))) + '</mark>';
    cur = e;
    idx++;
  }
  if (cur < bytes.length) out += renderWeChatEmoji(esc(dec.decode(bytes.slice(cur))));
  return out;
}

function parseDateInput(str, endOfDay) {
  const s = (str || '').trim();
  if (!s || s === '今天') return null;
  const m = s.match(/^(\d{4})[.\-/](\d{1,2})[.\-/](\d{1,2})$/);
  if (!m) return null;
  const d = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]), endOfDay ? 23 : 0, endOfDay ? 59 : 0, endOfDay ? 59 : 0);
  return Math.floor(d.getTime() / 1000);
}

/* Global application state */
const STATE = {
  route: 'chat', // chat | search | moments | articles | ledger | archive | login
  status: null,
  rooms: [],
  roomById: {},
  solitaires: [],
  // Chat view state
  chat: {
    activeRoom: '',
    filter: 0, // 0 all, 1 pinned, 2 group, 3 biz
    filterFlip: false,
    roomQuery: '',
    contactMatches: null,
    messages: [],
    hasOlder: false,
    senderFilter: null, // { handle, name, avatar }
    anchorId: null,
    detailMobile: false,
    islandOpen: false,
    islandQuery: '',
    islandKind: 0,
    islandKindFlip: false,
    islandThisRoom: true,
    islandHasImage: false,
    islandSameImage: false,
    islandExclude: '',
    islandSender: null, // { handle, name }
    infoOpen: typeof window !== 'undefined' ? window.innerWidth >= 1180 : true,
    panel: 'info', // info | members | member | msg
    panelFlip: false,
    members: [],
    memberQuery: '',
    activeMember: null,
    activeMsgId: null,
    confirmDelete: false,
    blockRescan: true,
    expandedOcr: {},
    collapsedVoice: {},
    playingVoiceId: null,
    editingNote: false,
    editingTag: false,
    animateTimeline: true,
  },
  // Search view state
  search: {
    q: '',
    lastQ: null,
    exclude: '',
    scope: 0, // 0 msg, 1 moments, 2 articles
    scopeFlip: false,
    sort: 0, // 0 time, 1 relevance
    sortFlip: false,
    kind: 0, // 0 all, 1 body, 2 ocr, 3 voice, 4 forward
    kindFlip: false,
    room: '',
    sender: '',
    senderLabel: '',
    after: '',
    before: '',
    hasImage: false,
    sameImage: false,
    limit: 30,
    msgRes: null,
    momentRes: null,
    articleRes: null,
    loading: false,
  },
  // Moments view state
  moments: {
    rows: [],
    q: '',
    searchRes: null,
    loading: false,
    hasMore: true,
    showTop: false,
    notifOpen: false,
    notifs: [],
  },
  // Articles view state
  articles: {
    list: [],
    q: '',
    filter: 0, // 0 all, 1 complete, 2 pending/partial/blocked
    filterFlip: false,
    selectedId: null,
    current: null,
    readFlip: false,
    detailMobile: false,
    editingNote: false,
    editingTag: false,
  },
  // Ledger view state
  ledger: {
    tab: 0, // 0 statements, 1 transfers, 2 red_packets
    tabFlip: false,
    data: null,
    transfers: [],
    loaded: false,
    month: '', // '' = all months, or 'YYYY-MM'
    currency: '',
    q: '',
    showLimit: 60,
    highlightIds: [],
    trDir: 0, // 0 all, 1 in, 2 out
    trDirFlip: false,
    trQ: '',
    rpDir: 0, // 0 all, 1 in, 2 out
    rpDirFlip: false,
    rpQ: '',
  },
  // Archive view state
  archive: {
    loaded: false,
    animated: false,
    emoticons: [],
    packages: [],
    friendRequests: [],
    solitaires: [],
    showAllStickers: false,
  },
  // Login view state
  login: {
    phase: 'idle', // idle | verifying | done
    error: '',
  },
};

const RECENT_KEY = 'wx_db_recent_searches_v1';
function loadRecentSearches() {
  try {
    const arr = JSON.parse(localStorage.getItem(RECENT_KEY) || '[]');
    return Array.isArray(arr) ? arr.slice(0, 5) : [];
  } catch { return []; }
}
function saveRecentSearch(entry) {
  if (!entry || !entry.q) return;
  const list = loadRecentSearches().filter(x => x.q !== entry.q || x.meta !== entry.meta);
  list.unshift(entry);
  try { localStorage.setItem(RECENT_KEY, JSON.stringify(list.slice(0, 5))); } catch {}
}

let toastTimer = null;
function showToast(msg) {
  const el = document.getElementById('toast');
  if (!el) return;
  el.textContent = msg;
  el.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { el.hidden = true; }, 2600);
}

function openLightbox(url) {
  const lb = document.getElementById('lightbox');
  const img = document.getElementById('lightboxImg');
  const lnk = document.getElementById('lightboxLink');
  if (!lb || !img || !lnk) return;
  img.src = url;
  lnk.href = url;
  lb.hidden = false;
}

function closeLightbox() {
  const lb = document.getElementById('lightbox');
  const img = document.getElementById('lightboxImg');
  if (lb) lb.hidden = true;
  if (img) img.removeAttribute('src');
}

async function apiFetch(url, opts = {}) {
  const resp = await fetch(url, opts);
  if (resp.status === 401 && url !== '/api/auth/login') {
    STATE.route = 'login';
    STATE.login.phase = 'idle';
    STATE.login.error = '';
    renderApp();
    throw new Error('unauthorized');
  }
  return resp;
}

async function apiJson(url, opts = {}) {
  const resp = await apiFetch(url, opts);
  if (!resp.ok) {
    const txt = await resp.text().catch(() => resp.statusText);
    throw new Error(txt || ('HTTP ' + resp.status));
  }
  return resp.json();
}

function renderNavRail(activeRoute) {
  const items = [
    ['chat', ICONS.chat, '聊天'],
    ['search', ICONS.search, '检索'],
    ['moments', ICONS.moments, '朋友圈'],
    ['articles', ICONS.articles, '文章'],
    ['ledger', ICONS.ledger, '账单'],
    ['archive', ICONS.archive, '档案'],
  ];
  return `<nav aria-label="主导航" class="rail">
    <button type="button" class="brand mono" data-action="nav" data-route="chat" aria-label="wx-db 首页">wx</button>
    ${items.map(([key, icon, label]) => `
      <button type="button" class="rail-item ${activeRoute === key ? 'is-active' : ''}" data-action="nav" data-route="${key}" ${activeRoute === key ? 'aria-current="page"' : ''}>
        ${icon}<span class="rail-label">${label}</span>
      </button>
    `).join('')}
    <div style="flex:1"></div>
    <button type="button" class="rail-item" data-action="logout" aria-label="退出登录" title="退出登录">${ICONS.logout}</button>
  </nav>`;
}

function renderSegTrack({ items, activeIdx, flip, dark, lg, action, ariaLabel, widthStyle = '' }) {
  const count = items.length;
  const pad = lg ? 4 : 3;
  const cls = 'lens' + (dark ? ' dark' : '') + (flip ? ' lens-a' : ' lens-b');
  return `<div role="tablist" aria-label="${esc(ariaLabel)}" class="seg-track ${lg ? 'lg' : ''} ${dark ? 'dark' : ''}" style="${widthStyle}">
    <span aria-hidden="true" class="${cls}" style="top:${pad}px;bottom:${pad}px;left:${pad}px;width:calc((100% - ${pad * 2}px) / ${count});transform:translateX(${activeIdx * 100}%)"></span>
    ${items.map((it, i) => `
      <button type="button" role="tab" class="seg" aria-selected="${i === activeIdx ? 'true' : 'false'}" data-action="${action}" data-idx="${i}">
        ${esc(it.label)}${it.count != null ? `<span class="mono" style="font-size:11px;color:${dark ? '#A3A39D' : '#6B6B66'}">${esc(it.count)}</span>` : ''}
      </button>
    `).join('')}
  </div>`;
}

function parseRichPrefix(text) {
  const t = String(text || '');
  const m = t.match(/^\[([^\[\]]{1,48})\]\s*(.*)$/s);
  if (!m) return null;
  const inside = m[1].trim();
  const rest = (m[2] || '').trim();
  const trMatch = inside.match(/^(发起转账|已收款|已退还|转账)(?:\s+(.+))?$/);
  if (trMatch) {
    return { tag: '转账', sub: trMatch[1], amount: (trMatch[2] || '').replace(/￥/g, '¥').trim(), rest };
  }
  if (inside === '微信红包' || inside === '红包') {
    return { tag: '微信红包', rest };
  }
  const known = ['链接', '公众号文章', '视频号', '视频号直播', '小程序', '位置', '位置共享', '名片', '通话', '语音/视频通话', '文件', '表情', '视频链接', '系统', '微信礼物', '卡片'];
  const hit = known.find(k => inside === k || inside.startsWith(k + ' ·') || inside.startsWith(k + ':') || inside.startsWith(k + ' '));
  if (!hit) return null;
  return { tag: hit, inside, rest };
}

function msgKindLabel(m) {
  if (m.msg_type === 10000 || m.msg_type === 10002) return '系统消息';
  if (m.forwarded_json) return '合并转发';
  const atts = m.attachments || [];
  if (atts.some(a => a.role === 'image')) return '图片';
  if (atts.some(a => a.role === 'voice')) {
    const v = atts.find(a => a.role === 'voice');
    return v && v.duration_ms ? `语音 · ${fmtDuration(v.duration_ms)}` : '语音';
  }
  if (atts.some(a => a.role === 'video')) return '视频';
  if (atts.some(a => a.role === 'file')) return '文件';
  if (m.sticker_sha256) return '表情';
  const p = parseRichPrefix(m.text);
  if (p) return p.tag + (m.recalled ? ' · 已撤回' : '');
  return m.recalled ? '文本 · 已撤回' : '文本';
}
