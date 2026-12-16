import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import {
  MessageSquare,
  Search,
  Aperture,
  BookOpen,
  Receipt,
  HardDrive,
  LogOut,
  X,
  ChevronDown,
  ChevronUp,
  MapPin,
  ExternalLink,
  Filter,
  ZoomIn,
  ZoomOut,
  CircleDot,
  ChevronLeft,
  ChevronRight,
  Link2,
  Layers,
  FileText,
} from 'lucide-preact';
import {
  apiJson,
  blobUrl,
  fmtBytes,
  fmtDuration,
  fmtFullDateTime,
  fmtOffset,
  navigate,
  parseJsonSafe,
} from '../lib/api';
import { Avatar, KindChip } from './Motion';
import { TagAutocomplete } from './Controls';
import { prefersReducedMotion } from '../lib/liquidGlass';

// ---- Primary Navigation Rail (with spring-physics Liquid Glass Lens) ----

const NAV_ITEMS = [
  { key: 'chat', label: '聊天', path: '/chat', Icon: MessageSquare },
  { key: 'search', label: '检索', path: '/search', Icon: Search },
  { key: 'moments', label: '朋友圈', path: '/moments', Icon: Aperture },
  { key: 'articles', label: '文章', path: '/articles', Icon: BookOpen },
  { key: 'ledger', label: '账单', path: '/ledger', Icon: Receipt },
  { key: 'archive', label: '档案', path: '/archive', Icon: HardDrive },
];

export function Rail({ active, logoutOpen = false, onRequestLogout }) {
  const navRef = useRef(null);
  const lensRef = useRef(null);
  const itemRefs = useRef([]);
  const physRef = useRef({ x: 0, y: 0, vx: 0, vy: 0, init: false });
  const rafRef = useRef(null);

  const activeIdx = Math.max(
    0,
    NAV_ITEMS.findIndex((it) => it.key === active)
  );

  useLayoutEffect(() => {
    const lens = lensRef.current;
    const btn = itemRefs.current[activeIdx];
    if (!lens || !btn) return;

    const tx = btn.offsetLeft;
    const ty = btn.offsetTop;
    lens.style.width = `${btn.offsetWidth}px`;
    lens.style.height = `${btn.offsetHeight}px`;

    const st = physRef.current;
    if (!st.init || prefersReducedMotion()) {
      st.x = tx;
      st.y = ty;
      st.vx = 0;
      st.vy = 0;
      st.init = true;
      lens.style.transform = `translate3d(${tx}px, ${ty}px, 0)`;
      return;
    }

    if (rafRef.current) cancelAnimationFrame(rafRef.current);
    const k = 210;
    const c = 16;
    let last = performance.now();

    const tick = (now) => {
      const dt = Math.min(0.032, Math.max(0.001, (now - last) / 1000));
      last = now;
      st.vx += ((tx - st.x) * k - st.vx * c) * dt;
      st.vy += ((ty - st.y) * k - st.vy * c) * dt;
      st.x += st.vx * dt;
      st.y += st.vy * dt;

      const sy = 1 + Math.min(0.18, Math.abs(st.vy) / 900);
      const sx = 1 + Math.min(0.18, Math.abs(st.vx) / 900);
      const scaleX = sx > sy ? sx : 1 - (sy - 1) * 0.65;
      const scaleY = sy >= sx ? sy : 1 - (sx - 1) * 0.65;
      lens.style.transform = `translate3d(${st.x.toFixed(2)}px, ${st.y.toFixed(
        2
      )}px, 0) scale(${scaleX.toFixed(3)}, ${scaleY.toFixed(3)})`;

      if (
        Math.abs(tx - st.x) < 0.2 &&
        Math.abs(ty - st.y) < 0.2 &&
        Math.abs(st.vx) < 1.5 &&
        Math.abs(st.vy) < 1.5
      ) {
        st.x = tx;
        st.y = ty;
        st.vx = 0;
        st.vy = 0;
        lens.style.transform = `translate3d(${tx}px, ${ty}px, 0)`;
        rafRef.current = null;
        return;
      }
      rafRef.current = requestAnimationFrame(tick);
    };
    rafRef.current = requestAnimationFrame(tick);
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current);
    };
  }, [activeIdx]);

  return (
    <aside class="rail" aria-label="主导航">
      <nav ref={navRef} class="rail-nav">
        <span ref={lensRef} class="rail-lens" aria-hidden="true" />
        {NAV_ITEMS.map(({ key, label, path, Icon }, idx) => (
          <button
            key={key}
            ref={(el) => {
              itemRefs.current[idx] = el;
            }}
            type="button"
            class={`rail-item press ${active === key ? 'active' : ''}`}
            aria-current={active === key ? 'page' : undefined}
            onClick={() => navigate(path)}
          >
            <Icon size={20} strokeWidth={1.7} aria-hidden="true" />
            <span>{label}</span>
          </button>
        ))}
      </nav>
      <div class="rail-foot">
        <button
          type="button"
          class={`rail-logout press ${logoutOpen ? 'confirming' : ''}`}
          onClick={(e) => onRequestLogout?.(e.currentTarget.getBoundingClientRect())}
          aria-label="退出登录"
          aria-haspopup="dialog"
          aria-expanded={logoutOpen}
          title="退出登录"
        >
          <LogOut size={18} strokeWidth={1.7} aria-hidden="true" />
          <span>退出</span>
        </button>
      </div>
    </aside>
  );
}

// ---- Viewport-clamped Scrollable Popover ----

