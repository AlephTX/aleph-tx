import { useEffect, useMemo, useRef, useState } from 'react'
import { bps, DASH, num, price, size } from '../format'
import type { DepthBook, DepthLevel, Market, Order } from '../types'
import { Badge, Card, Empty, type BadgeTone } from './ui'

export interface OrderBookLadderProps {
  depth: DepthBook[] | undefined
  markets?: Market[]
  orders?: Order[]
  sessionVenue?: string | null
  sessionSymbol?: string | null
  streamMode?: 'sse' | 'rest'
}

interface LadderRow {
  level: number
  price: number
  size: number
  cumulative: number
  ownSize: number
  ownCount: number
}

type PriceFlashDir = 'up' | 'down'
type SizePulseDir = 'inc' | 'dec'

interface FlashToken<D extends string> {
  dir: D
  seq: number
}

interface LevelEntry {
  price: number
  size: number
}

interface LadderMotionStore {
  bookKey: string | null
  levels: Record<string, LevelEntry>
  priceFlash: Record<string, FlashToken<PriceFlashDir>>
  sizePulse: Record<string, FlashToken<SizePulseDir>>
  seq: number
}

const PRICE_FLASH_MS = 1000
const SIZE_PULSE_MS = 400

const INITIAL_MOTION_STORE: LadderMotionStore = {
  bookKey: null,
  levels: {},
  priceFlash: {},
  sizePulse: {},
  seq: 0,
}

function buildLevelSnapshot(
  askRows: readonly LadderRow[],
  bidRows: readonly LadderRow[],
): Record<string, LevelEntry> {
  const levels: Record<string, LevelEntry> = {}
  for (const row of askRows) {
    levels[`ask-${row.level}`] = { price: row.price, size: row.size }
  }
  for (const row of bidRows) {
    levels[`bid-${row.level}`] = { price: row.price, size: row.size }
  }
  return levels
}

function snapshotsEqual(
  a: Record<string, LevelEntry>,
  b: Record<string, LevelEntry>,
): boolean {
  const aKeys = Object.keys(a)
  const bKeys = Object.keys(b)
  if (aKeys.length !== bKeys.length) return false
  for (const key of aKeys) {
    const ae = a[key]
    const be = b[key]
    if (!ae || !be) return false
    if (!Object.is(ae.price, be.price) && !priceMatches(ae.price, be.price)) return false
    const sameSize =
      Object.is(ae.size, be.size) ||
      (Number.isFinite(ae.size) &&
        Number.isFinite(be.size) &&
        Math.abs(ae.size - be.size) <= 1e-12)
    if (!sameSize) return false
  }
  return true
}

function bookKey(book: Pick<DepthBook, 'venue' | 'symbol'>): string {
  return `${book.venue}:${book.symbol}`
}

function normToken(value: string | null | undefined): string {
  return (value ?? '').trim().toLowerCase().replace(/[^a-z0-9]/g, '')
}

function priceMatches(a: number, b: number): boolean {
  if (!Number.isFinite(a) || !Number.isFinite(b)) return false
  const tol = Math.max(1e-8, Math.max(Math.abs(a), Math.abs(b)) * 1e-9)
  return Math.abs(a - b) <= tol
}

function restingOrdersForSide(
  orders: Order[] | undefined,
  side: 'buy' | 'sell',
  matchPrice: number,
): { size: number; count: number } {
  if (!orders || orders.length === 0) return { size: 0, count: 0 }
  let total = 0
  let count = 0
  for (const o of orders) {
    if (o.side !== side) continue
    if (o.status !== 'open' && o.status !== 'partial') continue
    if (!priceMatches(o.price, matchPrice)) continue
    const filled = Number.isFinite(o.filled) ? Math.max(0, o.filled) : 0
    const remaining = Number.isFinite(o.size) ? Math.max(0, o.size - filled) : 0
    if (remaining <= 0) continue
    total += remaining
    count += 1
  }
  return { size: total, count }
}

