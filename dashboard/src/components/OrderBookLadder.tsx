import { useEffect, useMemo, useState } from 'react'
import { bps, DASH, num, price, size } from '../format'
import { isValidDepthItem, isValidMarketItem, type BookStreamMode } from '../hooks/useBookStream'
import { STATUS_POLL_MS } from '../queries'
import type { DepthBook, DepthLevel, Market, Order } from '../types'
import { Badge, Card, Empty, type BadgeTone } from './ui'

export interface OrderBookLadderProps {
  depth: DepthBook[] | undefined
  markets?: Market[]
  orders?: Order[]
  sessionVenue?: string | null
  sessionSymbol?: string | null
  streamMode?: BookStreamMode
}

export function BookStreamBadge({ mode, testId }: { mode: BookStreamMode; testId: string }) {
  return (
    <span
      data-testid={testId}
      className={`inline-flex items-center gap-1.5 rounded px-1.5 py-0.5 text-[11px] font-medium ring-1 ring-inset ${
        mode === 'sse'
          ? 'bg-emerald-500/15 text-emerald-400 ring-emerald-500/30'
          : 'bg-zinc-500/15 text-zinc-400 ring-zinc-500/30'
      }`}
    >
      {mode === 'sse' && (
        <span
          className="size-1.5 rounded-full bg-emerald-400 animate-pulse"
          aria-hidden="true"
        />
      )}
      {mode === 'sse' ? 'SSE 5Hz' : `REST ${STATUS_POLL_MS / 1000}s`}
    </span>
  )
}

interface LadderRow {
  level: number
  price: number
  size: number
  cumulative: number
  ownSize: number
  ownCount: number
}

function bookKey(book: Pick<DepthBook, 'venue' | 'symbol'>): string {
  return `${book.venue}:${book.symbol}`
}

function normToken(value: string | null | undefined): string | undefined {
  // Separators are part of a market identifier, e.g. a DEX namespace.
  return value?.trim().toLowerCase()
}