export function Popover({ anchorRect, onClose, title, children, width = 340 }) {
  const ref = useRef(null);
  const bodyRef = useRef(null);
  const [pos, setPos] = useState({ left: 16, top: 16, maxHeight: 560 });

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el || !anchorRect) return;

    const reposition = () => {
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      const margin = 16;
      const pw = Math.min(width, vw - margin * 2);
      const availMax = Math.max(240, vh - margin * 2);

      // Measure natural content height so short popovers hug content while tall ones shift up & scroll
      const headH = el.firstElementChild?.classList?.contains('popover-head')
        ? el.firstElementChild.offsetHeight
        : 0;
      const bodyScrollH = bodyRef.current ? bodyRef.current.scrollHeight : 320;
      const naturalH = Math.min(availMax, headH + bodyScrollH + 2);

      let left = anchorRect.right + 10;
      if (left + pw > vw - margin) left = anchorRect.left - pw - 10;
      if (left < margin) left = Math.max(margin, Math.min(vw - pw - margin, anchorRect.left));

      let top = anchorRect.top;
      if (top + naturalH > vh - margin) {
        top = Math.max(margin, vh - naturalH - margin);
      }
      if (top < margin) top = margin;

      const maxHeight = Math.max(200, vh - top - margin);
      setPos((prev) =>
        prev.left === left && prev.top === top && prev.maxHeight === maxHeight
          ? prev
          : { left, top, maxHeight }
      );
    };

    reposition();
    window.addEventListener('resize', reposition);
    let ro = null;
    if (typeof ResizeObserver !== 'undefined' && bodyRef.current) {
      ro = new ResizeObserver(reposition);
      ro.observe(bodyRef.current);
      if (bodyRef.current.firstElementChild) {
        ro.observe(bodyRef.current.firstElementChild);
      }
    }
    return () => {
      window.removeEventListener('resize', reposition);
      ro && ro.disconnect();
    };
  }, [anchorRect, width, title]);

  useEffect(() => {
    const prevFocus = document.activeElement;
    const onKey = (e) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && typeof prevFocus.focus === 'function') prevFocus.focus();
    };
  }, [onClose]);

  return (
    <>
      <div class="popover-backdrop" onClick={onClose} />
      <div
        ref={ref}
        role="dialog"
        aria-label={title || '详情'}
        class="popover pop-in"
        style={{
          left: `${pos.left}px`,
          top: `${pos.top}px`,
          width: `${width}px`,
          maxHeight: `${pos.maxHeight}px`,
        }}
      >
        {title && (
          <div class="popover-head">
            <strong class="truncate" style={{ fontSize: 'var(--fs-h2)', color: 'var(--ink)' }}>
              {title}
            </strong>
            <button type="button" class="icon-btn" aria-label="关闭" onClick={onClose}>
              <X size={16} aria-hidden="true" />
            </button>
          </div>
        )}
        <div ref={bodyRef} class={`popover-body ${title ? 'has-head' : ''}`}>
          <div>{children}</div>
        </div>
      </div>
    </>
  );
}

// ---- Right Drawer ----

export function Drawer({ title, subtitle, onClose, footer, children, width }) {
  useEffect(() => {
    const prevFocus = document.activeElement;
    const onKey = (e) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('keydown', onKey);
      if (prevFocus && typeof prevFocus.focus === 'function') prevFocus.focus();
    };
  }, [onClose]);

  return (
    <div
      class="scrim scrim-in"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        role="dialog"
        aria-modal="true"
        aria-label={title}
        class="drawer drawer-in"
        style={width ? { width: `min(${width}px, 100vw)` } : undefined}
      >
        <div class="drawer-head">
          <div style={{ minWidth: 0 }}>
            <h2 class="truncate">{title}</h2>
            {subtitle && (
              <div class="subtle" style={{ fontSize: 'var(--fs-meta)', marginTop: '2px' }}>
                {subtitle}
              </div>
            )}
          </div>
          <button type="button" class="icon-btn" aria-label="关闭抽屉" onClick={onClose}>
            <X size={18} aria-hidden="true" />
          </button>
        </div>
        <div class="drawer-body">{children}</div>
        {footer && <div class="drawer-foot">{footer}</div>}
      </div>
    </div>
  );
}

// ---- Media Lightbox with spring zoom/pan & floating liquid-glass pill (ref: motion-picture-zoom-pill) ----

