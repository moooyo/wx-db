// Glass controls used across the wx-db UI. Glass rendering, springs, and accessibility come from
// ./liquid-glass (Liquid Glass UI); this wrapper handles sizing and layout.
// Every control is wrapped in <Box> with class names (lg-button, lg-toolbar, ...) used by styles/app.css.
import { createContext, use, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore, type ComponentProps, type KeyboardEvent, type ReactNode, type Ref } from 'react'
import { Menu, MenuContent } from '@ui-sdk/react/menu'
import { Popover, PopoverContent, PopoverTrigger } from '@ui-sdk/react/popover'
import { SegmentedControl, SegmentedControlItem } from '@ui-sdk/react/segmented-control'
import { RangeSlider } from './liquid-glass/controls/RangeSlider'
import { Switch as GlassSwitch } from './liquid-glass/controls/Switch'
import { GlassActionButton } from './liquid-glass/glass-action-button'
import { GlassButton, type GlassButtonSize } from './liquid-glass/glass-button'
import { GlassButtonGroup, GlassButtonGroupItem } from './liquid-glass/glass-button-group'
import { GlassCard } from './liquid-glass/glass-card'
import { GlassCounter } from './liquid-glass/glass-counter'
import { GlassDialog, GlassDialogContent, GlassDialogTitle } from './liquid-glass/glass-dialog'
import { GlassInput } from './liquid-glass/glass-input'
import { GlassLayer } from './liquid-glass/glass-layer'
import { GlassLens } from './liquid-glass/glass-lens'
import { GlassMenu, GlassMenuContent, GlassMenuItem, GlassMenuTrigger } from './liquid-glass/glass-menu'
import { GlassPopover, GlassPopoverContent } from './liquid-glass/glass-popover'
import { surfaceCard } from './liquid-glass/glass-popup'
import { usePanelDark } from './liquid-glass/glass-surface'
import { GlassTabBar } from './liquid-glass/glass-tab-bar'
import { GlassToaster, toast } from './liquid-glass/glass-toast'
import { ICONS, SOLID } from './icons'

const cx = (...a: (string | false | null | undefined)[]) => a.filter(Boolean).join(' ')

const PageContext = createContext<HTMLElement | null>(null)
const DARK = '(prefers-color-scheme: dark)'
/** Follow system color scheme preference */
export const useTheme = () => useSyncExternalStore((cb) => { const m = matchMedia(DARK); m.addEventListener('change', cb); return () => m.removeEventListener('change', cb) }, () => (matchMedia(DARK).matches ? 'dark' : 'light'))
/** Page root `.wx`. Popups, menus, and toasts portal into the nearest Page to inherit its theme variables. */
export function Page({ className, children, ref, ...rest }: ComponentProps<'div'>) {
  const [el, setEl] = useState<HTMLElement | null>(null), theme = useTheme()
  const bind = (e: HTMLDivElement | null) => { setEl(e); if (typeof ref === 'function') ref(e); else if (ref) ref.current = e }
  return <div data-theme={theme} {...rest} ref={useStable(bind)} className={cx('wx', className)}><PageContext value={el}>{children}</PageContext></div>
}
export const usePage = () => use(PageContext)
/** Stable function identity delegating to latest callback, preventing React ref teardown/rebind on re-render. */
function useStable<A extends unknown[]>(fn: (...a: A) => void) { const now = useRef(fn); now.current = fn; return useState(() => (...a: A) => now.current(...a))[0] }

type Outer = { className?: string }
const Box = ({ of, fill, className, children }: { of: string; fill?: boolean; className?: string; children: ReactNode }) => <div className={cx('lg', `lg-${of}`, fill && 'lg-fill', className)}>{children}</div>
/** Keep last rendered popup content visible during exit transition. */
function useKept<T>(value: T, open: boolean): T { const kept = useRef(value); if (open) kept.current = value; return open ? value : kept.current }
export type Item = { v: string; n: string; k?: ReactNode; dim?: boolean; off?: boolean; icon?: string; dot?: string }
export type Act = { n: string; go: () => void; danger?: boolean }

