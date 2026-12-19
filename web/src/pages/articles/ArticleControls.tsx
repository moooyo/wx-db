import type { RefObject } from 'preact';
import { useEffect, useMemo, useRef, useState } from 'preact/hooks';
import { ArrowLeft, ArrowUp, CheckCircle2, Clock, Upload } from 'lucide-preact';

export interface LiquidDropzoneProps {
  accept?: string;
  label?: string;
  hint?: string;
  onFile: (file: File) => Promise<boolean | void> | boolean | void;
  inputRef?: RefObject<HTMLInputElement>;
}

export function LiquidDropzone({
  accept = '.mhtml,.mht',
  label = '导入 .mhtml',
  hint = '拖放文件到此，或点击选取',
  onFile,
  inputRef: externalRef,
}: LiquidDropzoneProps) {
  const internalRef = useRef<HTMLInputElement>(null);
  const fileRef = externalRef || internalRef;
  const [phase, setPhase] = useState<'idle' | 'over' | 'busy' | 'done'>('idle');
  const [fileName, setFileName] = useState('');
  const dragDepthRef = useRef(0);

  const handlePicked = async (file: File | undefined) => {
    if (!file || phase === 'busy') return;
    setFileName(file.name || '');
    setPhase('busy');
    try {
      const ok = await onFile(file);
      if (ok !== false) {
        setPhase('done');
        setTimeout(() => {
          setPhase('idle');
          setFileName('');
        }, 1600);
      } else {
        setPhase('idle');
      }
    } catch {
      setPhase('idle');
    }
  };

  return (
    <>
      <input
        ref={fileRef}
        type="file"
        accept={accept}
        hidden
        onChange={(e) => {
          const f = e.currentTarget.files?.[0];
          e.currentTarget.value = '';
          if (f) void handlePicked(f);
        }}
      />
      <div
        class={`ldz-zone phase-${phase}`}
        role="button"
        tabIndex={0}
        aria-label={label}
        onClick={() => phase !== 'busy' && fileRef.current?.click()}
        onKeyDown={(e) => {
          if ((e.key === 'Enter' || e.key === ' ') && phase !== 'busy') {
            e.preventDefault();
            fileRef.current?.click();
          }
        }}
        onDragEnter={(e) => {
          e.preventDefault();
          dragDepthRef.current += 1;
          if (phase !== 'busy') setPhase('over');
        }}
        onDragOver={(e) => {
          e.preventDefault();
          if (phase === 'idle') setPhase('over');
        }}
        onDragLeave={(e) => {
          e.preventDefault();
          dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
          if (dragDepthRef.current === 0 && phase === 'over') setPhase('idle');
        }}
        onDrop={(e) => {
          e.preventDefault();
          dragDepthRef.current = 0;
          const f = e.dataTransfer?.files?.[0];
          if (f) void handlePicked(f);
          else setPhase('idle');
        }}
      >
        <span class="ldz-ripple" aria-hidden="true" />
        <span class="ldz-sheen" aria-hidden="true" />
        <span class="ldz-ico">
          {phase === 'done' ? (
            <CheckCircle2 size={17} aria-hidden="true" />
          ) : (
            <Upload size={16} aria-hidden="true" />
          )}
        </span>
        <div class="ldz-copy">
          <div class="ldz-title truncate">
            {phase === 'over'
              ? '松开即导入 .mhtml'
              : phase === 'busy'
                ? `正在解析 ${fileName || '.mhtml'}…`
                : phase === 'done'
                  ? '导入完成'
                  : label}
          </div>
          <div class="ldz-hint truncate">
            {phase === 'over'
              ? '支持单个微信文章 .mhtml / .mht'
              : phase === 'busy'
                ? '提取正文与内嵌图片…'
                : phase === 'done'
                  ? fileName || '文章已离线入库'
                  : hint}
          </div>
        </div>
      </div>
    </>
  );
}