export function Lightbox({ media, onClose, onLocate }) {
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const [liveMode, setLiveMode] = useState(false);
  const imgRef = useRef(null);
  const panRef = useRef({ x: 0, y: 0 });
  const dragRef = useRef({ active: false, startX: 0, startY: 0, baseX: 0, baseY: 0, moved: false });

  useEffect(() => {
    setZoom(1);
    panRef.current = { x: 0, y: 0 };
    setPan({ x: 0, y: 0 });
    setLiveMode(false);
  }, [media?.sha256, media?.liveVideoSha256]);

  const applyZoom = (next) => {
    const clamped = Math.max(1, Math.min(4, Number(next.toFixed(2))));
    setZoom(clamped);
    if (clamped <= 1.01) {
      panRef.current = { x: 0, y: 0 };
      setPan({ x: 0, y: 0 });
    }
  };

  useEffect(() => {
    if (!media) return;
    const onKey = (e) => {
      if (e.key === 'Escape') onClose();
      else if (media.kind !== 'video' && (e.key === '+' || e.key === '=')) {
        e.preventDefault();
        setZoom((z) => Math.min(4, Number((z + 0.5).toFixed(2))));
      } else if (media.kind !== 'video' && e.key === '-') {
        e.preventDefault();
        setZoom((z) => {
          const nz = Math.max(1, Number((z - 0.5).toFixed(2)));
          if (nz <= 1.01) setPan({ x: 0, y: 0 });
          return nz;
        });
      } else if (media.kind !== 'video' && (e.key === '0' || e.key.toLowerCase() === 'r')) {
        e.preventDefault();
        setZoom(1);
        setPan({ x: 0, y: 0 });
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [media, onClose]);

  if (!media) return null;
  const src = blobUrl(media.sha256);
  const hasLive = Boolean(media.liveVideoSha256);
  const isVideo = media.kind === 'video' || (hasLive && liveMode);
  const videoSrc = media.kind === 'video' ? src : blobUrl(media.liveVideoSha256);

  return (
    <div
      class="lightbox scrim-in"
      role="dialog"
      aria-modal="true"
      aria-label="媒体预览"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      {/* Detached circular Apple Liquid Glass Close Button (top-right) */}
      <button
        type="button"
        class="lb-close press"
        aria-label="关闭预览"
        title="关闭 (Esc)"
        onClick={onClose}
      >
        <X size={18} strokeWidth={2} aria-hidden="true" />
      </button>

      <div
        class="lb-stage"
        onClick={(e) => {
          if (e.target === e.currentTarget) onClose();
        }}
        onWheel={(e) => {
          if (isVideo) return;
          e.preventDefault();
          const step = e.deltaY < 0 ? 0.25 : -0.25;
          applyZoom(zoom + step);
        }}
      >
        {isVideo ? (
          <video key={videoSrc} src={videoSrc} controls autoPlay loop={hasLive && liveMode} playsInline />
        ) : (
          <img
            ref={imgRef}
            src={src}
            alt={media.alt || '原图预览'}
            draggable={false}
            class={`lb-img ${zoom > 1 ? 'zoomed' : ''} ${dragging ? 'dragging' : ''}`}
            style={{
              transform: `translate3d(${pan.x}px, ${pan.y}px, 0) scale(${zoom})`,
            }}
            onDoubleClick={(e) => {
              e.stopPropagation();
              if (zoom > 1.05) {
                applyZoom(1);
              } else {
                applyZoom(2.2);
              }
            }}
            onPointerDown={(e) => {
              if (e.button !== 0 || zoom <= 1) return;
              e.stopPropagation();
              e.currentTarget.setPointerCapture?.(e.pointerId);
              dragRef.current = {
                active: true,
                startX: e.clientX,
                startY: e.clientY,
                baseX: panRef.current.x,
                baseY: panRef.current.y,
                moved: false,
              };
              setDragging(true);
            }}
            onPointerMove={(e) => {
              const dg = dragRef.current;
              if (!dg.active) return;
              const dx = e.clientX - dg.startX;
              const dy = e.clientY - dg.startY;
              if (Math.abs(dx) > 3 || Math.abs(dy) > 3) dg.moved = true;
              const maxPan = (zoom - 1) * 460;
              const nx = Math.max(-maxPan, Math.min(maxPan, dg.baseX + dx));
              const ny = Math.max(-maxPan, Math.min(maxPan, dg.baseY + dy));
              panRef.current = { x: nx, y: ny };
              if (imgRef.current) {
                imgRef.current.style.transform = `translate3d(${nx.toFixed(1)}px, ${ny.toFixed(1)}px, 0) scale(${zoom})`;
              }
            }}
            onPointerUp={(e) => {
              if (!dragRef.current.active) return;
              dragRef.current.active = false;
              setDragging(false);
              setPan({ ...panRef.current });
              e.currentTarget.releasePointerCapture?.(e.pointerId);
            }}
            onPointerCancel={() => {
              dragRef.current.active = false;
              setDragging(false);
              setPan({ ...panRef.current });
            }}
          />
        )}
      </div>

      {/* Floating light-mode Apple Liquid Glass zoom & action pill */}
      <div class="lb-pill pop-in" role="toolbar" aria-label="媒体工具条">
        {media.notice && (
          <>
            <span class="lb-notice">{media.notice}</span>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {hasLive && (
          <>
            <button
              type="button"
              class={`lb-btn press ${liveMode ? 'live-on' : ''}`}
              aria-pressed={liveMode}
              onClick={() => {
                setLiveMode((v) => !v);
                setZoom(1);
                setPan({ x: 0, y: 0 });
              }}
            >
              <CircleDot size={14} aria-hidden="true" />
              <span>{liveMode ? '静态图' : '实况'}</span>
            </button>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {!isVideo && (
          <>
            <button
              type="button"
              class="lb-btn icon-only press"
              aria-label="缩小"
              disabled={zoom <= 1}
              onClick={() => applyZoom(zoom - 0.5)}
            >
              <ZoomOut size={15} aria-hidden="true" />
            </button>
            <button
              type="button"
              class={`lb-btn lb-pct mono press ${zoom > 1.01 ? 'zoomed' : ''}`}
              aria-label="重置缩放"
              title="点击恢复 100% (0)"
              onClick={() => applyZoom(1)}
            >
              {Math.round(zoom * 100)}%
            </button>
            <button
              type="button"
              class="lb-btn icon-only press"
              aria-label="放大"
              disabled={zoom >= 4}
              onClick={() => applyZoom(zoom + 0.5)}
            >
              <ZoomIn size={15} aria-hidden="true" />
            </button>
            <span class="lb-sep" aria-hidden="true" />
          </>
        )}
        {media.roomId && media.messageId && onLocate && (
          <button
            type="button"
            class="lb-btn press"
            onClick={() => {
              onLocate(media.roomId, media.messageId);
              onClose();
            }}
          >
            <MapPin size={14} aria-hidden="true" />
            定位消息
          </button>
        )}
        <a
          href={blobUrl(media.sha256, { raw: true })}
          target="_blank"
          rel="noopener noreferrer"
          class="lb-btn"
        >
          <ExternalLink size={14} aria-hidden="true" />
          原文件
        </a>
      </div>
    </div>
  );
}

// ---- Contact / Group Profile Popover ----

export function ProfilePopover({
  handle,
  roomContext,
  anchorRect,
  onClose,
  onFilterSender,
  onOpenChat,
}) {
  const [profile, setProfile] = useState(null);
  const [solitaires, setSolitaires] = useState([]);
  const [err, setErr] = useState(null);

  useEffect(() => {
    let alive = true;
    setProfile(null);
    setErr(null);
    apiJson(`/api/contacts/${encodeURIComponent(handle)}/profile`)
      .then((d) => {
        if (!alive) return;
        setProfile(d);
        if (d.kind === 'group') {
          apiJson(`/api/solitaires?room=${encodeURIComponent(handle)}`)
            .then((s) => alive && setSolitaires(s || []))
            .catch(() => {});
        }
      })
      .catch((e) => alive && setErr(e.message));
    return () => {
      alive = false;
    };
  }, [handle]);

  const labels = parseJsonSafe(profile?.labels_json, []);
  const displayName = profile?.remark || profile?.nickname || profile?.alias_id || handle;

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} width={356}>
      {err ? (
        <div class="subtle" style={{ padding: '12px 0' }}>
          暂无资料（{handle}）
        </div>
      ) : !profile ? (
        <div class="subtle" style={{ padding: '12px 0' }}>
          正在载入资料…
        </div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: '14px' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: '12px' }}>
            <Avatar id={profile.handle} name={displayName} sha256={profile.avatar_sha256} size={48} />
            <div style={{ minWidth: 0, flex: 1 }}>
              <div style={{ fontSize: 'var(--fs-h2)', fontWeight: 600, color: 'var(--ink)' }}>
                {displayName}
              </div>
              {profile.nickname && profile.remark && profile.nickname !== profile.remark && (
                <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                  昵称：{profile.nickname}
                </div>
              )}
              <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                {profile.alias_id || profile.handle}
              </div>
            </div>
            <button type="button" class="icon-btn" aria-label="关闭" onClick={onClose}>
              <X size={16} aria-hidden="true" />
            </button>
          </div>

          {(profile.region || profile.signature) && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: '4px', fontSize: 'var(--fs-meta)' }}>
              {profile.region && <div class="subtle">地区：{profile.region}</div>}
              {profile.signature && <div class="muted">{profile.signature}</div>}
            </div>
          )}

          {labels.length > 0 && (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
              {labels.map((lb) => (
                <span key={lb} class="chip">
                  {lb}
                </span>
              ))}
            </div>
          )}

          {profile.shared_rooms && profile.shared_rooms.length > 0 && (
            <div>
              <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
                共同群聊（{profile.shared_rooms.length}）
              </div>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: '6px' }}>
                {profile.shared_rooms.slice(0, 8).map(([rid, rtitle]) => (
                  <button
                    key={rid}
                    type="button"
                    class="chip press"
                    style={{ border: 0, cursor: 'pointer' }}
                    onClick={() => {
                      onClose();
                      onOpenChat(rid);
                    }}
                  >
                    {rtitle}
                  </button>
                ))}
              </div>
            </div>
          )}

          {solitaires.length > 0 && (
            <div>
              <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
                本群接龙（{solitaires.length}）
              </div>
              {solitaires.slice(0, 3).map((s) => (
                <div
                  key={s.sid}
                  style={{
                    fontSize: 'var(--fs-meta)',
                    padding: '6px 8px',
                    borderRadius: '8px',
                    background: 'var(--paper)',
                    marginBottom: '4px',
                  }}
                >
                  {s.title || s.content.slice(0, 60)}
                </div>
              ))}
            </div>
          )}

          <div
            style={{
              display: 'flex',
              flexWrap: 'wrap',
              gap: '8px',
              paddingTop: '10px',
              borderTop: '1px solid var(--line-inner)',
            }}
          >
            {roomContext && profile.kind === 'person' && onFilterSender && (
              <button
                type="button"
                class="btn btn-secondary btn-sm press"
                onClick={() => {
                  onFilterSender(profile.handle, displayName);
                  onClose();
                }}
              >
                <Filter size={13} aria-hidden="true" />
                只看 TA 的发言
              </button>
            )}
            {profile.dm_room_id && profile.dm_room_id !== roomContext && (
              <button
                type="button"
                class="btn btn-secondary btn-sm press"
                onClick={() => {
                  onClose();
                  onOpenChat(profile.dm_room_id);
                }}
              >
                聊天记录
              </button>
            )}
            <button
              type="button"
              class="btn btn-primary btn-sm press"
              onClick={() => {
                onClose();
                if (profile.kind === 'group') {
                  navigate(`/search?room=${encodeURIComponent(profile.handle)}`);
                } else {
                  navigate(`/search?sender=${encodeURIComponent(profile.handle)}`);
                }
              }}
            >
              <Search size={13} aria-hidden="true" />
              {profile.kind === 'group' ? '搜索群内消息' : '搜索 TA 的消息'}
            </button>
          </div>
        </div>
      )}
    </Popover>
  );
}