export const Icon = ({ name }: { name: string }) =>
  SOLID[name] ? <svg viewBox="0 0 24 24" aria-hidden="true" fill="currentColor"><path d={SOLID[name]} /></svg>
    : <svg viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth={1.6} strokeLinecap="round" strokeLinejoin="round"><path d={ICONS[name]} /></svg>

const TRACK = { pointerLight: false }

/** Segmented control: floating glass bar by default, or flat inline track whose thumb turns into a lens when moving. */
export function Tabs({ items, value, onPick, label, inline = false, fill = false, small = false, className }: { items: Item[]; value: string; onPick: (v: string) => void; label: string; inline?: boolean; fill?: boolean; small?: boolean } & Outer) {
  return (
    <Box of="tabs" fill={fill} className={className}><SegmentedControl aria-label={label} value={value} onValueChange={(v) => v !== null && onPick(v as string)} data-glass-host=""
      className={cx('relative isolate items-center gap-0.5 rounded-full', small ? 'p-0.5' : 'p-1', fill ? 'flex w-full' : 'inline-flex', inline ? 'bg-black/[0.055] dark:bg-white/[0.09]' : 'lg-lift bg-white/70 backdrop-blur-md dark:bg-neutral-800/70')}>
      {!inline && <GlassLayer surface="hybrid" darkSurface="frosted" swell={false} optics={TRACK} />}
      <GlassLens value={value} surface={inline ? 'liquid' : 'hybrid'} />
      {items.map((o) => (
        <SegmentedControlItem key={o.v} value={o.v} disabled={o.off}
          className={cx('relative inline-flex cursor-pointer items-center justify-center gap-1.5 rounded-full whitespace-nowrap outline-none select-none focus-visible:ring-2 focus-visible:ring-[#3291FF] disabled:cursor-default data-[disabled]:cursor-default',
            small ? 'h-7 px-3 text-[13px]' : inline ? 'h-8 px-3.5 text-[13.5px]' : 'h-10 px-3.5 text-[14px]', fill && 'min-w-0 flex-1 !px-1', o.v === value ? 'font-semibold' : 'font-medium', (o.off || o.dim) && 'text-(--faint)')}>
          {o.v === value && <span aria-hidden data-glass-highlight="" className={cx('absolute inset-0 rounded-full [[data-glass-moving]_&]:opacity-0', inline ? 'bg-white shadow-[0_1px_3px_rgb(0_0_0/0.12)] dark:bg-neutral-600' : 'bg-black/[0.075] dark:bg-white/[0.14]')} />}
          <span className="relative z-20">{o.n}</span>
          {o.k != null && <span className="relative z-20 text-[12px] font-normal tabular-nums opacity-60">{o.k}</span>}
        </SegmentedControlItem>
      ))}
    </SegmentedControl></Box>
  )
}

