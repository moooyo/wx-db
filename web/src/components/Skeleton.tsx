import type { CSSProperties } from 'react';

export type SkeletonKind =
  | 'rooms'
  | 'people'
  | 'talk'
  | 'feed'
  | 'items'
  | 'paper'
  | 'table'
  | 'hits'
  | 'land'
  | 'group'
  | 'more';

interface BarSpec {
  c: string;
  s: CSSProperties;
}

interface RowSpec {
  c: string;
  av: string | null;
  gc: string;
  l: BarSpec[];
  end: string | null;
}

const bar = (w: number | string, h = 11, extra = ''): BarSpec => ({
  c: extra ? `sk ${extra}` : 'sk',
  s: {
    width: typeof w === 'number' ? `${w}%` : w,
    height: `${h}px`,
  },
});

const row = (c: string, av: string | null, l: BarSpec[], end?: string): RowSpec => ({
  c,
  av: av ? `avatar sk ${av}` : null,
  gc: 'grow skl',
  l,
  end: end || null,
});

const rep = <T,>(n: number, fn: (i: number) => T): T[] => Array.from({ length: n }, (_, i) => fn(i));
const pick = <T,>(list: T[], i: number): T => list[i % list.length];

const BUILDERS: Record<Exclude<SkeletonKind, 'more'>, () => RowSpec[]> = {
  rooms: () =>
    rep(9, (i) =>
      row('room-row-main', 's44', [
        bar(pick([44, 32, 38, 56], i), 12),
        bar(pick([82, 66, 90, 74, 58], i), 10),
      ])
    ),
  people: () => rep(8, (i) => row('pr', 's36', [bar(pick([34, 46, 28, 40], i), 11)])),
  talk: () =>
    rep(7, (i) => {
      const me = i === 2 || i === 5;
      const tall = i === 3;
      const bars = (me ? [] : [bar('52px', 9)]).concat([
        bar(
          tall ? '280px' : pick(['250px', '320px', '190px', '0', '230px', '260px', '300px'], i),
          tall ? 170 : 41,
          'bubk'
        ),
      ]);
      return {
        ...row(`msg-row f${me ? ' outgoing' : ''}`, me ? null : 's36', bars),
        gc: 'msg-body skl',
      };
    }),
  feed: () =>
    rep(3, (i) =>
      row('mo', 's44', [
        bar('72px', 12),
        bar(pick([92, 70, 84], i), 11),
        bar(pick([58, 0, 40], i), 11),
        {
          c: 'sk pick2',
          s: {
            width: i === 1 ? '132px' : '300px',
            height: i === 1 ? '132px' : '200px',
            maxWidth: '100%',
          },
        },
      ])
    ),
  items: () =>
    rep(
      8,
      (i) =>
        row(
          'aitem',
          null,
          [bar(pick([92, 78, 86], i), 12), bar(pick([48, 60, 34], i), 12), bar('84px', 9)],
          'sk thk'
        )
    ),
  paper: () => [
    row('', null, [
      bar(82, 24),
      bar('150px', 11),
      { c: 'sk hero', s: {} },
      ...[96, 100, 91, 97, 64].map((w) => bar(w, 13)),
    ]),
  ],
  table: () =>
    rep(11, (i) => ({
      ...row('skr', null, [
        bar('64px', 11),
        bar(pick([44, 58, 36, 50], i), 11),
        bar('48px', 11),
        bar(pick(['72px', '58px', '84px'], i), 11, 'r'),
      ]),
      gc: 'skt',
    })),
  hits: () =>
    rep(7, (i) =>
      row('hit', 's44', [
        bar(pick([30, 24, 38], i), 11),
        bar(pick([88, 72, 94, 66], i), 12),
      ])
    ),
  land: () =>
    [4, 3, 4].map((n) =>
      row('', null, [bar('44px', 15), ...rep(n, (i) => bar(pick([54, 38, 62, 46], i), 12))])
    ),
  group: () =>
    rep(8, (i) => row('job', null, [bar(pick(['92px', '124px', '78px'], i), 12)], 'sk ske')),
};

const EXTRA_CLASS: Partial<Record<Exclude<SkeletonKind, 'more'>, string>> = {
  group: ' grp',
  paper: ' read',
  land: ' land',
};

/**
 * Delayed (150ms) layout-matching placeholders and infinite-scroll footer row.
 * Mirrors `design/Skeleton.dc.html` and `spec/08-states.md`.
 */
export function Skeleton({
  kind,
  fail,
}: {
  kind: SkeletonKind;
  fail?: (() => void) | null;
}) {
  if (kind === 'more') {
    return (
      <div className="sys morer" role="status">
        {fail ? (
          <>
            <span>没有加载出来</span>
            <button type="button" className="lnk" onClick={fail}>
              重试
            </button>
          </>
        ) : (
          <span className="spin" role="img" aria-label="正在加载" />
        )}
      </div>
    );
  }

  const rows = BUILDERS[kind]();
  const extra = EXTRA_CLASS[kind] || '';

  return (
    <div className={`skel${extra}`} role="status" aria-label="正在加载">
      {rows.map((r, ri) => (
        <div key={ri} className={r.c || undefined}>
          {r.av && <span className={r.av} />}
          <div className={r.gc}>
            {r.l.map((b, bi) => (
              <span key={bi} className={b.c} style={b.s} />
            ))}
          </div>
          {r.end && <span className={r.end} />}
        </div>
      ))}
    </div>
  );
}