// ---- Message Detail Popover (metadata + OCR/transcript + editable note/tags) ----

export function MessageDetailPopover({ message, anchorRect, onClose, onUpdated, showToast }) {
  const [note, setNote] = useState(message.note || '');
  const [tags, setTags] = useState(() => parseJsonSafe(message.tags_json, []));
  const [saving, setSaving] = useState(false);

  const saveAnnotations = async () => {
    setSaving(true);
    try {
      await apiJson('/api/annotate', {
        method: 'POST',
        body: {
          kind: 'message',
          id: message.id,
          note: note.trim() ? note.trim() : null,
          tags,
        },
      });
      showToast('已保存备注与标签');
      onUpdated && onUpdated({ ...message, note: note.trim() || null, tags_json: JSON.stringify(tags) });
      onClose();
    } catch (e) {
      showToast(`保存失败：${e.message}`);
    } finally {
      setSaving(false);
    }
  };

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} title="消息详情" width={380}>
      <div style={{ display: 'flex', flexDirection: 'column', gap: '12px', fontSize: 'var(--fs-meta)' }}>
        <div style={{ display: 'grid', gridTemplateColumns: '72px 1fr', gap: '6px 10px' }}>
          <span class="subtle">发送时间</span>
          <span class="mono">{fmtFullDateTime(message.sent_ts)}</span>
          <span class="subtle">消息类型</span>
          <span class="mono">
            type {message.msg_type} / sub {message.sub_type}
          </span>
          {message.server_id != null && (
            <>
              <span class="subtle">Server ID</span>
              <span class="mono">{message.server_id}</span>
            </>
          )}
          <span class="subtle">Msg Key</span>
          <span class="mono truncate" title={message.msg_key}>
            {message.msg_key}
          </span>
        </div>

        {(message.attachments || []).length > 0 && (
          <div style={{ borderTop: '1px solid var(--line-inner)', paddingTop: '10px' }}>
            <div class="subtle" style={{ marginBottom: '6px' }}>
              附件（{message.attachments.length}）
            </div>
            {message.attachments.map((a) => (
              <div
                key={a.slot}
                style={{
                  padding: '8px 10px',
                  borderRadius: '10px',
                  background: 'var(--paper)',
                  marginBottom: '6px',
                  display: 'flex',
                  flexDirection: 'column',
                  gap: '4px',
                }}
              >
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                  <strong>{a.filename || a.role}</strong>
                  <span class="chip">{a.blob_status || a.quality}</span>
                </div>
                <div class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                  {[
                    a.bytes != null ? fmtBytes(a.bytes) : null,
                    a.width && a.height ? `${a.width}×${a.height}` : null,
                    a.mime || null,
                    a.quality,
                  ]
                    .filter(Boolean)
                    .join(' · ')}
                </div>
                {a.ocr_text && <div class="ocr-box">{a.ocr_text}</div>}
                {a.transcript_text && <div class="ocr-box">{a.transcript_text}</div>}
                {a.blob_sha256 && a.blob_status === 'present' && (
                  <div style={{ display: 'flex', gap: '8px', marginTop: '4px' }}>
                    <a
                      href={blobUrl(a.blob_sha256, { raw: true })}
                      target="_blank"
                      rel="noopener noreferrer"
                      class="btn btn-secondary btn-sm"
                    >
                      下载原文件
                    </a>
                  </div>
                )}
              </div>
            ))}
          </div>
        )}

        <div style={{ borderTop: '1px solid var(--line-inner)', paddingTop: '10px' }}>
          <label class="subtle" style={{ display: 'block', marginBottom: '4px' }}>
            备注
          </label>
          <textarea
            rows={2}
            value={note}
            onInput={(e) => setNote(e.currentTarget.value)}
            placeholder="添加备注…"
            style={{
              width: '100%',
              padding: '8px 10px',
              borderRadius: '10px',
              border: 0,
              background: 'var(--paper)',
              boxShadow: 'var(--ring)',
              resize: 'vertical',
            }}
          />
        </div>

        <div>
          <div class="subtle" style={{ marginBottom: '6px' }}>
            标签
          </div>
          <TagAutocomplete tags={tags} onChange={setTags} />
        </div>

        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: '8px', paddingTop: '6px' }}>
          <button type="button" class="btn btn-ghost btn-sm" onClick={onClose}>
            取消
          </button>
          <button
            type="button"
            class="btn btn-primary btn-sm press"
            disabled={saving}
            onClick={saveAnnotations}
          >
            {saving ? '保存中…' : '保存'}
          </button>
        </div>
      </div>
    </Popover>
  );
}