/** Primary navigation: vertical glass rail on left, bottom tab bar on narrow phones, icon-only left rail in short landscape. */
const LOW = '(max-height: 500px)'
const NavIcon = ({ of: t }: { of: Item }) => <span className="relative flex"><Icon name={t.icon!} />{t.dot && <i aria-hidden className="absolute -top-0.5 -right-1 size-2 rounded-full bg-(--danger)" />}</span>
export function Nav({ items, value, onPick }: { items: Item[]; value: string; onPick: (v: string) => void }) {
  const page = usePage()
  const fit = () => (matchMedia(LOW).matches ? 'low' : (page?.offsetWidth || innerWidth) <= 760 ? 'bar' : '')
  const [form, setForm] = useState(fit)
  useEffect(() => {
    if (!page) return
    const ro = new ResizeObserver(() => page.offsetWidth && setForm(fit()))
    ro.observe(page)
    return () => ro.disconnect()
  }, [page])
  // Reposition toasts when bottom tab bar appears or hides
  useEffect(place, [form])
  const name = (t: Item) => (t.dot ? `${t.n}，${t.dot}` : t.n), low = form === 'low'
  if (form === 'bar') return <Box of="nav"><GlassTabBar aria-label="主导航" className="lg-lift !w-full rounded-full" value={value} onValueChange={onPick} items={items.map((t) => ({ value: t.v, label: t.n, icon: <NavIcon of={t} /> }))} /></Box>
  return (
    <Box of="nav"><div role="tablist" aria-label="主导航" aria-orientation="vertical" data-glass-host="" className={cx('lg-lift relative isolate flex flex-col rounded-[32px]', low ? 'w-14 p-1.5' : 'w-16 gap-0.5 p-1.5')}>
      <GlassLayer surface="hybrid" darkSurface="frosted" swell={false} optics={TRACK} />
      <GlassLens value={value} surface="hybrid" orientation="vertical" />
      {items.map((t, i) => (
        <button key={t.v} type="button" role="tab" aria-label={name(t)} title={low ? t.n : undefined} aria-selected={t.v === value} tabIndex={t.v === value ? 0 : -1} onClick={() => onPick(t.v)}
          onKeyDown={(e) => { const d = e.key === 'ArrowDown' ? 1 : e.key === 'ArrowUp' ? -1 : 0; if (d) { e.preventDefault(); onPick(items[(i + d + items.length) % items.length].v) } }}
          className={cx('relative flex cursor-pointer flex-col items-center justify-center gap-1 rounded-[26px] text-[11px] outline-none select-none focus-visible:ring-2 focus-visible:ring-[#3291FF] [&_svg]:size-[21px]', low ? 'h-11 w-11' : 'h-[54px] w-[52px]', t.v === value ? 'font-semibold text-(--jade-on)' : 'font-medium text-(--ink)')}>
          {t.v === value && <span aria-hidden data-glass-highlight="" className="absolute inset-0 rounded-[26px] bg-black/[0.075] dark:bg-white/[0.14] [[data-glass-moving]_&]:opacity-0" />}
          <span className="relative z-20 flex"><NavIcon of={t} /></span>
          {!low && <span className="relative z-20 leading-[1.2]">{t.n}</span>}
        </button>
      ))}
    </div></Box>
  )
}

/** Press event compatible with `at(e)` for positioning popups. */
export type Press = { currentTarget: EventTarget & Element }

/** Glass button: round when icon-only, optional subtitle line, tinted primary style when `main` is set. */
export function Button({ icon, after, text, sub, label, onPress, pressed, main = false, fill = false, size = 'lg', className }: { icon?: string; after?: string; text?: string; sub?: string; label?: string; onPress?: (e: Press) => void; pressed?: boolean; main?: boolean; fill?: boolean; size?: GlassButtonSize } & Outer) {
  const round = !text && { sm: '!w-8 !px-0', md: '!w-10 !px-0', lg: '!w-12 !px-0', xl: '!w-[72px] !h-[72px] !px-0 [&_svg]:!size-8' }[size]
  return (
    <Box of="button" fill={fill} className={className}><GlassButton size={size} aria-label={label ?? (text ? undefined : icon)} title={text ? undefined : label} aria-pressed={pressed} onClick={onPress} material={main ? 'tinted' : 'clear'} surface={main ? undefined : 'hybrid'}
      className={cx('lg-lift max-w-full', fill && 'w-full', round, main ? 'bg-[#007AFF] text-white dark:bg-[#0A84FF]' : 'font-medium', sub !== undefined && '!px-5', size === 'md' && text && '!px-4 !text-[14px]', pressed && '!text-(--jade-on)')}>
      {icon && <Icon name={icon} />}
      {text && <span className="min-w-0 text-left"><span className={cx('block truncate', sub !== undefined ? 'text-[15.5px] leading-[1.25] font-semibold' : 'font-[inherit]')}>{text}{sub !== undefined && after && <i className="ml-1 inline-block align-[-1px] opacity-50 [&_svg]:!size-3"><Icon name={after} /></i>}</span>{sub && <span className="block text-[12px] leading-[1.3] font-normal opacity-60">{sub}</span>}</span>}
      {after && sub === undefined && <Icon name={after} />}
    </GlassButton></Box>
  )
}

