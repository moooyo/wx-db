import { useCallback, useEffect, useRef, useState } from 'react';

const LOW_MQ = '(max-height: 500px)';

export interface FitState {
  /** Container width <= 1180px: right side panel becomes an overlaid glass sheet, collapsed by default. */
  nar: boolean;
  /** Container width <= 760px or viewport height <= 500px: compact phone / landscape layout. */
  slim: boolean;
  /** Viewport height <= 500px: phone landscape compact height. */
  low: boolean;
}

function readFit(width: number): FitState {
  const low = typeof window !== 'undefined' && window.matchMedia(LOW_MQ).matches;
  return {
    nar: width <= 1180,
    slim: width <= 760 || low,
    low,
  };
}

/**
 * Observes a page `.wx` root element's width and viewport height breakpoints.
 * Computes synchronously from `window.innerWidth` on first render to avoid desktop flash on phones.
 */
export function useFit(onNarChange?: (nar: boolean) => void) {
  const [fit, setFit] = useState<FitState>(() =>
    readFit(typeof window !== 'undefined' ? window.innerWidth : 1440)
  );
  const elRef = useRef<HTMLDivElement | null>(null);
  const fitRef = useRef(fit);
  fitRef.current = fit;
  const onNarChangeRef = useRef(onNarChange);
  onNarChangeRef.current = onNarChange;

  const update = useCallback((width: number) => {
    if (!width) return;
    const next = readFit(width);
    const prev = fitRef.current;
    if (next.nar === prev.nar && next.slim === prev.slim && next.low === prev.low) return;
    if (next.nar !== prev.nar) {
      onNarChangeRef.current?.(next.nar);
    }
    setFit(next);
  }, []);

  const roRef = useRef<ResizeObserver | null>(null);

  const pageRef = useCallback(
    (el: HTMLDivElement | null) => {
      if (roRef.current) {
        roRef.current.disconnect();
        roRef.current = null;
      }
      elRef.current = el;
      if (!el || typeof ResizeObserver === 'undefined') return;
      const ro = new ResizeObserver(() => {
        if (el.offsetWidth) update(el.offsetWidth);
      });
      ro.observe(el);
      roRef.current = ro;
      if (el.offsetWidth) update(el.offsetWidth);
    },
    [update]
  );

  useEffect(() => {
    const mq = window.matchMedia(LOW_MQ);
    const onMq = () => {
      const w = elRef.current?.offsetWidth || window.innerWidth;
      update(w);
    };
    mq.addEventListener('change', onMq);
    return () => {
      mq.removeEventListener('change', onMq);
      roRef.current?.disconnect();
    };
  }, [update]);

  return { ...fit, pageRef };
}
