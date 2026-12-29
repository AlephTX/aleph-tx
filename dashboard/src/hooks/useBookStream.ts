import { useMemo, useSyncExternalStore } from 'react'
import type { BookStreamFrame, DepthBook, DepthLevel, Market, StatusResp } from '../types'

export type BookStreamMode = 'sse' | 'rest'

export interface BookStreamState {
  mode: BookStreamMode
  markets: Market[] | undefined
  depth: DepthBook[] | undefined
  seq: number
  lastTsMs: number | null
}

const BOOK_STREAM_URL = '/api/stream/book'
const RECONNECT_BASE_DELAY_MS = 2_000
const RECONNECT_MAX_DELAY_MS = 30_000
// Mirrors deploy/oasis/alerts.py. Live age is inclusive at the cutoff.
const QUOTE_STALE_MS = 15_000

const REST_STATE: BookStreamState = {
  mode: 'rest',
  markets: undefined,
  depth: undefined,
  seq: 0,
  lastTsMs: null,
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function positive(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value) && value > 0
}

function hasIdentity(value: unknown): value is Record<string, unknown> {
  return (
    isRecord(value) &&
    typeof value.venue === 'string' &&
    value.venue.trim() !== '' &&
    typeof value.symbol === 'string' &&
    value.symbol.trim() !== '' &&
    (value.optional === undefined || typeof value.optional === 'boolean')
  )
}

function hasNoQuote(value: Record<string, unknown>): boolean {
  return value.age_ms === undefined && value.mid === undefined && value.spread_bps === undefined
}

function hasQuote(value: Record<string, unknown>): boolean {
  const { state, age_ms, mid, spread_bps } = value
  return (
    typeof age_ms === 'number' &&
    Number.isSafeInteger(age_ms) &&
    age_ms >= 0 &&
    state === (age_ms <= QUOTE_STALE_MS ? 'live' : 'stale') &&
    (mid === undefined || positive(mid)) &&
    (spread_bps === undefined || spread_bps === 0 || positive(spread_bps))
  )
}

export function isValidMarketItem(value: unknown): value is Market {
  if (!hasIdentity(value)) return false
  const { state, bid, ask, mid } = value
  if (state === 'waiting' || state === 'unavailable') {
    return hasNoQuote(value) && bid === undefined && ask === undefined
  }
  return (
    hasQuote(value) &&
    positive(bid) &&
    positive(ask) &&
    bid < ask &&
    (mid === undefined || (positive(mid) && bid <= mid && mid <= ask))
  )
}

function isValidSide(
  levels: unknown[],
  side: 'bid' | 'ask',
): levels is [DepthLevel, ...DepthLevel[]] {
  if (levels.length === 0 || levels.length > 5) return false
  let prev = side === 'bid' ? Infinity : 0
  for (const level of levels) {
    if (!isRecord(level) || !positive(level.price) || !positive(level.size)) return false
    if (side === 'bid' ? level.price >= prev : level.price <= prev) return false
    prev = level.price
  }
  return true
}

export function isValidDepthItem(value: unknown): value is DepthBook {
  if (!hasIdentity(value)) return false
  const { state, bids, asks } = value
  if (!Array.isArray(bids) || !Array.isArray(asks)) return false
  if (state === 'waiting' || state === 'unavailable' || state === 'bbo_only') {
    return hasNoQuote(value) && bids.length === 0 && asks.length === 0
  }
  return (
    hasQuote(value) &&
    isValidSide(bids, 'bid') &&
    isValidSide(asks, 'ask') &&
    bids[0].price < asks[0].price
  )
}

export function parseBookStreamFrame(raw: string): BookStreamFrame | null {
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!isRecord(parsed)) return null
    const { seq, ts_ms, markets, depth } = parsed
    if (!positive(seq) || !Number.isSafeInteger(seq)) return null
    if (!positive(ts_ms) || !Number.isSafeInteger(ts_ms)) return null
    if (!Array.isArray(markets) || !markets.every(isValidMarketItem)) return null
    if (!Array.isArray(depth) || !depth.every(isValidDepthItem)) return null
    return { ts_ms, seq, markets, depth }
  } catch {
    return null
  }
}

type ReceivedBook = BookStreamFrame & {
  receivedAtMs: number
  lastHeartbeatAtMs: number
}

interface BookStreamStore {
  subscribe: (onStoreChange: () => void) => () => void
  getSnapshot: () => ReceivedBook | null
}

