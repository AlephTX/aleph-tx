import { act, renderHook } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { DepthBook, Market } from '../types'
import { parseBookStreamFrame, useBookStream } from './useBookStream'

class MockEventSource {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSED = 2
  static instances: MockEventSource[] = []

  readonly url: string
  readyState = MockEventSource.OPEN
  closed = false
  onerror: ((ev: Event) => void) | null = null
  private listeners = new Map<string, Set<EventListener>>()

  constructor(url: string | URL) {
    this.url = String(url)
    MockEventSource.instances.push(this)
  }

  addEventListener(type: string, listener: EventListener) {
    let set = this.listeners.get(type)
    if (!set) {
      set = new Set()
      this.listeners.set(type, set)
    }
    set.add(listener)
  }

  removeEventListener(type: string, listener: EventListener) {
    this.listeners.get(type)?.delete(listener)
  }

  close() {
    this.closed = true
    this.readyState = MockEventSource.CLOSED
  }

  emit(type: string, data: string) {
    const event = new MessageEvent(type, { data })
    for (const listener of this.listeners.get(type) ?? []) {
      listener(event)
    }
  }

  triggerError(closeFirst = false) {
    if (closeFirst) {
      this.readyState = MockEventSource.CLOSED
    }
    const event = new Event('error')
    this.onerror?.(event)
    for (const listener of this.listeners.get('error') ?? []) {
      listener(event)
    }
  }
}

const SAMPLE_MARKETS: Market[] = [
  { venue: 'Lighter', symbol: 'ETH', state: 'live', bid: 3000.0, ask: 3000.5, spread_bps: 1.67, age_ms: 50 },
]

const SAMPLE_DEPTH: DepthBook[] = [
  {
    venue: 'Lighter',
    symbol: 'ETH',
    state: 'live',
    age_ms: 50,
    mid: 3000.25,
    spread_bps: 1.67,
    bids: [{ price: 3000.0, size: 2.0 }],
    asks: [{ price: 3000.5, size: 1.5 }],
  },
]

const originalEventSource = globalThis.EventSource