// ---- Recursive Merged Forward Popover (links, nested drill-down, inline media) ----

function isSafeHttpUrl(url) {
  if (!url || typeof url !== 'string') return false;
  return /^https?:\/\//i.test(url.trim());
}

function hostFromUrl(url) {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch {
    return '';
  }
}

export function ForwardPopover({
  title,
  items,
  attachments = [],
  roomId,
  messageId,
  anchorRect,
  onClose,
  onOpenLightbox,
}) {
  const [stack, setStack] = useState([{ title: title || '聊天记录', items: items || [] }]);

  useEffect(() => {
    setStack([{ title: title || '聊天记录', items: items || [] }]);
  }, [title, items]);

  const current = stack[stack.length - 1];
  const depth = stack.length;
  const fwdAtts = (attachments || []).filter((a) => a.slot?.startsWith('fwd_'));

  // Match `fwd_*` attachments to sub-items by `dataid` contained in attachment filename stem
  const matchedSlots = new Set();
  const findAttForItem = (it) => {
    if (!it.dataid || fwdAtts.length === 0) return null;
    const found = fwdAtts.find(
      (a) =>
        !matchedSlots.has(a.slot) &&
        a.filename &&
        (a.filename === it.dataid || a.filename.includes(it.dataid))
    );
    if (found) matchedSlots.add(found.slot);
    return found || null;
  };

  const renderSubItems = (list) =>
    (list || []).map((it, i) => {
      const isNested =
        (Array.isArray(it.items) && it.items.length > 0) || it.datatype === '17';
      const isLink =
        (it.datatype === '5' || Boolean(it.url)) && !isNested;
      const safeUrl = isSafeHttpUrl(it.url) ? it.url.trim() : null;
      const att = findAttForItem(it);

      return (
        <div key={`${depth}-${i}`} class="fwd-row">
          <div class="fwd-row-head">
            <strong class="fwd-who">{it.sender || '成员'}</strong>
            {it.time && <span class="mono subtle fwd-time">{it.time}</span>}
          </div>

          {isNested ? (
            <button
              type="button"
              class="fwd-nested-card press"
              disabled={!it.items?.length}
              onClick={() => {
                if (it.items?.length) {
                  setStack((prev) => [
                    ...prev,
                    { title: it.title || '聊天记录', items: it.items },
                  ]);
                }
              }}
            >
              <div class="fwd-nested-top">
                <span class="fwd-nested-title">
                  <Layers size={13} aria-hidden="true" />
                  <span>{it.title || '聊天记录'}</span>
                </span>
                {it.items?.length > 0 && (
                  <span class="fwd-nested-cnt mono">
                    {it.items.length} 条
                    <ChevronRight size={13} aria-hidden="true" />
                  </span>
                )}
              </div>
              {it.items?.length > 0 ? (
                <div class="fwd-nested-previews">
                  {it.items.slice(0, 2).map((sub, si) => (
                    <div key={si} class="subtle truncate">
                      {sub.sender ? `${sub.sender}：` : ''}
                      {sub.datatype === '5' || sub.url ? `[链接] ${sub.text || sub.title}` : sub.text || sub.title}
                    </div>
                  ))}
                </div>
              ) : (
                <div class="subtle" style={{ fontSize: 'var(--fs-meta)' }}>
                  {it.text || '[嵌套聊天记录]'}
                </div>
              )}
            </button>
          ) : isLink ? (
            safeUrl ? (
              <a
                href={safeUrl}
                target="_blank"
                rel="noopener noreferrer"
                class="fwd-link-card"
              >
                <span class="fwd-link-ico" aria-hidden="true">
                  <Link2 size={14} />
                </span>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div class="fwd-link-title">{it.title || it.text || '网页链接'}</div>
                  {it.desc && <div class="fwd-link-desc">{it.desc}</div>}
                  <div class="fwd-link-host mono">{hostFromUrl(safeUrl) || safeUrl}</div>
                </div>
                <ExternalLink size={13} class="subtle" style={{ flexShrink: 0 }} aria-hidden="true" />
              </a>
            ) : (
              <div class="fwd-link-card static">
                <span class="fwd-link-ico" aria-hidden="true">
                  <Link2 size={14} />
                </span>
                <div style={{ flex: 1, minWidth: 0 }}>
                  <div class="fwd-link-title">{it.title || it.text || '[链接]'}</div>
                  {it.desc && <div class="fwd-link-desc">{it.desc}</div>}
                </div>
              </div>
            )
          ) : att && att.role === 'image' && (att.blob_sha256 || att.thumb_sha256) ? (
            <button
              type="button"
              class="fwd-inline-img"
              onClick={() =>
                onOpenLightbox &&
                onOpenLightbox({
                  sha256: att.blob_sha256 || att.thumb_sha256,
                  kind: 'image',
                  roomId,
                  messageId,
                })
              }
            >
              <img
                src={blobUrl(att.thumb_sha256 || att.blob_sha256, { thumb: 480 })}
                alt={it.text || '转发图片'}
                loading="lazy"
              />
            </button>
          ) : att && att.blob_sha256 ? (
            <a
              href={blobUrl(att.blob_sha256, { raw: true })}
              target="_blank"
              rel="noopener noreferrer"
              class="fwd-inline-file"
            >
              <FileText size={14} aria-hidden="true" />
              <span class="truncate">{it.title || att.filename || it.text || '文件'}</span>
              {att.bytes != null && <span class="mono subtle">{fmtBytes(att.bytes)}</span>}
            </a>
          ) : (
            <div class="fwd-text">{it.text || it.title || ''}</div>
          )}
        </div>
      );
    });

  const renderedRows = renderSubItems(current.items);
  const unmatchedAtts = depth === 1 ? fwdAtts.filter((a) => !matchedSlots.has(a.slot)) : [];

  return (
    <Popover anchorRect={anchorRect} onClose={onClose} title={current.title} width={450}>
      {depth > 1 && (
        <div class="fwd-crumb">
          <button
            type="button"
            class="fwd-back press"
            onClick={() => setStack((prev) => prev.slice(0, -1))}
          >
            <ChevronLeft size={14} aria-hidden="true" />
            <span>返回「{stack[depth - 2].title}」</span>
          </button>
          <span class="mono subtle" style={{ fontSize: '11px' }}>
            第 {depth} 层
          </span>
        </div>
      )}

      <div class="fwd-list">
        {renderedRows}

        {unmatchedAtts.length > 0 && (
          <div class="fwd-extra-media">
            <div class="subtle" style={{ fontSize: 'var(--fs-micro)', marginBottom: '6px' }}>
              附带媒体（{unmatchedAtts.length}）
            </div>
            <div class="fwd-extra-grid">
              {unmatchedAtts.map((a) =>
                a.role === 'image' && (a.blob_sha256 || a.thumb_sha256) ? (
                  <button
                    key={a.slot}
                    type="button"
                    class="fwd-extra-thumb"
                    onClick={() =>
                      onOpenLightbox &&
                      onOpenLightbox({
                        sha256: a.blob_sha256 || a.thumb_sha256,
                        kind: 'image',
                        roomId,
                        messageId,
                      })
                    }
                  >
                    <img
                      src={blobUrl(a.thumb_sha256 || a.blob_sha256, { thumb: 240 })}
                      alt=""
                      loading="lazy"
                    />
                  </button>
                ) : (
                  <a
                    key={a.slot}
                    href={a.blob_sha256 ? blobUrl(a.blob_sha256, { raw: true }) : '#'}
                    target="_blank"
                    rel="noopener noreferrer"
                    class="fwd-inline-file"
                  >
                    <FileText size={13} aria-hidden="true" />
                    <span class="truncate">{a.filename || a.slot}</span>
                  </a>
                )
              )}
            </div>
          </div>
        )}
      </div>
    </Popover>
  );
}