export type Tool = { icon?: string; text?: string; label: string; onPress?: (e: Press) => void; on?: boolean; pop?: boolean }
const TOOL = '!h-10 !min-w-10 !px-2.5 text-[14px] font-medium aria-pressed:bg-black/[0.075] aria-pressed:!text-(--jade-on) dark:aria-pressed:bg-white/[0.14]'

/** Toolbar item icon and label. Kept as its own component so scrolling date updates swap text directly without triggering GlassSwap fade-ins; `.lg-text` collapses on narrow widths. */
const Face = ({ of: t }: { of: Tool }) => <span className="inline-flex items-center gap-2 whitespace-nowrap tabular-nums">{t.icon && <Icon name={t.icon} />}{t.text && <span className="lg-text">{t.text}</span>}</span>

/** Grouped toolbar sharing a single glass surface. An item with `pop` morphs the entire bar into a popover showing `children`; `lead` renders custom leading content. */
export function Toolbar({ items, label, open = false, onOpen, width = 284, fill = false, lead, children, className }: { items: Tool[]; label: string; open?: boolean; onOpen?: (v: boolean) => void; width?: number; fill?: boolean; lead?: ReactNode; children?: ReactNode } & Outer) {
  const page = usePage(), kept = useKept(children, open)
  const [bar, setBar] = useState<HTMLElement | null>(null)
  const row = (
    <GlassButtonGroup size="lg" aria-label={label} className={cx('lg-lift', fill && 'w-full')}>
      {lead}
      {items.map((t) => t.pop
        ? <PopoverTrigger key={t.label} aria-label={t.label} render={<GlassButtonGroupItem className={cx(TOOL, fill && 'flex-1')} />}><Face of={t} /></PopoverTrigger>
        : <GlassButtonGroupItem key={t.label} aria-label={t.label} title={t.text ? undefined : t.label} aria-pressed={t.on} onClick={t.onPress} className={TOOL}><Face of={t} /></GlassButtonGroupItem>)}
    </GlassButtonGroup>
  )
  if (!items.some((t) => t.pop)) return <Box of="toolbar" fill={fill} className={className}>{row}</Box>
  return (
    <Box of="toolbar" fill={fill} className={className}><GlassPopover open={open} onOpenChange={(v: boolean) => onOpen?.(v)} container={page} from="top">
      <div ref={(el) => setBar(el?.firstElementChild as HTMLElement)} className={fill ? 'w-full' : 'inline-flex'}>{row}</div>
      <GlassPopoverContent over="edge" align="end" anchor={bar ?? undefined} aria-label={label} className="lg lg-panel !p-3" style={{ width: `min(${width}px, calc(100vw - 24px))` }}><div className="lg-scroll max-h-[calc(100dvh-60px)] overflow-y-auto overscroll-contain">{kept}</div></GlassPopoverContent>
    </GlassPopover></Box>
  )
}

/** Menu button whose glass surface grows into a dropdown menu on press. */
export function MenuButton({ icon, label, items, className }: { icon: string; label: string; items: Act[] } & Outer) {
  const page = usePage()
  return (
    <Box of="menubutton" className={className}><GlassMenu container={page}>
      <GlassMenuTrigger aria-label={label} title={label} className="lg-lift !w-12 !px-0 [&_svg]:!size-[18px]"><Icon name={icon} /></GlassMenuTrigger>
      <GlassMenuContent align="end" className="lg">{items.map((i) => <GlassMenuItem key={i.n} onSelect={i.go} destructive={i.danger}>{i.n}</GlassMenuItem>)}</GlassMenuContent>
    </GlassMenu></Box>
  )
}