function buildRows(
  levels: DepthLevel[] | undefined,
  side: 'buy' | 'sell',
  eligibleOrders: Order[] | undefined,
): LadderRow[] {
  let cumulative = 0
  return (levels ?? []).slice(0, 5).map((lvl, idx) => {
    const lvlPrice = lvl && typeof lvl.price === 'number' ? lvl.price : Number.NaN
    const lvlSize = lvl && typeof lvl.size === 'number' ? lvl.size : Number.NaN
    const safeSize = Number.isFinite(lvlSize) && lvlSize > 0 ? lvlSize : 0
    cumulative += safeSize
    const own = restingOrdersForSide(eligibleOrders, side, lvlPrice)
    return {
      level: idx + 1,
      price: lvlPrice,
      size: lvlSize,
      cumulative,
      ownSize: own.size,
      ownCount: own.count,
    }
  })
}

function stateBadge(book: DepthBook): { tone: BadgeTone; label: string } {
  switch (book.state) {
    case 'live':
      return {
        tone: 'ok',
        label: `实时${book.age_ms != null ? ` ${num(book.age_ms / 1000, 1)}s` : ''}`,
      }
    case 'stale':
      return {
        tone: 'warn',
        label: `过期${book.age_ms != null ? ` ${num(book.age_ms / 1000, 1)}s` : ''}`,
      }
    case 'bbo_only':
      return { tone: 'info', label: 'BBO only (no depth feed)' }
    case 'waiting':
      return { tone: 'idle', label: '等待深度' }
    default:
      return { tone: 'idle', label: '深度不可用' }
  }
}

function formatImbalancePct(ratio: number): string {
  const pctVal = ratio * 100
  if (!Number.isFinite(pctVal)) return DASH
  if (Math.abs(pctVal) < 0.05) return '0.0%'
  return `${pctVal > 0 ? '+' : ''}${pctVal.toFixed(1)}%`
}

function useLadderMotion(
  activeKey: string | null,
  askRows: readonly LadderRow[],
  bidRows: readonly LadderRow[],
): {
  priceFlash: Record<string, FlashToken<PriceFlashDir>>
  sizePulse: Record<string, FlashToken<SizePulseDir>>
} {
  const currentLevels = useMemo(
    () => buildLevelSnapshot(askRows, bidRows),
    [askRows, bidRows],
  )
  const [store, setStore] = useState<LadderMotionStore>(() => ({
    ...INITIAL_MOTION_STORE,
    bookKey: activeKey,
    levels: currentLevels,
  }))
  const priceTimersRef = useRef<Map<string, { seq: number; timer: ReturnType<typeof setTimeout> }>>(
    new Map(),
  )
  const sizeTimersRef = useRef<Map<string, { seq: number; timer: ReturnType<typeof setTimeout> }>>(
    new Map(),
  )

  if (store.bookKey !== activeKey) {
    setStore({
      bookKey: activeKey,
      levels: currentLevels,
      priceFlash: {},
      sizePulse: {},
      seq: store.seq + 1,
    })
  } else if (activeKey !== null && !snapshotsEqual(store.levels, currentLevels)) {
    const nextSeq = store.seq + 1
    const addedPriceFlash: Record<string, FlashToken<PriceFlashDir>> = {}
    const addedSizePulse: Record<string, FlashToken<SizePulseDir>> = {}
    let hasPriceDiff = false
    let hasSizeDiff = false

    for (const [key, cur] of Object.entries(currentLevels)) {
      const prev = store.levels[key]
      if (!prev) continue
      if (
        Number.isFinite(cur.price) &&
        Number.isFinite(prev.price) &&
        !priceMatches(cur.price, prev.price)
      ) {
        addedPriceFlash[key] = { dir: cur.price > prev.price ? 'up' : 'down', seq: nextSeq }
        hasPriceDiff = true
      }
      if (
        Number.isFinite(cur.size) &&
        Number.isFinite(prev.size) &&
        Math.abs(cur.size - prev.size) > 1e-12
      ) {
        addedSizePulse[key] = { dir: cur.size > prev.size ? 'inc' : 'dec', seq: nextSeq }
        hasSizeDiff = true
      }
    }

    setStore({
      bookKey: activeKey,
      levels: currentLevels,
      priceFlash: hasPriceDiff ? { ...store.priceFlash, ...addedPriceFlash } : store.priceFlash,
      sizePulse: hasSizeDiff ? { ...store.sizePulse, ...addedSizePulse } : store.sizePulse,
      seq: nextSeq,
    })
  }

  useEffect(() => {
    const pTimers = priceTimersRef.current
    for (const [key, entry] of pTimers) {
      const current = store.priceFlash[key]
      if (!current || current.seq !== entry.seq) {
        clearTimeout(entry.timer)
        pTimers.delete(key)
      }
    }
    for (const [key, token] of Object.entries(store.priceFlash)) {
      if (pTimers.has(key)) continue
      const timer = setTimeout(() => {
        pTimers.delete(key)
        setStore((prev) => {
          if (prev.priceFlash[key]?.seq !== token.seq) return prev
          const updated = { ...prev.priceFlash }
          delete updated[key]
          return { ...prev, priceFlash: updated }
        })
      }, PRICE_FLASH_MS)
      pTimers.set(key, { seq: token.seq, timer })
    }

    const sTimers = sizeTimersRef.current
    for (const [key, entry] of sTimers) {
      const current = store.sizePulse[key]
      if (!current || current.seq !== entry.seq) {
        clearTimeout(entry.timer)
        sTimers.delete(key)
      }
    }
    for (const [key, token] of Object.entries(store.sizePulse)) {
      if (sTimers.has(key)) continue
      const timer = setTimeout(() => {
        sTimers.delete(key)
        setStore((prev) => {
          if (prev.sizePulse[key]?.seq !== token.seq) return prev
          const updated = { ...prev.sizePulse }
          delete updated[key]
          return { ...prev, sizePulse: updated }
        })
      }, SIZE_PULSE_MS)
      sTimers.set(key, { seq: token.seq, timer })
    }
  }, [store.priceFlash, store.sizePulse])

  useEffect(() => {
    const pTimers = priceTimersRef.current
    const sTimers = sizeTimersRef.current
    return () => {
      for (const entry of pTimers.values()) clearTimeout(entry.timer)
      pTimers.clear()
      for (const entry of sTimers.values()) clearTimeout(entry.timer)
      sTimers.clear()
    }
  }, [])

  return { priceFlash: store.priceFlash, sizePulse: store.sizePulse }
}

