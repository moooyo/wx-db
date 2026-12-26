import { AlertCircle, Check } from 'lucide-preact';
import type { ToastItem } from '../lib/ui-types';

export interface ToastDeckProps {
  toasts: ToastItem[];
  onDismiss?: (id: number) => void;
  onHoverChange?: (hovered: boolean) => void;
}

/**
 * Centered bottom glass capsule toast (~2s auto-dismiss).
 */
export function ToastDeck({ toasts, onHoverChange }: ToastDeckProps) {
  if (!toasts.length) return null;
  const latest = toasts[toasts.length - 1];
  return (
    <div
      class="tdeck"
      role="status"
      aria-live="polite"
      onMouseEnter={() => onHoverChange?.(true)}
      onMouseLeave={() => onHoverChange?.(false)}
    >
      <div key={latest.id} class={`tdeck-item tone-${latest.tone || 'default'}`}>
        <span class="tdeck-ico" aria-hidden="true">
          {latest.tone === 'error' ? (
            <AlertCircle size={18} strokeWidth={1.6} />
          ) : (
            <Check size={18} strokeWidth={1.6} />
          )}
        </span>
        <span class="tdeck-msg">{latest.message}</span>
      </div>
    </div>
  );
}
