import { useState } from 'preact/hooks';
import { AlertCircle, CheckCircle2, Sparkles, X } from 'lucide-preact';
import type { ToastItem } from '../lib/ui-types';

export function ToastDeck({
  toasts = [],
  onDismiss,
  onHoverChange,
}: {
  toasts?: ToastItem[];
  onDismiss: (id: number) => void;
  onHoverChange?: (paused: boolean) => void;
}) {
  const [expanded, setExpanded] = useState(false);

  if (!toasts.length) return null;

  const ordered = [...toasts].reverse().slice(0, 4);

  return (
    <div
      class={`tdeck ${expanded ? 'expanded' : ''}`}
      role="region"
      aria-label="通知"
      aria-live="polite"
      onMouseEnter={() => {
        setExpanded(true);
        onHoverChange?.(true);
      }}
      onMouseLeave={() => {
        setExpanded(false);
        onHoverChange?.(false);
      }}
    >
      {ordered.map((t, idx) => {
        const tone = t.tone || 'default';
        const offsetY = expanded ? -(idx * 54) : -(idx * 10);
        const scale = expanded ? 1 : Math.max(0.86, 1 - idx * 0.055);
        const opacity = expanded ? 1 : Math.max(0.45, 1 - idx * 0.18);
        return (
          <div
            key={t.id}
            role="status"
            class={`tdeck-item tone-${tone}`}
            style={{
              zIndex: 20 - idx,
              opacity,
              transform: `translate3d(0, ${offsetY}px, 0) scale(${scale})`,
            }}
          >
            <span class="tdeck-ico" aria-hidden="true">
              {tone === 'error' ? (
                <AlertCircle size={15} />
              ) : tone === 'success' ? (
                <CheckCircle2 size={15} />
              ) : (
                <Sparkles size={14} />
              )}
            </span>
            <span class="tdeck-msg">{t.message}</span>
            {ordered.length > 1 && idx === 0 && !expanded && (
              <span class="tdeck-badge mono">{ordered.length}</span>
            )}
            <button
              type="button"
              class="tdeck-close"
              aria-label="关闭通知"
              onClick={() => onDismiss(t.id)}
            >
              <X size={13} aria-hidden="true" />
            </button>
          </div>
        );
      })}
    </div>
  );
}
