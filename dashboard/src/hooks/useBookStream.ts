import { useMemo, useSyncExternalStore } from 'react'
import type { BookStreamFrame, DepthBook, Market } from '../types'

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
const EVENT_SOURCE_CLOSED = 2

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

function isValidMarketItem(value: unknown): value is Market {
  return isRecord(value) && typeof value.venue === 'string' && typeof value.symbol === 'string'
}

function isValidLevelArray(value: unknown): boolean {
  if (value === undefined) return true
  if (!Array.isArray(value)) return false
  return value.every((lvl) => isRecord(lvl))
}

function isValidDepthItem(value: unknown): value is DepthBook {
  return (
    isRecord(value) &&
    typeof value.venue === 'string' &&
    typeof value.symbol === 'string' &&
    isValidLevelArray(value.bids) &&
    isValidLevelArray(value.asks)
  )
}

export function parseBookStreamFrame(raw: string): BookStreamFrame | null {
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!isRecord(parsed)) return null
    if (!Array.isArray(parsed.markets) || !Array.isArray(parsed.depth)) return null
    if (!parsed.markets.every(isValidMarketItem) || !parsed.depth.every(isValidDepthItem)) {
      return null
    }
    const seq = typeof parsed.seq === 'number' && Number.isFinite(parsed.seq) ? parsed.seq : 0
    const ts_ms =
      typeof parsed.ts_ms === 'number' && Number.isFinite(parsed.ts_ms) ? parsed.ts_ms : 0
    return {
      ts_ms,
      seq,
      markets: parsed.markets,
      depth: parsed.depth,
    }
  } catch {
    return null
  }
}

interface BookStreamStore {
  subscribe: (onStoreChange: () => void) => () => void
  getSnapshot: () => BookStreamState
}

function createBookStreamStore(enabled: boolean): BookStreamStore {
  if (!enabled || typeof EventSource === 'undefined') {
    return {
      subscribe: () => () => {},
      getSnapshot: () => REST_STATE,
    }
  }

  let snapshot: BookStreamState = REST_STATE

  return {
    getSnapshot: () => snapshot,
    subscribe: (onStoreChange) => {
      let source: EventSource | null = null
      let reconnectTimer: ReturnType<typeof setTimeout> | null = null
      let retryDelayMs = RECONNECT_BASE_DELAY_MS
      let disposed = false

      const clearReconnectTimer = () => {
        if (reconnectTimer !== null) {
          clearTimeout(reconnectTimer)
          reconnectTimer = null
        }
      }

      const detachSource = () => {
        if (source !== null) {
          source.removeEventListener('book', handleBook)
          source.onerror = null
          source.close()
          source = null
        }
      }

      const scheduleReconnect = () => {
        if (disposed || reconnectTimer !== null) return
        const delay = retryDelayMs
        retryDelayMs = Math.min(RECONNECT_MAX_DELAY_MS, retryDelayMs * 2)
        reconnectTimer = setTimeout(() => {
          reconnectTimer = null
          if (!disposed) {
            connect()
          }
        }, delay)
      }

      const handleBook = (event: Event) => {
        if (disposed) return
        const payload = (event as MessageEvent<unknown>).data
        if (typeof payload !== 'string') return
        const frame = parseBookStreamFrame(payload)
        if (!frame) return
        retryDelayMs = RECONNECT_BASE_DELAY_MS
        snapshot = {
          mode: 'sse',
          markets: frame.markets,
          depth: frame.depth,
          seq: frame.seq,
          lastTsMs: frame.ts_ms > 0 ? frame.ts_ms : null,
        }
        onStoreChange()
      }

      const handleError = () => {
        if (disposed) return
        const closedState =
          typeof EventSource.CLOSED === 'number' ? EventSource.CLOSED : EVENT_SOURCE_CLOSED
        const wasClosed = source !== null && source.readyState === closedState
        if (wasClosed) {
          detachSource()
          scheduleReconnect()
        }
        if (
          snapshot.mode === 'rest' &&
          snapshot.markets === undefined &&
          snapshot.depth === undefined
        ) {
          return
        }
        snapshot = {
          mode: 'rest',
          markets: undefined,
          depth: undefined,
          seq: snapshot.seq,
          lastTsMs: snapshot.lastTsMs,
        }
        onStoreChange()
      }

      const connect = () => {
        if (disposed) return
        detachSource()
        try {
          source = new EventSource(BOOK_STREAM_URL)
        } catch {
          source = null
          snapshot = REST_STATE
          scheduleReconnect()
          return
        }
        source.addEventListener('book', handleBook)
        source.onerror = handleError
      }

      connect()

      return () => {
        disposed = true
        clearReconnectTimer()
        detachSource()
        snapshot = REST_STATE
      }
    },
  }
}

const getServerSnapshot = (): BookStreamState => REST_STATE

/**
 * Visibility-gated SSE subscription to `/api/stream/book` (5 Hz SHM updates).
 * Never opens an EventSource when disabled or unsupported, ignores malformed
 * frames without throwing, and falls back cleanly to REST polling on error.
 */
export function useBookStream(enabled: boolean): BookStreamState {
  const store = useMemo(() => createBookStreamStore(enabled), [enabled])
  return useSyncExternalStore(store.subscribe, store.getSnapshot, getServerSnapshot)
}