/** Compact "more" button beside messages; passes its anchor rect to selected actions for follow-up popups. */
export function MoreButton({ label, items, className }: { label: string; items: { n: string; go: (at: At) => void }[] } & Outer) {
  const page = usePage()
  const [btn, setBtn] = useState<HTMLElement | null>(null)
  const at = () => { const r = btn!.getBoundingClientRect(); return { x: r.left, y: r.top, w: r.width, h: r.height } }
  return (
    <Box of="morebutton" className={className}><GlassMenu container={page}>
      <GlassMenuTrigger ref={setBtn} aria-label={label} title={label} className="lg-lift !h-8 !w-8 !px-0 !text-(--subtle) [&_svg]:!size-4 [&_svg]:!stroke-[2.6]"><Icon name="dots" /></GlassMenuTrigger>
      <GlassMenuContent align="start" className="lg">{items.map((i) => <GlassMenuItem key={i.n} onSelect={() => i.go(at())}>{i.n}</GlassMenuItem>)}</GlassMenuContent>
    </GlassMenu></Box>
  )
}

/** Animated rolling numeric counter used for ledger summary totals. */
export const Counter = ({ value, currency, unit }: { value: number; currency?: string; unit?: string }) => <span className="lg lg-counter"><GlassCounter value={value} locales="zh-CN" format={currency ? { style: 'currency', currency } : undefined} />{unit && ` ${unit}`}</span>

export type At = { x: number; y: number; w?: number; h?: number }
/** Extract bounding rect from a press event for Popup/ContextMenu anchoring. */
export const at = (e: Press): At => { const r = e.currentTarget.getBoundingClientRect(); return { x: r.left, y: r.top, w: r.width, h: r.height } }
const anchorAt = (a: At) => ({ getBoundingClientRect: () => new DOMRect(a.x, a.y, a.w ?? 0, a.h ?? 0) })
const FLOAT = 'lg lg-panel text-[15px] text-neutral-900 outline-none overflow-visible! origin-(--transform-origin) transition-[opacity,scale] duration-200 ease-[cubic-bezier(0.23,1,0.32,1)] data-[ending-style]:duration-100 data-[ending-style]:scale-[0.97] data-[ending-style]:opacity-0 data-[starting-style]:scale-[0.94] data-[starting-style]:opacity-0 data-[glass-tone=dark]:text-white data-[glass-tone=light]:text-neutral-900 motion-reduce:scale-100!'

/** Pointer-anchored context menu. */
export function ContextMenu({ at, items, onClose }: { at: At | null; items: Act[]; onClose: () => void }) {
  const page = usePage()
  const dark = usePanelDark()
  const [last, setLast] = useState({ at, items })
  if (at && last.at !== at) setLast({ at, items })
  return (
    <Menu open={!!at} onOpenChange={(v: boolean) => !v && onClose()} container={page}>
      <MenuContent data-glass-skip="" anchor={anchorAt(last.at ?? { x: 0, y: 0 })} side="bottom" align="start" sideOffset={4} render={<GlassCard {...surfaceCard(dark)} className={cx(FLOAT, 'min-w-44 rounded-3xl p-1.5')} />}>
        <div className="flex flex-col">{last.items.map((i) => <GlassMenuItem key={i.n} onSelect={i.go} destructive={i.danger}>{i.n}</GlassMenuItem>)}</div>
      </MenuContent>
    </Menu>
  )
}

/** Element-anchored glass popover for profiles, notes/tags, forwards, and filters. */
export function Popup({ at, label, width = 320, side = 'right', align = 'start', onClose, children }: { at: At | null; label: string; width?: number; side?: 'right' | 'bottom' | 'left' | 'top'; align?: 'start' | 'center' | 'end'; onClose: () => void; children?: ReactNode }) {
  const dark = usePanelDark()
  const [last, setLast] = useState(at)
  // Portrait phones open below; short landscape opens to the side
  const page = usePage(), kept = useKept(children, !!at)
  const from = matchMedia(LOW).matches ? 'right' : (page?.offsetWidth || innerWidth) <= 760 ? 'bottom' : side
  if (at && last !== at) setLast(at)
  return (
    <Popover open={!!at} onOpenChange={(v: boolean) => !v && onClose()} container={page}>
      <PopoverContent data-glass-skip="" aria-label={label} anchor={anchorAt(last ?? { x: 0, y: 0 })} side={from} align={align} sideOffset={10} collisionPadding={12} style={{ width, maxWidth: 'calc(100vw - 24px)' }} render={<GlassCard {...surfaceCard(dark)} className={cx(FLOAT, 'flex max-h-[min(560px,max(240px,var(--available-height)))] flex-col rounded-[26px]')} />}>
        <div className="lg-scroll min-h-0 overflow-y-auto overscroll-contain p-[18px]">{kept}</div>
      </PopoverContent>
    </Popover>
  )
}