// ---- Liquid Glass Waveform Studio Player (clean-room, ref: apple-glass-waveform-trim) ----
// 42 crisp amplitude bars, luminous active window, sweeping playhead,
// draggable convex crystal scrub handle, centered frosted time pill, and synced Whisper segments.

const WAVE_42 = [
  24, 38, 52, 40, 74, 62, 88, 56, 36, 68, 92, 76, 48, 34, 64, 96, 80, 58, 42, 72, 86,
  60, 44, 78, 90, 66, 38, 54, 84, 70, 46, 62, 88, 74, 52, 36, 66, 58, 42, 48, 34, 26,
];

export function VoicePlayer({ attachment }) {
  const audioRef = useRef(null);
  const trackRef = useRef(null);
  const windowRef = useRef(null);
  const playedBarsRef = useRef(null);
  const handleRef = useRef(null);
  const timeTextRef = useRef(null);
  const rafRef = useRef(null);
  const progressRef = useRef(0);
  const lastSecRef = useRef(0);
  const dragRef = useRef({ active: false, startX: 0, moved: false });
  const [playing, setPlaying] = useState(false);
  const [scrubbing, setScrubbing] = useState(false);
  const [durMs, setDurMs] = useState(attachment.duration_ms || 0);
  const [activeSegIdx, setActiveSegIdx] = useState(-1);
  const [expanded, setExpanded] = useState(false);

  const segments = parseJsonSafe(attachment.transcript_segments_json, []);
  const hasTranscript = Boolean(attachment.transcript_text || segments.length > 0);

  // Pure GPU-composited progress paint (zero React re-renders, zero CSS layout thrash)
  const paintProgress = (ratio, ms) => {
    const p = Math.max(0, Math.min(1, ratio));
    progressRef.current = p;
    if (windowRef.current) {
      windowRef.current.style.transform = `scaleX(${p.toFixed(5)})`;
    }
    if (playedBarsRef.current) {
      playedBarsRef.current.style.clipPath = `inset(0 ${((1 - p) * 100).toFixed(3)}% 0 0)`;
    }
    if (handleRef.current && trackRef.current) {
      const w = trackRef.current.clientWidth;
      handleRef.current.style.transform = `translate3d(${(p * w).toFixed(2)}px, 0, 0) translateX(-50%)`;
    }
    const sec = Math.floor(ms / 1000);
    if (timeTextRef.current && sec !== lastSecRef.current) {
      lastSecRef.current = sec;
      timeTextRef.current.textContent = fmtDuration(ms);
    }
    if (expanded && segments.length > 0) {
      const idx = segments.findIndex((seg) => {
        const s = seg.start_ms ?? 0;
        const e = seg.end_ms ?? s + 4000;
        return ms >= s && ms <= e;
      });
      setActiveSegIdx((prev) => (prev === idx ? prev : idx));
    }
  };

  // Sync initial / resized handle position
  useLayoutEffect(() => {
    paintProgress(progressRef.current, progressRef.current * durMs);
  }, [durMs]);

  // Locked 60/120fps requestAnimationFrame loop while playing
  useEffect(() => {
    if (!playing) {
      if (rafRef.current) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      return;
    }

    let lastAudioT = audioRef.current?.currentTime ?? 0;
    let lastPerf = performance.now();

    const tick = (now) => {
      const a = audioRef.current;
      if (!a || a.paused || a.ended) {
        rafRef.current = null;
        return;
      }
      if (!dragRef.current.active) {
        const rawT = a.currentTime;
        const dur = isFinite(a.duration) && a.duration > 0 ? a.duration : durMs / 1000;
        // Interpolate smoothly between browser audio-clock ticks while clamping drift
        if (Math.abs(rawT - lastAudioT) > 0.0005) {
          lastAudioT = rawT;
          lastPerf = now;
        }
        const elapsed = Math.min(0.08, Math.max(0, (now - lastPerf) / 1000));
        const smoothT = Math.min(dur || rawT, lastAudioT + elapsed);
        const ms = Math.round(smoothT * 1000);
        const ratio = dur > 0 ? smoothT / dur : 0;
        paintProgress(ratio, ms);
      }
      rafRef.current = requestAnimationFrame(tick);
    };

    rafRef.current = requestAnimationFrame(tick);
    return () => {
      if (rafRef.current) {
        cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
    };
  }, [playing, durMs, expanded]);

  const togglePlay = () => {
    const a = audioRef.current;
    if (!a || !attachment.blob_sha256) return;
    if (playing) a.pause();
    else a.play().catch(() => {});
  };

  const seekToMs = (ms, autoPlay = false) => {
    const a = audioRef.current;
    const total = (a && isFinite(a.duration) && a.duration > 0 ? Math.round(a.duration * 1000) : durMs) || 0;
    const clamped = Math.max(0, total ? Math.min(total, ms) : ms);
    const ratio = total > 0 ? clamped / total : 0;
    lastSecRef.current = -1;
    paintProgress(ratio, clamped);
    if (a) {
      a.currentTime = clamped / 1000;
      if (autoPlay && !playing) a.play().catch(() => {});
    }
  };

  const seekFromClientX = (clientX) => {
    const tr = trackRef.current;
    const a = audioRef.current;
    const total = (a && isFinite(a.duration) && a.duration > 0 ? Math.round(a.duration * 1000) : durMs) || 0;
    if (!tr || !total) return;
    const rect = tr.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    seekToMs(Math.round(ratio * total), false);
  };

  return (
    <div class={`vg-card ${playing ? 'playing' : ''}`}>
      {attachment.blob_sha256 && (
        <audio
          ref={audioRef}
          src={blobUrl(attachment.blob_sha256)}
          preload="metadata"
          onPlay={() => setPlaying(true)}
          onPause={() => setPlaying(false)}
          onEnded={() => {
            setPlaying(false);
            setActiveSegIdx(-1);
            lastSecRef.current = -1;
            paintProgress(0, 0);
          }}
          onLoadedMetadata={(e) => {
            if (isFinite(e.currentTarget.duration)) {
              setDurMs(Math.round(e.currentTarget.duration * 1000));
            }
          }}
        />
      )}

      {/* Centered frosted range/time pill above waveform (no play button) */}
      <div class="vg-top-row">
        <span class="vg-spacer" aria-hidden="true" />
        <div class="vg-range-pill mono">
          {playing && <span class="vg-live-dot" aria-hidden="true" />}
          <span ref={timeTextRef} class="vg-time-cur">0:00</span>
          <span class="subtle">/</span>
          <span class="subtle">{fmtDuration(durMs)}</span>
        </div>
        {hasTranscript ? (
          <button
            type="button"
            class="vg-tr-btn press"
            aria-label={expanded ? '收起转写' : '展开转写'}
            onClick={() => setExpanded((v) => !v)}
          >
            <span>转写</span>
            {expanded ? <ChevronUp size={13} aria-hidden="true" /> : <ChevronDown size={13} aria-hidden="true" />}
          </button>
        ) : (
          <span class="vg-spacer" aria-hidden="true" />
        )}
      </div>

      {/* 42-bar waveform stage: click directly to play/pause, drag to scrub at locked 60/120fps */}
      <div
        ref={trackRef}
        class="vg-stage"
        role="button"
        tabIndex={0}
        aria-label={playing ? '点击暂停语音，拖动调整进度' : '点击播放语音，拖动调整进度'}
        title="点击播放 / 暂停，拖动滑块调整进度"
        onKeyDown={(e) => {
          if (e.key === ' ' || e.key === 'Enter') {
            e.preventDefault();
            togglePlay();
          }
        }}
        onPointerDown={(e) => {
          if (e.button !== 0 || !attachment.blob_sha256) return;
          e.currentTarget.setPointerCapture(e.pointerId);
          dragRef.current = { active: true, startX: e.clientX, moved: false };
          setScrubbing(true);
        }}
        onPointerMove={(e) => {
          const dg = dragRef.current;
          if (!dg.active) return;
          if (!dg.moved && Math.abs(e.clientX - dg.startX) > 5) {
            dg.moved = true;
          }
          if (dg.moved) seekFromClientX(e.clientX);
        }}
        onPointerUp={(e) => {
          const dg = dragRef.current;
          if (!dg.active) return;
          dg.active = false;
          setScrubbing(false);
          e.currentTarget.releasePointerCapture?.(e.pointerId);
          if (!dg.moved) {
            togglePlay();
          }
        }}
        onPointerCancel={() => {
          dragRef.current.active = false;
          setScrubbing(false);
        }}
      >
        <div ref={windowRef} class="vg-window" aria-hidden="true" />
        {/* Base unplayed waveform bars */}
        <div class="vg-bars vg-bars-base" aria-hidden="true">
          {WAVE_42.map((h, idx) => (
            <span key={idx} class="vg-bar" style={{ height: `${h}%` }} />
          ))}
        </div>
        {/* GPU-clipped played waveform bars sweeping seamlessly behind the playhead */}
        <div ref={playedBarsRef} class="vg-bars vg-bars-played" aria-hidden="true">
          {WAVE_42.map((h, idx) => (
            <span key={idx} class="vg-bar played" style={{ height: `${h}%` }} />
          ))}
        </div>
        <div
          ref={handleRef}
          class={`vg-handle ${scrubbing ? 'dragging' : ''}`}
          aria-hidden="true"
        >
          <span class="vg-needle" />
          <span class="vg-crystal" />
        </div>
      </div>

      {expanded && hasTranscript && (
        <div class="voice-segs">
          {segments.length > 0 ? (
            segments.map((seg, idx) => {
              const start = seg.start_ms ?? 0;
              const active = playing && activeSegIdx === idx;
              return (
                <button
                  key={idx}
                  type="button"
                  class={`voice-seg ${active ? 'active' : ''}`}
                  onClick={() => seekToMs(start, true)}
                >
                  <span class="mono subtle" style={{ fontSize: 'var(--fs-micro)' }}>
                    {fmtOffset(start)}
                  </span>
                  <span>{seg.text}</span>
                </button>
              );
            })
          ) : (
            <div style={{ fontSize: 'var(--fs-meta)', color: 'var(--muted)' }}>
              {attachment.transcript_text}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
