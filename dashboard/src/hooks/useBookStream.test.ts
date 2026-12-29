import { act, cleanup, renderHook } from '@testing-library/react'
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

const SAMPLE_FRAME = {
  ts_ms: 1_796_525_000_000,
  seq: 7,
  markets: SAMPLE_MARKETS,
  depth: SAMPLE_DEPTH,
}

describe('useBookStream', () => {
  beforeEach(() => {
    MockEventSource.instances = []
    vi.stubGlobal('EventSource', MockEventSource)
  })

  afterEach(() => {
    cleanup()
    vi.useRealTimers()
    vi.unstubAllGlobals()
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

  it('validates envelope, price, state and top-five ordering before publishing an entire frame', () => {
    expect(parseBookStreamFrame('{invalid')).toBeNull()
    expect(parseBookStreamFrame('{"markets":[],"depth":[]}')).toBeNull()
    for (const override of [
      { seq: 0 }, { seq: 2.5 }, { ts_ms: -1 }, { ts_ms: null },
      { markets: null }, { markets: [null] }, { depth: {} }, { depth: [null] },
    ]) {
      expect(parseBookStreamFrame(JSON.stringify({ ...SAMPLE_FRAME, ...override }))).toBeNull()
    }
    for (const override of [
      { venue: '' }, { symbol: 123 }, { state: 'unknown' }, { state: 'waiting' },
      { bid: 0 }, { ask: '3000' }, { ask: 3000 }, { mid: 3100 },
      { age_ms: -1 }, { age_ms: 15_001 }, { spread_bps: -1 },
    ]) {
      const markets = [{ ...SAMPLE_MARKETS[0], ...override }]
      expect(parseBookStreamFrame(JSON.stringify({ ...SAMPLE_FRAME, markets }))).toBeNull()
    }
    const top = SAMPLE_DEPTH[0]!.bids[0]!
    for (const override of [
      { bids: 'bad' }, { bids: [null] }, { bids: [{}] }, { asks: [] }, { state: 'bbo_only' },
      { bids: [{ ...top, size: 0 }] }, { bids: [{ ...top, price: 3001 }] },
      { bids: [top, top] }, { bids: [top, { ...top, price: 3000.1 }] },
      { asks: Array.from({ length: 6 }, (_, i) => ({ price: 3001 + i, size: 1 })) },
    ]) {
      const depth = [{ ...SAMPLE_DEPTH[0], ...override }]
      expect(parseBookStreamFrame(JSON.stringify({ ...SAMPLE_FRAME, depth }))).toBeNull()
    }
  })

  it('accepts monitor fallbacks, partial depth and the inclusive live cutoff', () => {
    const frame = {
      ...SAMPLE_FRAME,
      markets: [
        { ...SAMPLE_MARKETS[0], age_ms: 15_000 },
        { venue: 'Binance', symbol: 'ETH', state: 'waiting' },
      ],
      depth: [
        { ...SAMPLE_DEPTH[0], state: 'stale', age_ms: 15_001 },
        { venue: 'Binance', symbol: 'ETH', state: 'bbo_only', bids: [], asks: [] },
        { venue: 'Hyperliquid', symbol: 'ETH', state: 'unavailable', bids: [], asks: [] },
      ],
    }
    expect(parseBookStreamFrame(JSON.stringify(frame))).toEqual(frame)
  })

  it('expires a silent stream, ignores duplicate or regressing sequences and accepts a restarted hub', () => {
    vi.useFakeTimers()
    const { result, unmount } = renderHook(() => useBookStream(true))
    const source = MockEventSource.instances[0]!
    const emit = (seq: number) => source.emit('book', JSON.stringify({ ...SAMPLE_FRAME, seq }))
    act(() => {
      emit(7)
      vi.advanceTimersByTime(14_999)
      emit(6)
      emit(7)
      source.emit('book', JSON.stringify({ ...SAMPLE_FRAME, seq: 8, ts_ms: SAMPLE_FRAME.ts_ms - 1 }))
      source.emit('book', '{}')
    })
    expect(result.current.seq).toBe(7)
    act(() => { vi.advanceTimersByTime(1) })
    expect(result.current.mode).toBe('rest')
    expect(result.current.depth).toBeUndefined()
    expect(source.closed).toBe(false)
    act(() => emit(7))
    expect(result.current.mode).toBe('rest')
    act(() => emit(8))
    expect(result.current.mode).toBe('sse')
    act(() => {
      source.triggerError()
      emit(1)
    })
    expect(result.current.seq).toBe(1)
    unmount()
    expect(vi.getTimerCount()).toBe(0)
  })

  it('keeps SSE alive on named heartbeat events while honestly aging quiet quotes', () => {
    vi.useFakeTimers()
    vi.setSystemTime(10_000)
    const { result, rerender, unmount } = renderHook((now: number) => useBookStream(true, undefined, now), {
      initialProps: 10_000,
    })
    const source = MockEventSource.instances[0]!
    act(() => {
      source.emit('book', JSON.stringify({ ...SAMPLE_FRAME, seq: 1 }))
    })
    expect(result.current.mode).toBe('sse')
    expect(result.current.markets?.[0]?.age_ms).toBe(50)

    // Advance 20s in 5s steps with named heartbeats: stays 'sse' (no REST bounce),
    // while quote age honestly advances past QUOTE_STALE_MS (20_050ms -> 'stale').
    for (let step = 1; step <= 4; step += 1) {
      act(() => {
        vi.advanceTimersByTime(5_000)
        source.emit('heartbeat', JSON.stringify({ ts_ms: SAMPLE_FRAME.ts_ms + step * 5_000, seq: 1 }))
      })
    }
    rerender(30_000)
    expect(result.current.mode).toBe('sse')
    expect(result.current.markets?.[0]).toMatchObject({ age_ms: 20_050, state: 'stale' })
    unmount()
  })

  it('uses server timestamps to prefer newer REST data without resubscribing', () => {
    const { result, rerender } = renderHook((checked: string) => useBookStream(true, {
      data: { markets: [], checked_at: checked },
      dataUpdatedAt: 100,
      error: null,
    }, 101), {
      initialProps: new Date(SAMPLE_FRAME.ts_ms + 1000).toISOString(),
    })
    const source = MockEventSource.instances[0]!
    act(() => source.emit('book', JSON.stringify(SAMPLE_FRAME)))
    expect(result.current.mode).toBe('rest')
    const updated = { ...SAMPLE_FRAME, seq: 8, ts_ms: SAMPLE_FRAME.ts_ms + 1500 }
    act(() => source.emit('book', JSON.stringify(updated)))
    expect(result.current.mode).toBe('sse')
    rerender(new Date(SAMPLE_FRAME.ts_ms + 2000).toISOString())
    expect(result.current.mode).toBe('rest')
    expect(MockEventSource.instances).toHaveLength(1)
  })

  it('ages both quote sources independently without mutating the cached snapshots', () => {
    vi.useFakeTimers()
    vi.setSystemTime(1000)
    const data = {
      checked_at: new Date(SAMPLE_FRAME.ts_ms - 1000).toISOString(),
      markets: [{ ...SAMPLE_MARKETS[0]!, age_ms: 14_900 }],
      depth: SAMPLE_DEPTH,
    }
    const status = { data, dataUpdatedAt: 1000, error: null }
    const { result, rerender } = renderHook((now: number) => useBookStream(true, status, now), {
      initialProps: 1100,
    })
    expect(result.current.markets?.[0]).toMatchObject({ state: 'live', age_ms: 15_000 })
    rerender(1101)
    expect(result.current.markets?.[0]).toMatchObject({ state: 'stale', age_ms: 15_001 })
    expect(result.current.depth?.[0]).toMatchObject({ state: 'live', age_ms: 151 })
    const source = MockEventSource.instances[0]!
    const depth = [{ ...SAMPLE_DEPTH[0], age_ms: 14_900 }]
    act(() => source.emit('book', JSON.stringify({ ...SAMPLE_FRAME, depth })))
    expect(result.current.depth?.[0]).toMatchObject({ state: 'stale', age_ms: 15_001 })
    expect(result.current.markets?.[0]).toMatchObject({ state: 'live', age_ms: 151 })
    rerender(1200)
    expect(result.current.depth?.[0]?.age_ms).toBe(15_100)
    act(() => source.triggerError())
    expect(result.current.markets?.[0]?.age_ms).toBe(15_100)
    expect(data.markets[0]?.age_ms).toBe(14_900)
    expect(data.depth[0]?.age_ms).toBe(50)
    rerender(16_001)
    expect(result.current.markets).toBeUndefined()
    expect(result.current.depth).toBeUndefined()
  })

  it('does not serve an errored or malformed status cache when SSE is disabled', () => {
    const data = {
      checked_at: new Date(SAMPLE_FRAME.ts_ms).toISOString(),
      markets: [{ ...SAMPLE_MARKETS[0]!, bid: 0 }, ...SAMPLE_MARKETS],
      depth: [{ ...SAMPLE_DEPTH[0]!, bids: [] }],
    }
    const { result, rerender } = renderHook((error: Error | null) => useBookStream(false, {
      data, dataUpdatedAt: 1000, error,
    }, 1000), { initialProps: null as Error | null })
    expect(result.current.markets).toEqual(SAMPLE_MARKETS)
    expect(result.current.depth).toEqual([])
    rerender(new Error('offline'))
    expect(result.current.markets).toBeUndefined()
    expect(result.current.depth).toBeUndefined()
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

  it('keeps fresh live SSE book when /api/status refetch errors with a newer cached checked_at', () => {
    const now = 1_796_525_010_000
    vi.useFakeTimers()
    try {
      vi.setSystemTime(now)
      const erroredStatus = {
        data: {
          checked_at: new Date(SAMPLE_FRAME.ts_ms + 5_000).toISOString(),
          markets: SAMPLE_MARKETS,
          depth: SAMPLE_DEPTH,
        },
        dataUpdatedAt: now - 100,
        error: new Error('transient 502'),
      }
      const { result } = renderHook(() => useBookStream(true, erroredStatus, now))
      const source = MockEventSource.instances[0]!
      act(() => {
        source.emit('book', JSON.stringify(SAMPLE_FRAME))
      })
      expect(result.current.mode).toBe('sse')
      expect(result.current.markets).toEqual(SAMPLE_MARKETS)
      expect(result.current.depth).toEqual(SAMPLE_DEPTH)
    } finally {
      vi.useRealTimers()
    }
  })
})