describe('useBookStream', () => {
  beforeEach(() => {
    MockEventSource.instances = []
    vi.stubGlobal('EventSource', MockEventSource)
  })

  afterEach(() => {
    if (originalEventSource === undefined) {
      vi.unstubAllGlobals()
    } else {
      vi.stubGlobal('EventSource', originalEventSource)
    }
  })

  it('does not connect when disabled and returns REST fallback state', () => {
    const { result } = renderHook(() => useBookStream(false))
    expect(MockEventSource.instances).toHaveLength(0)
    expect(result.current).toEqual({
      mode: 'rest',
      markets: undefined,
      depth: undefined,
      seq: 0,
      lastTsMs: null,
    })
  })

  it('gracefully stays in REST mode when EventSource is unavailable', () => {
    vi.stubGlobal('EventSource', undefined)
    const { result } = renderHook(() => useBookStream(true))
    expect(result.current).toEqual({
      mode: 'rest',
      markets: undefined,
      depth: undefined,
      seq: 0,
      lastTsMs: null,
    })
  })

  it('connects to /api/stream/book, switches to sse on valid book event, and ignores malformed frames', () => {
    const { result } = renderHook(() => useBookStream(true))
    expect(MockEventSource.instances).toHaveLength(1)
    const source = MockEventSource.instances[0]!
    expect(source.url).toBe('/api/stream/book')
    expect(result.current.mode).toBe('rest')

    // Malformed payloads must not throw or switch mode.
    act(() => {
      source.emit('book', '{broken json')
      source.emit('book', JSON.stringify({ seq: 1, markets: 'not-array', depth: [] }))
      source.emit('book', JSON.stringify({ seq: 2, markets: [], depth: null }))
    })
    expect(result.current.mode).toBe('rest')
    expect(result.current.markets).toBeUndefined()

    // Valid frame updates state and switches to SSE mode.
    act(() => {
      source.emit(
        'book',
        JSON.stringify({
          ts_ms: 1_796_525_000_200,
          seq: 7,
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        }),
      )
    })
    expect(result.current).toEqual({
      mode: 'sse',
      markets: SAMPLE_MARKETS,
      depth: SAMPLE_DEPTH,
      seq: 7,
      lastTsMs: 1_796_525_000_200,
    })

    // Subsequent malformed frame preserves last good state without throwing.
    act(() => {
      source.emit('book', 'null')
    })
    expect(result.current.mode).toBe('sse')
    expect(result.current.seq).toBe(7)
  })

  it('falls back cleanly to rest mode on onerror and recovers on next valid book frame', () => {
    const { result } = renderHook(() => useBookStream(true))
    const source = MockEventSource.instances[0]!

    act(() => {
      source.emit(
        'book',
        JSON.stringify({
          ts_ms: 1_796_525_000_500,
          seq: 3,
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        }),
      )
    })
    expect(result.current.mode).toBe('sse')

    act(() => {
      source.triggerError()
    })
    expect(result.current.mode).toBe('rest')
    expect(result.current.markets).toBeUndefined()
    expect(result.current.depth).toBeUndefined()

    // When EventSource reconnects and emits a new book frame, SSE mode resumes.
    act(() => {
      source.emit(
        'book',
        JSON.stringify({
          ts_ms: 1_796_525_001_000,
          seq: 4,
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        }),
      )
    })
    expect(result.current.mode).toBe('sse')
    expect(result.current.seq).toBe(4)
  })

  it('closes EventSource on disable and on unmount', () => {
    const { result, rerender, unmount } = renderHook(({ enabled }) => useBookStream(enabled), {
      initialProps: { enabled: true },
    })
    expect(MockEventSource.instances).toHaveLength(1)
    const first = MockEventSource.instances[0]!

    act(() => {
      first.emit(
        'book',
        JSON.stringify({
          ts_ms: 1_796_525_000_100,
          seq: 1,
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        }),
      )
    })
    expect(result.current.mode).toBe('sse')

    rerender({ enabled: false })
    expect(first.closed).toBe(true)
    expect(result.current).toEqual({
      mode: 'rest',
      markets: undefined,
      depth: undefined,
      seq: 0,
      lastTsMs: null,
    })

    rerender({ enabled: true })
    expect(MockEventSource.instances).toHaveLength(2)
    const second = MockEventSource.instances[1]!
    expect(second.closed).toBe(false)

    unmount()
    expect(second.closed).toBe(true)
  })

  it('parseBookStreamFrame rejects invalid JSON, non-array shapes, and malformed item elements', () => {
    expect(parseBookStreamFrame('')).toBeNull()
    expect(parseBookStreamFrame('123')).toBeNull()
    expect(parseBookStreamFrame('[]')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[]}')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[null],"depth":[]}')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[{"venue":123,"symbol":"ETH"}],"depth":[]}')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[],"depth":[null]}')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[],"depth":[{"venue":"Lighter"}]}')).toBeNull()
    expect(
      parseBookStreamFrame(
        '{"markets":[],"depth":[{"venue":"Lighter","symbol":"ETH","bids":"bad"}]}',
      ),
    ).toBeNull()
    expect(
      parseBookStreamFrame(
        '{"markets":[],"depth":[{"venue":"Lighter","symbol":"ETH","bids":[null]}]}',
      ),
    ).toBeNull()
    expect(parseBookStreamFrame('{"markets":[],"depth":[]}')).toEqual({
      ts_ms: 0,
      seq: 0,
      markets: [],
      depth: [],
    })
  })

  it('resets store snapshot to REST state on unmount/re-mount (StrictMode-safe)', () => {
    const { result, unmount } = renderHook(() => useBookStream(true))
    const first = MockEventSource.instances[0]!
    act(() => {
      first.emit(
        'book',
        JSON.stringify({
          ts_ms: 1_796_525_002_000,
          seq: 9,
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        }),
      )
    })
    expect(result.current.mode).toBe('sse')
    unmount()
    expect(first.closed).toBe(true)

    const { result: remounted } = renderHook(() => useBookStream(true))
    expect(remounted.current.mode).toBe('rest')
    expect(remounted.current.markets).toBeUndefined()
    expect(remounted.current.depth).toBeUndefined()
  })

  it('reconnects with bounded exponential backoff after EventSource closes (e.g. HTTP 503)', () => {
    vi.useFakeTimers()
    try {
      const { result, unmount } = renderHook(() => useBookStream(true))
      expect(MockEventSource.instances).toHaveLength(1)
      const first = MockEventSource.instances[0]!

      act(() => {
        first.emit(
          'book',
          JSON.stringify({
            ts_ms: 1_796_525_003_000,
            seq: 10,
            markets: SAMPLE_MARKETS,
            depth: SAMPLE_DEPTH,
          }),
        )
      })
      expect(result.current.mode).toBe('sse')

      // HTTP 503 closes EventSource (readyState === CLOSED); browser will not auto-retry.
      act(() => {
        first.triggerError(true)
      })
      expect(result.current.mode).toBe('rest')
      expect(first.closed).toBe(true)
      expect(MockEventSource.instances).toHaveLength(1)

      // 2s initial backoff opens a fresh EventSource.
      act(() => {
        vi.advanceTimersByTime(1999)
      })
      expect(MockEventSource.instances).toHaveLength(1)
      act(() => {
        vi.advanceTimersByTime(1)
      })
      expect(MockEventSource.instances).toHaveLength(2)

      // Second CLOSED error backs off to 4s.
      const second = MockEventSource.instances[1]!
      act(() => {
        second.triggerError(true)
      })
      act(() => {
        vi.advanceTimersByTime(3999)
      })
      expect(MockEventSource.instances).toHaveLength(2)
      act(() => {
        vi.advanceTimersByTime(1)
      })
      expect(MockEventSource.instances).toHaveLength(3)

      // Receiving a valid book frame restores SSE and resets backoff back to 2s.
      const third = MockEventSource.instances[2]!
      act(() => {
        third.emit(
          'book',
          JSON.stringify({
            ts_ms: 1_796_525_009_000,
            seq: 11,
            markets: SAMPLE_MARKETS,
            depth: SAMPLE_DEPTH,
          }),
        )
      })
      expect(result.current.mode).toBe('sse')
      expect(result.current.seq).toBe(11)

      act(() => {
        third.triggerError(true)
      })
      unmount()
      act(() => {
        vi.advanceTimersByTime(60_000)
      })
      expect(MockEventSource.instances).toHaveLength(3)
    } finally {
      vi.useRealTimers()
    }
  })
})