function priceMatches(a: number, b: number): boolean {
  if (!Number.isFinite(a) || !Number.isFinite(b)) return false
  // An absolute floor can match several adjacent ticks on low-priced instruments.
  const tol = Math.max(Math.abs(a), Math.abs(b)) * Number.EPSILON * 8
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
    if (o.price == null || o.size == null || !priceMatches(o.price, matchPrice)) continue
    if (!Number.isFinite(o.size) || !Number.isFinite(o.filled) || o.filled < 0) continue
    const remaining = o.size - o.filled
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
  if (!Array.isArray(levels)) return []
  let cumulative = 0
  return levels.slice(0, 5).map((lvl, idx) => {
    const lvlPrice = Number.isFinite(lvl?.price) && lvl.price > 0 ? lvl.price : Number.NaN
    const lvlSize = Number.isFinite(lvl?.size) && lvl.size > 0 ? lvl.size : Number.NaN
    if (Number.isFinite(lvlPrice) && Number.isFinite(lvlSize)) cumulative += lvlSize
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

function stateBadge(book: DepthBook, valid: boolean): { tone: BadgeTone; label: string } {
  if (!valid && (book.state === 'live' || book.state === 'stale')) {
    return { tone: 'bad', label: '无效深度' }
  }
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

interface Tick {
  value: number
  direction?: 'up' | 'down'
}

// Each mounted level owns its timers. A fresh tick in the same direction
// renews the highlight, while an unchanged snapshot leaves expiry untouched.
function useTickDirection(value: number, field: 'price' | 'size') {
  const [tick, setTick] = useState<Tick>({ value })
  const unchanged = field === 'price'
    ? priceMatches(tick.value, value)
    : Math.abs(tick.value - value) <= 1e-12
  if (!Object.is(value, tick.value) && !unchanged) {
    const direction = Number.isFinite(value) && Number.isFinite(tick.value)
      ? value > tick.value ? 'up' : 'down'
      : undefined
    setTick({ value, direction })
  }

  useEffect(() => {
    if (!tick.direction) return
    const timer = setTimeout(() => {
      setTick((current) => current === tick ? { value: tick.value } : current)
    }, field === 'price' ? 1000 : 400)
    return () => clearTimeout(timer)
  }, [field, tick])
  return tick.direction
}

interface LadderSideProps {
  side: 'ask' | 'bid'
  maxCum: number
  live: boolean
}

function LadderLevel({ side, row, maxCum, live }: LadderSideProps & { row: LadderRow }) {
  const isAsk = side === 'ask'
  const barPct = Math.min(100, (row.cumulative / maxCum) * 100)
  const pFlash = useTickDirection(live ? row.price : Number.NaN, 'price')
  const sizeDirection = useTickDirection(live ? row.size : Number.NaN, 'size')
  const sPulse = sizeDirection === 'up' ? 'inc' : sizeDirection === 'down' ? 'dec' : undefined
  const priceMotionClass = pFlash ? `ladder-price-${pFlash}` : ''
  const sizeMotionClass = sPulse ? `ladder-size-${sPulse}` : ''
  return (
    <div
      role="listitem"
      data-testid={`${side}-level-${row.level}`}
      className={`relative grid grid-cols-4 items-center overflow-hidden rounded px-2 py-1 text-xs ${
        row.ownCount > 0 ? 'ring-1 ring-inset ring-accent/60 bg-accent/10' : ''
      }`}
    >
      <div
        aria-hidden="true"
        className={`pointer-events-none absolute inset-y-0 right-0 transition-[width] duration-200 ${isAsk ? 'bg-down/10' : 'bg-up/10'}`}
        style={{ width: `${barPct}%` }}
      />
      <span className="num relative text-muted">{isAsk ? 'A' : 'B'}{row.level}</span>
      <span
        key={`price-${row.price}`}
        data-testid={`${side}-price-${row.level}`}
        data-price-flash={pFlash}
        className={`num relative px-1 text-right font-medium ${isAsk ? 'text-down' : 'text-up'} ${priceMotionClass}`}
      >
        {price(row.price)}
      </span>
      <span
        key={`size-${row.size}`}
        data-testid={`${side}-size-${row.level}`}
        data-size-pulse={sPulse}
        className={`num relative px-1 text-right text-text ${sizeMotionClass}`}
      >
        {size(row.size)}
      </span>
      <span className="num relative flex items-center justify-end gap-1.5 text-right text-muted">
        {row.ownCount > 0 && (
          <span
            data-testid={`own-order-${side}-${row.level}`}
            className="rounded bg-accent/20 px-1 py-0.2 text-[10px] font-semibold text-accent"
          >
            自有 {size(row.ownSize)}
          </span>
        )}
        <span>{size(row.cumulative)}</span>
      </span>
    </div>
  )
}

function LadderSide({ rows, ...props }: LadderSideProps & { rows: readonly LadderRow[] }) {
  const isAsk = props.side === 'ask'
  const displayRows = isAsk ? [...rows].reverse() : rows
  return (
    <div className="space-y-0.5" role="list" aria-label={isAsk ? '卖盘五档' : '买盘五档'}>
      {displayRows.map((row) => <LadderLevel key={row.level} row={row} {...props} />)}
    </div>
  )
}

export function OrderBookLadder({
  depth,
  markets,
  orders,
  sessionVenue,
  sessionSymbol,
  streamMode = 'rest',
}: OrderBookLadderProps) {
  const [selectedKey, setSelectedKey] = useState<string | null>(null)
  const books = depth ?? []
  const exchange = normToken(sessionVenue)
  const venue = exchange === 'lighter_robinhood' ? 'lighterrh' : exchange
  const symbol = normToken(sessionSymbol)
  const sessionBook = venue && symbol
    ? books.find((b) => normToken(b.venue) === venue && normToken(b.symbol) === symbol)
    : undefined
  const selected = selectedKey ? books.find((b) => bookKey(b) === selectedKey) : undefined
  const activeBook = selected ?? sessionBook ??
    books.find((b) => b.state === 'live' && isValidDepthItem(b)) ?? books[0]
  const activeKey = activeBook ? bookKey(activeBook) : null
  const valid = isValidDepthItem(activeBook)
  const live = valid && activeBook.state === 'live'
  const bboFallback = activeBook?.state === 'bbo_only'
    ? markets?.find((m) => m.venue === activeBook.venue && m.symbol === activeBook.symbol)
    : undefined
  const eligibleOrders = live && activeBook === sessionBook ? orders : undefined

  const askRows = useMemo(
    () => (activeBook ? buildRows(activeBook.asks, 'sell', eligibleOrders) : []),
    [activeBook, eligibleOrders],
  )
  const bidRows = useMemo(
    () => (activeBook ? buildRows(activeBook.bids, 'buy', eligibleOrders) : []),
    [activeBook, eligibleOrders],
  )
  const askVol = askRows.at(-1)?.cumulative ?? 0
  const bidVol = bidRows.at(-1)?.cumulative ?? 0
  const maxCum = Math.max(askVol, bidVol, 1e-12)
  const total = bidVol + askVol
  const matchedOwnCount = [...askRows, ...bidRows].reduce((sum, row) => sum + row.ownCount, 0)

  // Preserve historical rows for diagnosis, but derive signals only from a
  // complete, ordered and fresh two-sided book.
  const imbalance = live && Number.isFinite(total) && total > 0
    ? {
        ratio: (bidVol - askVol) / total,
        bidPct: (bidVol / total) * 100,
        askPct: (askVol / total) * 100,
      }
    : null
  const bestBid = bidRows[0]?.price
  const bestAsk = askRows[0]?.price
  let mid = null
  let spreadBps = null
  if (live && bestBid !== undefined && bestAsk !== undefined) {
    mid = bestBid + (bestAsk - bestBid) / 2
    spreadBps = ((bestAsk - bestBid) / mid) * 10_000
  }

  const badge = activeBook ? stateBadge(activeBook, valid) : null

  return (
    <Card
      title="SHM 五档深度阶梯 (Top-5 Order Book)"
      right={
        <div className="flex flex-wrap items-center gap-2">
          <BookStreamBadge mode={streamMode} testId="book-stream-mode" />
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
              className="num max-w-full rounded border border-line bg-bg px-2 py-0.5 text-xs text-text outline-none focus:border-accent"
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
          {bboFallback?.state === 'live' && isValidMarketItem(bboFallback) ? (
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
          ) : (
            <Badge tone="warn">{bboFallback?.state === 'stale' ? '最优报价过期' : '最优报价不可用'}</Badge>
          )}
        </div>
      ) : activeBook.state === 'unavailable' || activeBook.state === 'waiting' ? (
        <Empty>
          {activeBook.state === 'unavailable'
            ? `${activeBook.venue} ${activeBook.symbol} 五档深度 SHM 不可用（等待 Feeder 初始化）`
            : `${activeBook.venue} ${activeBook.symbol} 等待五档深度快照`}
        </Empty>
      ) : (
        <div key={activeKey} className="p-3" data-testid="depth-ladder-grid">
          <div className="mb-1.5 grid grid-cols-4 px-2 text-[11px] uppercase tracking-wider text-muted">
            <span>档位</span>
            <span className="text-right">价格</span>
            <span className="text-right">数量</span>
            <span className="text-right">累计 / 自有挂单</span>
          </div>

          <LadderSide side="ask" rows={askRows} maxCum={maxCum} live={live} />

          {/* Spread & Mid Divider */}
          <div className="num my-1.5 flex items-center justify-between rounded border border-line bg-panel-2/70 px-2.5 py-1 text-xs">
            <span className="text-muted">
              中间价 <strong className="text-text">{price(mid)}</strong>
            </span>
            <span
              data-testid="spread-bps-badge"
              className="inline-flex items-center gap-1 rounded bg-bg/80 px-1.5 py-0.5 text-[11px] font-medium text-text ring-1 ring-inset ring-line"
            >
              <span className="text-muted">价差</span>
              <strong>
                {spreadBps !== null ? `${num(spreadBps, 2)} bps` : DASH}
              </strong>
            </span>
          </div>

          <LadderSide side="bid" rows={bidRows} maxCum={maxCum} live={live} />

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