function estimateReadingMinutes(html: string): number {
  if (!html) return 1;
  const text = html.replace(/<[^>]+>/g, ' ').replace(/\s+/g, ' ').trim();
  if (!text) return 1;
  const cjk = (text.match(/[一-鿿぀-ヿ]/g) || []).length;
  const latinWords = text
    .replace(/[一-鿿぀-ヿ]/g, ' ')
    .split(/\s+/)
    .filter(Boolean).length;
  const mins = cjk / 320 + latinWords / 220;
  return Math.max(1, Math.round(mins));
}

export function ReadingTimeBar({
  scrollRef,
  title,
  publisher,
  html,
  onBack,
}: {
  scrollRef: RefObject<HTMLElement>;
  title?: string | null;
  publisher?: string | null;
  html: string;
  onBack?: () => void;
}) {
  const [visible, setVisible] = useState(false);
  const ringRef = useRef<SVGCircleElement>(null);
  const timeRef = useRef<HTMLSpanElement>(null);
  const pctRef = useRef<HTMLSpanElement>(null);

  const totalMins = useMemo(() => estimateReadingMinutes(html), [html]);
  const r = 9;
  const circ = 2 * Math.PI * r;

  useEffect(() => {
    const el = scrollRef?.current;
    if (!el) return;
    let rafId: number | null = null;

    const update = () => {
      rafId = null;
      const top = el.scrollTop;
      const max = Math.max(1, el.scrollHeight - el.clientHeight);
      const pct = Math.max(0, Math.min(1, top / max));
      const pctInt = Math.round(pct * 100);
      const remainMins = Math.max(0, Math.ceil(totalMins * (1 - pct)));
      const show = top > 96 && el.scrollHeight > el.clientHeight + 120;

      if (ringRef.current) {
        ringRef.current.style.strokeDashoffset = (circ * (1 - pct)).toFixed(2);
      }
      if (timeRef.current) {
        timeRef.current.textContent =
          pctInt >= 98 ? '已读完' : `余 ${Math.max(1, remainMins)} 分钟`;
      }
      if (pctRef.current) {
        pctRef.current.textContent = `${pctInt}%`;
      }
      setVisible((prev) => (prev === show ? prev : show));
    };

    const onScroll = () => {
      if (!rafId) rafId = requestAnimationFrame(update);
    };

    update();
    el.addEventListener('scroll', onScroll, { passive: true });
    return () => {
      el.removeEventListener('scroll', onScroll);
      if (rafId) cancelAnimationFrame(rafId);
    };
  }, [scrollRef, html, title, totalMins, circ]);

  return (
    <div class={`rtb-wrap ${visible ? 'visible' : ''}`} inert={!visible}>
      <div class="rtb-pill">
        {onBack && (
          <button
            type="button"
            class="rtb-back press"
            aria-label="返回文章列表"
            title="返回列表"
            tabIndex={visible ? 0 : -1}
            onClick={onBack}
          >
            <ArrowLeft size={14} aria-hidden="true" />
          </button>
        )}
        <svg class="rtb-ring" width="24" height="24" viewBox="0 0 24 24" aria-hidden="true">
          <circle class="rtb-ring-bg" cx="12" cy="12" r={r} />
          <circle
            ref={ringRef}
            class="rtb-ring-fg"
            cx="12"
            cy="12"
            r={r}
            stroke-dasharray={circ.toFixed(2)}
            stroke-dashoffset={circ.toFixed(2)}
          />
        </svg>

        <div class="rtb-meta">
          <span class="rtb-title truncate">{title || '阅读中'}</span>
          {publisher && <span class="rtb-pub truncate">{publisher}</span>}
        </div>

        <span class="rtb-sep" aria-hidden="true" />

        <span class="rtb-time mono">
          <Clock size={12} aria-hidden="true" />
          <span ref={timeRef}>{`余 ${totalMins} 分钟`}</span>
        </span>

        <span ref={pctRef} class="rtb-pct mono">
          0%
        </span>

        <button
          type="button"
          class="rtb-top press"
          aria-label="回到文章顶部"
          title="回到顶部"
          tabIndex={visible ? 0 : -1}
          onClick={(e) => {
            e.currentTarget.blur();
            scrollRef?.current?.scrollTo({ top: 0, behavior: 'smooth' });
          }}
        >
          <ArrowUp size={13} aria-hidden="true" />
        </button>
      </div>
    </div>
  );
}