/** Blocking modal dialog (e.g. `.mhtml` article import). */
export function Dialog({ open, title, onClose, children }: { open: boolean; title: string; onClose: () => void; children?: ReactNode }) {
  const page = usePage(), kept = useKept(children, open)
  return (
    <GlassDialog open={open} onOpenChange={(v: boolean) => !v && onClose()} container={page}>
      <GlassDialogContent className="lg lg-panel" tint={0.9}><GlassDialogTitle>{title}</GlassDialogTitle>{kept}</GlassDialogContent>
    </GlassDialog>
  )
}

/** Text field (default: search). When non-empty, the clear button splits off as a glass droplet; omit clear button with `fixed`. */
export function Field({ value, onChange, onClear, onKeyDown, placeholder, label, icon = 'search', type, autoComplete, autoFocus, fixed = false, focus, fill = true, inputClassName, children, className }: { value: string; onChange: (v: string) => void; onClear?: () => void; onKeyDown?: (e: KeyboardEvent<HTMLInputElement>) => void; placeholder?: string; label: string; icon?: string; type?: string; autoComplete?: string; autoFocus?: boolean; fixed?: boolean; focus?: Ref<HTMLInputElement>; fill?: boolean; inputClassName?: string; children?: ReactNode } & Outer) {
  return (
    <Box of="field" fill={fill} className={className}><GlassInput size="lg" type={type} autoComplete={autoComplete} autoFocus={autoFocus} clearable={!fixed} aria-label={label} clearLabel="清空" placeholder={placeholder} value={value} ref={focus} onKeyDown={onKeyDown}
      onValueChange={(v: string, d: { reason?: string }) => (d?.reason === 'clear-press' && onClear ? onClear() : onChange(v))}
      className="lg-lift !w-full text-[17px] [&>span]:!opacity-100" inputClassName={cx('!font-normal !text-[17px]', inputClassName)}
      start={<span className="flex items-center gap-2"><span className="flex opacity-70 [&_svg]:!size-5"><Icon name={icon} /></span>{children}</span>} /></Box>
  )
}

export const Switch = ({ on, onChange, label }: { on: boolean; onChange: (v: boolean) => void; label: string }) => <Box of="switch"><span role="group" aria-label={label} className="inline-flex"><GlassSwitch checked={on} onChange={onChange} label="" size="md" color="#007AFF" /></span></Box>
export const Slider = ({ value, max, step = 0.1, onChange, label }: { value: number; max: number; step?: number; onChange: (v: number) => void; label: string }) => <Box of="slider"><div role="group" aria-label={label}><RangeSlider value={value} min={0} max={max} step={step} onChange={onChange} label="" showValue={false} size="sm" color="#007AFF" lensScale={0.6} /></div></Box>

function Layer({ panel = false }: { panel?: boolean }) {
  const card = surfaceCard(usePanelDark())
  card.tint = 0.88
  card.optics.dark!.tint = 0.9
  return panel ? <GlassLayer {...card} swell={false} /> : <GlassLayer surface="hybrid" darkSurface="frosted" swell={false} optics={TRACK} />
}

/** Static glass surface for sender badges, counters, playback bars, photo overlays (`dark`), or overlaid side panels (`panel`). Renders as a plain div when `glass={false}`. */
export const Surface = ({ glass = true, panel = false, dark = false, className, children }: { glass?: boolean; panel?: boolean; dark?: boolean; className?: string; children?: ReactNode }) => (
  <div data-theme={dark ? 'dark' : undefined} data-glass-host={glass ? '' : undefined} className={cx('lg-surface', panel && 'lg-panel', glass && 'lg-lift', className)}>{children}{glass && <Layer panel={panel} />}</div>
)

