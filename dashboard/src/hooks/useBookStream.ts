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

const REST_STATE: BookStreamState = {
  mode: 'rest',
  markets: undefined,
  depth: undefined,
  seq: 0,
  lastTsMs: null,
}

export function parseBookStreamFrame(raw: string): BookStreamFrame | null {
  try {
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object') return null
    const rec = parsed as Record<string, unknown>
    if (!Array.isArray(rec.markets) || !Array.isArray(rec.depth)) return null
    const seq = typeof rec.seq === 'number' && Number.isFinite(rec.seq) ? rec.seq : 0
    const ts_ms = typeof rec.ts_ms === 'number' && Number.isFinite(rec.ts_ms) ? rec.ts_ms : 0
    return {
      ts_ms,
      seq,
      markets: rec.markets as Market[],
      depth: rec.depth as DepthBook[],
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
      let source: EventSource
      try {
        source = new EventSource(BOOK_STREAM_URL)
      } catch {
        snapshot = REST_STATE
        return () => {}
      }

      let disposed = false

      const handleBook = (event: Event) => {
        if (disposed) return
        const payload = (event as MessageEvent<unknown>).data
        if (typeof payload !== 'string') return
        const frame = parseBookStreamFrame(payload)
        if (!frame) return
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

      source.addEventListener('book', handleBook)
      source.onerror = handleError

      return () => {
        disposed = true
        source.removeEventListener('book', handleBook)
        source.onerror = null
        source.close()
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
