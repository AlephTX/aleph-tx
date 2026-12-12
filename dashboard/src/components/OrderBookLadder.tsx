import { useMemo, useState } from 'react'
import { bps, num, price, size } from '../format'
import type { DepthBook, DepthLevel, Market, Order } from '../types'
import { Badge, Card, Empty, type BadgeTone } from './ui'

export interface OrderBookLadderProps {
  depth: DepthBook[] | undefined
  markets?: Market[]
  orders?: Order[]
  sessionVenue?: string | null
  sessionSymbol?: string | null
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
    cumulative += lvl.size
    const own = restingOrdersForSide(eligibleOrders, side, lvl.price)
    return {
      level: idx + 1,
      price: lvl.price,
      size: lvl.size,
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

export function OrderBookLadder({
  depth,
  markets,
  orders,
  sessionVenue,
  sessionSymbol,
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

  const badge = activeBook ? stateBadge(activeBook) : null

  return (
    <Card
      title="SHM 五档深度阶梯 (Top-5 Order Book)"
      right={
        <div className="flex flex-wrap items-center gap-2">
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
              return (
                <div
                  key={`ask-${row.level}`}
                  role="listitem"
                  data-testid={`ask-level-${row.level}`}
                  className={`relative grid grid-cols-4 items-center overflow-hidden rounded px-2 py-1 text-xs ${
                    row.ownCount > 0 ? 'ring-1 ring-inset ring-accent/60 bg-accent/10' : ''
                  }`}
                >
                  <div
                    aria-hidden="true"
                    className="pointer-events-none absolute inset-y-0 right-0 bg-down/10"
                    style={{ width: `${barPct}%` }}
                  />
                  <span className="num relative text-muted">A{row.level}</span>
                  <span className="num relative text-right font-medium text-down">{price(row.price)}</span>
                  <span className="num relative text-right text-text">{size(row.size)}</span>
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
              中间价 <strong className="text-text">{price(activeBook.mid)}</strong>
            </span>
            <span className="text-muted">
              价差 <strong className="text-text">{bps(activeBook.spread_bps)}</strong>
            </span>
          </div>

          {/* Bids displayed top-to-bottom from Bid 1 down to Bid 5 */}
          <div className="space-y-0.5" role="list" aria-label="买盘五档">
            {bidRows.map((row) => {
              const barPct = Math.min(100, (row.cumulative / maxCum) * 100)
              return (
                <div
                  key={`bid-${row.level}`}
                  role="listitem"
                  data-testid={`bid-level-${row.level}`}
                  className={`relative grid grid-cols-4 items-center overflow-hidden rounded px-2 py-1 text-xs ${
                    row.ownCount > 0 ? 'ring-1 ring-inset ring-accent/60 bg-accent/10' : ''
                  }`}
                >
                  <div
                    aria-hidden="true"
                    className="pointer-events-none absolute inset-y-0 right-0 bg-up/10"
                    style={{ width: `${barPct}%` }}
                  />
                  <span className="num relative text-muted">B{row.level}</span>
                  <span className="num relative text-right font-medium text-up">{price(row.price)}</span>
                  <span className="num relative text-right text-text">{size(row.size)}</span>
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
        </div>
      )}
    </Card>
  )
}