function createBookStreamStore(enabled: boolean): BookStreamStore {
  if (!enabled || typeof EventSource === 'undefined') {
    return {
      subscribe: () => () => {},
      getSnapshot: () => null,
    }
  }

  let snapshot: ReceivedBook | null = null

  return {
    getSnapshot: () => snapshot,
    subscribe: (onStoreChange) => {
      let source: EventSource | null = null
      let reconnectTimer: ReturnType<typeof setTimeout> | undefined
      let expiryTimer: ReturnType<typeof setTimeout> | undefined
      let retryDelayMs = RECONNECT_BASE_DELAY_MS
      let lastSeq = 0
      let disposed = false

      const detachSource = () => {
        if (source !== null) {
          source.removeEventListener('book', handleBook)
          source.removeEventListener('heartbeat', handleHeartbeat)
          source.onerror = null
          source.close()
          source = null
        }
      }

      const scheduleReconnect = () => {
        if (disposed || reconnectTimer !== undefined) return
        const delay = retryDelayMs
        retryDelayMs = Math.min(RECONNECT_MAX_DELAY_MS, retryDelayMs * 2)
        reconnectTimer = setTimeout(() => {
          reconnectTimer = undefined
          connect()
        }, delay)
      }

      const fallback = () => {
        clearTimeout(expiryTimer)
        if (disposed || !snapshot) return
        snapshot = null
        onStoreChange()
      }

      const handleBook = (event: Event) => {
        if (disposed) return
        const payload = (event as MessageEvent<unknown>).data
        if (typeof payload !== 'string') return
        const frame = parseBookStreamFrame(payload)
        if (!frame || frame.seq <= lastSeq || (snapshot && frame.ts_ms < snapshot.ts_ms)) return
        lastSeq = frame.seq
        retryDelayMs = RECONNECT_BASE_DELAY_MS
        // The hub suppresses age-only ticks. Leave the connection open while
        // polling so the next changed book can restore streaming immediately.
        clearTimeout(expiryTimer)
        expiryTimer = setTimeout(fallback, QUOTE_STALE_MS)
        const nowMs = Date.now()
        snapshot = { ...frame, receivedAtMs: nowMs, lastHeartbeatAtMs: nowMs }
        onStoreChange()
      }

      const handleHeartbeat = (event: Event) => {
        if (disposed || !snapshot) return
        const payload = (event as MessageEvent<unknown>).data
        if (typeof payload !== 'string') return
        try {
          const parsed = JSON.parse(payload) as { ts_ms?: unknown; seq?: unknown }
          if (typeof parsed.ts_ms !== 'number' || !Number.isFinite(parsed.ts_ms)) return
        } catch {
          return
        }
        clearTimeout(expiryTimer)
        expiryTimer = setTimeout(fallback, QUOTE_STALE_MS)
        snapshot = { ...snapshot, lastHeartbeatAtMs: Date.now() }
        onStoreChange()
      }

      const handleError = () => {
        if (disposed) return
        // A restarted monitor may begin a new sequence on automatic reconnect.
        lastSeq = 0
        if (source?.readyState === EventSource.CLOSED) {
          detachSource()
          scheduleReconnect()
        }
        fallback()
      }

      const connect = () => {
        if (disposed) return
        detachSource()
        try {
          source = new EventSource(BOOK_STREAM_URL)
        } catch {
          source = null
          snapshot = null
          scheduleReconnect()
          return
        }
        source.addEventListener('book', handleBook)
        source.addEventListener('heartbeat', handleHeartbeat)
        source.onerror = handleError
      }

      connect()

      return () => {
        disposed = true
        clearTimeout(expiryTimer)
        clearTimeout(reconnectTimer)
        detachSource()
        snapshot = null
      }
    },
  }
}

interface BookStatus {
  data?: Pick<StatusResp, 'markets' | 'depth' | 'checked_at'>
  dataUpdatedAt: number
  error: unknown
}

function ageQuotes<T extends Market | DepthBook>(rows: T[], elapsedMs: number): T[] {
  if (elapsedMs <= 0) return rows
  return rows.map((row) => {
    if (row.age_ms === undefined) return row
    const age_ms = row.age_ms + elapsedMs
    return { ...row, age_ms, state: age_ms > QUOTE_STALE_MS ? 'stale' : row.state }
  })
}

function selectBookSnapshot(
  frame: ReceivedBook | null,
  status: BookStatus | undefined,
  now: number,
): BookStreamState {
  // Compare server clocks for ordering and browser clocks for elapsed time.
  // An age-only tick must never mutate the last frame or the REST query cache.
  const data = status && !status.error ? status.data : undefined
  const usableRest = Boolean(
    data && positive(status?.dataUpdatedAt) && now - status!.dataUpdatedAt <= QUOTE_STALE_MS,
  )
  const newerRest = Boolean(frame && usableRest && data && Date.parse(data.checked_at) > frame.ts_ms)
  if (frame && !newerRest && now - frame.lastHeartbeatAtMs < QUOTE_STALE_MS) {
    const elapsedMs = now - frame.receivedAtMs
    return {
      mode: 'sse',
      seq: frame.seq,
      lastTsMs: frame.ts_ms,
      markets: ageQuotes(frame.markets, elapsedMs),
      depth: ageQuotes(frame.depth, elapsedMs),
    }
  }
  if (!status || status.error || !data || !positive(status.dataUpdatedAt)) return REST_STATE
  const elapsedMs = now - status.dataUpdatedAt
  if (elapsedMs > QUOTE_STALE_MS) return REST_STATE
  return {
    ...REST_STATE,
    markets: Array.isArray(data.markets)
      ? ageQuotes(data.markets.filter(isValidMarketItem), elapsedMs)
      : undefined,
    depth: Array.isArray(data.depth)
      ? ageQuotes(data.depth.filter(isValidDepthItem), elapsedMs)
      : undefined,
  }
}

const getServerSnapshot = () => null

/** Stream changed books at up to 5 Hz and fall back to the latest usable status poll. */
export function useBookStream(enabled: boolean, status?: BookStatus, now = 0): BookStreamState {
  const store = useMemo(() => createBookStreamStore(enabled), [enabled])
  const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot, getServerSnapshot)
  return selectBookSnapshot(snapshot, status, now)
}