const toasters = new Set<() => void>()
/** Bottom toast host centered over the active content flow; clears mobile tab bar and optional `lift`. */
export function Toaster({ lift = 0 }: { lift?: number }) {
  const page = usePage()
  const [up, setUp] = useState(0)
  useLayoutEffect(() => {
    if (!page) return
    const measure = () => {
      const box = page.getBoundingClientRect(), nav = page.querySelector('.lg-nav')?.getBoundingClientRect()
      // Center over the content area accounting for asymmetric rail padding
      const flow = page.querySelector('.over') ? undefined : ([...page.querySelectorAll('.flow, .blank')] as HTMLElement[]).find((e) => e.offsetWidth), r = flow?.getBoundingClientRect(), css = flow && getComputedStyle(flow)
      setUp(nav && nav.width > nav.height ? box.bottom - nav.top - 12 : 0)
      page.style.setProperty('--toast-x', `${r && css ? (r.left + r.right + parseFloat(css.paddingLeft) - parseFloat(css.paddingRight)) / 2 - box.left - box.width / 2 : 0}px`)
    }
    measure()
    toasters.add(measure)
    return () => void toasters.delete(measure)
  }, [page])
  return <Box of="toaster"><GlassToaster gather={false} side="bottom" align="center" offset={24 + Math.max(lift, up)} maxVisible={3} labels={{ less: '收起', clear: '全部关闭' }} aria-label="提示" pendingAnnouncement="正在处理" className="lg !w-60 [transform:translateX(var(--toast-x))]" container={page} /></Box>
}
/** Short success confirmation toast. */
export const say = (text: string) => { toasters.forEach((f) => f()); toast.success(text, { duration: 2200 }) }

/** Async submit button whose arrow droplet merges while pending and shows result inline. */
export const Action = ({ text, pending, done, onAct, onFail, resetKey, main = false, fill = false }: { text: string; pending: string; done: string; onAct: () => unknown; onFail?: (e: unknown) => void; resetKey?: string; main?: boolean; fill?: boolean }) => (
  <Box of="action" fill={fill}><GlassActionButton size={main ? 'lg' : 'md'} material={main ? 'tinted' : undefined} className={cx('lg-lift', fill && '!w-full', main && 'bg-[#007AFF] text-white dark:bg-[#0A84FF]')} onAction={onAct} onActionError={onFail} pendingLabel={pending} successLabel={done} resetKey={resetKey}>{text}</GlassActionButton></Box>
)

/** Error toast with optional retry action. */
export const fail = (text: string, retry?: () => void) => { toasters.forEach((f) => f()); toast.error(text, { duration: 5000, action: retry && { label: '重试', onAction: retry } }) }

/** Persistent server connectivity toast transitioning across lost -> busy -> ok. */
export const link = (now: 'lost' | 'busy' | 'ok', retry?: () => void) => {
  toasters.forEach((f) => f())
  const id = 'link', plain = { id, action: undefined, dismissible: true }
  if (now === 'lost') toast.error('连不上服务器', { id, duration: Infinity, action: { label: '重试', dismiss: false, onAction: () => retry?.() } })
  else if (now === 'busy') toast.loading('正在连接', plain)
  else toast.success('已恢复连接', { ...plain, duration: 2200 })
}

/** Re-center active toasts and re-sample their glass backdrop after route or room transitions. */
export const place = () => { toasters.forEach((f) => f()); setTimeout(() => document.querySelectorAll('[data-glass-toast]').forEach((e) => e.dispatchEvent(new Event('glass-measure'))), 160) }

/** Promise-backed task toast transitioning from loading to success or retryable error. */
export const task = (run: () => Promise<unknown>, loading: string, success: string) => {
  toasters.forEach((f) => f())
  toast.promise(run(), { loading, success, error: { title: '没有完成', action: { label: '重试', onAction: () => { task(run, loading, success) } } } })
}