export function OrderBookLadder({
  depth,
  markets,
  orders,
  sessionVenue,
  sessionSymbol,
  streamMode = 'rest',
}: OrderBookLadderProps) {
  const books = useMemo(() => depth ?? [], [depth])
  const [selectedKey, setSelectedKey] = useState<string | null>(null)

  const defaultKey = useMemo(() => {
    if (books.length === 0) return null
    if (sessionVenue && sessionSymbol) {
      const sv = normToken(sessionVenue)
      const ss = normToken(sessionSymbol)
      const matched = books.find((b) => normToken(b.venue) === sv && normToken(b.symbol) === ss)
      if (matched) return bookKey(matched)
    }
    const firstLive = books.find((b) => b.state === 'live')
    return bookKey(firstLive ?? books[0]!)
  }, [books, sessionVenue, sessionSymbol])

  const activeKey =
    selectedKey && books.some((b) => bookKey(b) === selectedKey) ? selectedKey : defaultKey
  const activeBook = useMemo(
    () => books.find((b) => bookKey(b) === activeKey) ?? null,
    [books, activeKey],
  )

  const bboFallback = useMemo(() => {
    if (!activeBook || !markets) return null
    return markets.find((m) => m.venue === activeBook.venue && m.symbol === activeBook.symbol) ?? null
  }, [activeBook, markets])

  const eligibleOrders = useMemo(() => {
    if (!activeBook || !orders || orders.length === 0) return []
    const normSessionVenue = normToken(sessionVenue)
    const normSessionSymbol = normToken(sessionSymbol)
    if (!normSessionVenue || !normSessionSymbol) return []
    const venueMatch = normToken(activeBook.venue) === normSessionVenue
    const symbolMatch = normToken(activeBook.symbol) === normSessionSymbol
    if (!venueMatch || !symbolMatch) return []
    return orders.filter((o) => o.status === 'open' || o.status === 'partial')
  }, [activeBook, orders, sessionVenue, sessionSymbol])

  const askRows = useMemo(
    () => (activeBook ? buildRows(activeBook.asks, 'sell', eligibleOrders) : []),
    [activeBook, eligibleOrders],
  )
  const bidRows = useMemo(
    () => (activeBook ? buildRows(activeBook.bids, 'buy', eligibleOrders) : []),
    [activeBook, eligibleOrders],
  )
  const maxCum = useMemo(() => {
    const maxAsk = askRows.length > 0 ? askRows[askRows.length - 1]!.cumulative : 0
    const maxBid = bidRows.length > 0 ? bidRows[bidRows.length - 1]!.cumulative : 0
    return Math.max(maxAsk, maxBid, 1e-12)
  }, [askRows, bidRows])

  const matchedOwnCount = useMemo(
    () => [...askRows, ...bidRows].reduce((acc, r) => acc + r.ownCount, 0),
    [askRows, bidRows],
  )

  const imbalance = useMemo(() => {
    let bidVol = 0
    for (const r of bidRows) {
      if (Number.isFinite(r.size) && r.size > 0) bidVol += r.size
    }
    let askVol = 0
    for (const r of askRows) {
      if (Number.isFinite(r.size) && r.size > 0) askVol += r.size
    }
    const total = bidVol + askVol
    if (!Number.isFinite(bidVol) || !Number.isFinite(askVol) || !Number.isFinite(total) || total <= 0) {
      return null
    }
    const ratio = (bidVol - askVol) / total
    if (!Number.isFinite(ratio)) return null
    return {
      bidVol,
      askVol,
      ratio,
      bidPct: (bidVol / total) * 100,
      askPct: (askVol / total) * 100,
    }
  }, [bidRows, askRows])

  const spreadInfo = useMemo(() => {
    const bestBid = bidRows[0]?.price
    const bestAsk = askRows[0]?.price
    if (bestBid !== undefined && bestAsk !== undefined) {
      if (
        !Number.isFinite(bestBid) ||
        !Number.isFinite(bestAsk) ||
        bestBid <= 0 ||
        bestAsk <= 0 ||
        bestAsk < bestBid
      ) {
        return { mid: activeBook?.mid ?? null, spreadBps: null }
      }
      const mid = (bestBid + bestAsk) / 2
      if (!Number.isFinite(mid) || mid <= 0) {
        return { mid: activeBook?.mid ?? null, spreadBps: null }
      }
      const spreadBps = ((bestAsk - bestBid) / mid) * 10_000
      return {
        mid,
        spreadBps: Number.isFinite(spreadBps) ? spreadBps : null,
      }
    }
    const fallbackSpread =
      activeBook?.spread_bps != null &&
      Number.isFinite(activeBook.spread_bps) &&
      activeBook.spread_bps >= 0
        ? activeBook.spread_bps
        : null
    return { mid: activeBook?.mid ?? null, spreadBps: fallbackSpread }
  }, [bidRows, askRows, activeBook])

  const motion = useLadderMotion(activeKey, askRows, bidRows)
  const badge = activeBook ? stateBadge(activeBook) : null

  return (
    <Card
      title="SHM 五档深度阶梯 (Top-5 Order Book)"
      right={
        <div className="flex flex-wrap items-center gap-2">
          <span
            data-testid="book-stream-mode"
            className={`inline-flex items-center gap-1.5 rounded px-1.5 py-0.5 text-[11px] font-medium ring-1 ring-inset ${
              streamMode === 'sse'
                ? 'bg-emerald-500/15 text-emerald-400 ring-emerald-500/30'
                : 'bg-zinc-500/15 text-zinc-400 ring-zinc-500/30'
            }`}
          >
            {streamMode === 'sse' && (
              <span
                className="size-1.5 rounded-full bg-emerald-400 animate-pulse"
                aria-hidden="true"
              />
            )}
            {streamMode === 'sse' ? 'SSE 5Hz' : 'REST 2s'}
          </span>
          {matchedOwnCount > 0 && (
            <span data-testid="own-order-overlay-count">
              <Badge tone="info">自有挂单命中 {matchedOwnCount} 笔</Badge>
            </span>
          )}
          {badge && <Badge tone={badge.tone}>{badge.label}</Badge>}
          {books.length > 0 && (
            <select
              aria-label="选择五档深度市场"
              value={activeKey ?? ''}
              onChange={(e) => setSelectedKey(e.target.value)}
              className="num rounded border border-line bg-bg px-2 py-0.5 text-xs text-text outline-none focus:border-accent"
            >
              {books.map((b) => {
                const k = bookKey(b)
                return (
                  <option key={k} value={k}>
                    {b.venue} {b.symbol}
                    {b.state === 'bbo_only' ? ' (BBO only)' : ''}
                  </option>
                )
              })}
            </select>
          )}
        </div>
      }
    >
      {!activeBook ? (
        <Empty>暂无 SHM 深度数据</Empty>
      ) : activeBook.state === 'bbo_only' ? (
        <div className="space-y-2 px-4 py-5 text-center" data-testid="depth-bbo-only">
          <div className="text-sm font-medium text-text">
            {activeBook.venue} {activeBook.symbol} · BBO only (no depth feed)
          </div>
          <p className="text-xs text-muted">
            该交易所仅订阅最优买卖一档 (BBO) 参考行情，不发布五档深度共享内存流。
          </p>
          {bboFallback && (bboFallback.bid != null || bboFallback.ask != null) && (
            <div className="num inline-flex flex-wrap items-center justify-center gap-4 rounded border border-line bg-bg/70 px-3 py-1.5 text-xs">
              <span>
                买一 <span className="text-up">{price(bboFallback.bid)}</span>
              </span>
              <span>
                卖一 <span className="text-down">{price(bboFallback.ask)}</span>
              </span>
              <span>
                价差 <span className="text-muted">{bps(bboFallback.spread_bps)}</span>
              </span>
            </div>
          )}
        </div>
      ) : activeBook.state === 'unavailable' || activeBook.state === 'waiting' ? (
        <Empty>
          {activeBook.state === 'unavailable'
            ? `${activeBook.venue} ${activeBook.symbol} 五档深度 SHM 不可用（等待 Feeder 初始化）`
            : `${activeBook.venue} ${activeBook.symbol} 等待五档深度快照`}
        </Empty>
      ) : (
        <div className="p-3" data-testid="depth-ladder-grid">
          <div className="mb-1.5 grid grid-cols-4 px-2 text-[11px] uppercase tracking-wider text-muted">
            <span>档位</span>
            <span className="text-right">价格</span>
            <span className="text-right">数量</span>
            <span className="text-right">累计 / 自有挂单</span>
          </div>

          {/* Asks displayed top-to-bottom from Ask 5 down to Ask 1 */}
          <div className="space-y-0.5" role="list" aria-label="卖盘五档">
            {[...askRows].reverse().map((row) => {
              const barPct = Math.min(100, (row.cumulative / maxCum) * 100)
              const slotKey = `ask-${row.level}`
              const pFlash = motion.priceFlash[slotKey]?.dir
              const sPulse = motion.sizePulse[slotKey]?.dir
              const priceMotionClass =
                pFlash === 'up'
                  ? 'ladder-price-up'
                  : pFlash === 'down'
                    ? 'ladder-price-down'
                    : ''
              const sizeMotionClass =
                sPulse === 'inc'
                  ? 'ladder-size-inc'
                  : sPulse === 'dec'
                    ? 'ladder-size-dec'
                    : ''
              return (
                <div
                  key={slotKey}
                  role="listitem"
                  data-testid={`ask-level-${row.level}`}
                  className={`relative grid grid-cols-4 items-center overflow-hidden rounded px-2 py-1 text-xs ${
                    row.ownCount > 0 ? 'ring-1 ring-inset ring-accent/60 bg-accent/10' : ''
                  }`}
                >
                  <div
                    aria-hidden="true"
                    className="pointer-events-none absolute inset-y-0 right-0 bg-down/10 transition-[width] duration-200"
                    style={{ width: `${barPct}%` }}
                  />
                  <span className="num relative text-muted">A{row.level}</span>
                  <span
                    data-testid={`ask-price-${row.level}`}
                    data-price-flash={pFlash}
                    className={`num relative px-1 text-right font-medium text-down ${priceMotionClass}`}
                  >
                    {price(row.price)}
                  </span>
                  <span
                    data-testid={`ask-size-${row.level}`}
                    data-size-pulse={sPulse}
                    className={`num relative px-1 text-right text-text ${sizeMotionClass}`}
                  >
                    {size(row.size)}
                  </span>
                  <span className="num relative flex items-center justify-end gap-1.5 text-right text-muted">
                    {row.ownCount > 0 && (
                      <span
                        data-testid={`own-order-ask-${row.level}`}
                        className="rounded bg-accent/20 px-1 py-0.2 text-[10px] font-semibold text-accent"
                      >
                        自有 {size(row.ownSize)}
                      </span>
                    )}
                    <span>{size(row.cumulative)}</span>
                  </span>
                </div>
              )
            })}
          </div>

          {/* Spread & Mid Divider */}
          <div className="num my-1.5 flex items-center justify-between rounded border border-line bg-panel-2/70 px-2.5 py-1 text-xs">
            <span className="text-muted">
              中间价 <strong className="text-text">{price(spreadInfo.mid)}</strong>
            </span>
            <span
              data-testid="spread-bps-badge"
              className="inline-flex items-center gap-1 rounded bg-bg/80 px-1.5 py-0.5 text-[11px] font-medium text-text ring-1 ring-inset ring-line"
            >
              <span className="text-muted">价差</span>
              <strong>
                {spreadInfo.spreadBps !== null ? `${num(spreadInfo.spreadBps, 2)} bps` : DASH}
              </strong>
            </span>
          </div>

          {/* Bids displayed top-to-bottom from Bid 1 down to Bid 5 */}
          <div className="space-y-0.5" role="list" aria-label="买盘五档">
            {bidRows.map((row) => {
              const barPct = Math.min(100, (row.cumulative / maxCum) * 100)
              const slotKey = `bid-${row.level}`
              const pFlash = motion.priceFlash[slotKey]?.dir
              const sPulse = motion.sizePulse[slotKey]?.dir
              const priceMotionClass =
                pFlash === 'up'
                  ? 'ladder-price-up'
                  : pFlash === 'down'
                    ? 'ladder-price-down'
                    : ''
              const sizeMotionClass =
                sPulse === 'inc'
                  ? 'ladder-size-inc'
                  : sPulse === 'dec'
                    ? 'ladder-size-dec'
                    : ''
              return (
                <div
                  key={slotKey}
                  role="listitem"
                  data-testid={`bid-level-${row.level}`}
                  className={`relative grid grid-cols-4 items-center overflow-hidden rounded px-2 py-1 text-xs ${
                    row.ownCount > 0 ? 'ring-1 ring-inset ring-accent/60 bg-accent/10' : ''
                  }`}
                >
                  <div
                    aria-hidden="true"
                    className="pointer-events-none absolute inset-y-0 right-0 bg-up/10 transition-[width] duration-200"
                    style={{ width: `${barPct}%` }}
                  />
                  <span className="num relative text-muted">B{row.level}</span>
                  <span
                    data-testid={`bid-price-${row.level}`}
                    data-price-flash={pFlash}
                    className={`num relative px-1 text-right font-medium text-up ${priceMotionClass}`}
                  >
                    {price(row.price)}
                  </span>
                  <span
                    data-testid={`bid-size-${row.level}`}
                    data-size-pulse={sPulse}
                    className={`num relative px-1 text-right text-text ${sizeMotionClass}`}
                  >
                    {size(row.size)}
                  </span>
                  <span className="num relative flex items-center justify-end gap-1.5 text-right text-muted">
                    {row.ownCount > 0 && (
                      <span
                        data-testid={`own-order-bid-${row.level}`}
                        className="rounded bg-accent/20 px-1 py-0.2 text-[10px] font-semibold text-accent"
                      >
                        自有 {size(row.ownSize)}
                      </span>
                    )}
                    <span>{size(row.cumulative)}</span>
                  </span>
                </div>
              )
            })}
          </div>

          {/* Top-5 Depth Imbalance Bar */}
          <div
            data-testid="depth-imbalance"
            className="mt-2.5 space-y-1 border-t border-line/70 pt-2 text-[11px]"
          >
            <div className="flex items-center justify-between">
              <span className="text-muted">Top-5 深度失衡 (Imbalance)</span>
              <span
                data-testid="depth-imbalance-value"
                className={`num font-medium ${
                  imbalance === null
                    ? 'text-muted'
                    : imbalance.ratio > 0.0005
                      ? 'text-emerald-400'
                      : imbalance.ratio < -0.0005
                        ? 'text-rose-400'
                        : 'text-text'
                }`}
              >
                {imbalance === null ? DASH : formatImbalancePct(imbalance.ratio)}
              </span>
            </div>
            <div
              className="flex h-1.5 w-full overflow-hidden rounded-full bg-bg ring-1 ring-inset ring-line/60"
              aria-hidden="true"
            >
              {imbalance !== null && (
                <>
                  <div
                    className="h-full bg-emerald-500/75 transition-[width] duration-200"
                    style={{ width: `${imbalance.bidPct.toFixed(1)}%` }}
                  />
                  <div
                    className="h-full bg-rose-500/75 transition-[width] duration-200"
                    style={{ width: `${imbalance.askPct.toFixed(1)}%` }}
                  />
                </>
              )}
            </div>
          </div>
        </div>
      )}
    </Card>
  )
}
