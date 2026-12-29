import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { DepthBook, Market, Order } from '../types'
import { OrderBookLadder } from './OrderBookLadder'

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

const LIGHTER_ETH_DEPTH: DepthBook = {
  venue: 'Lighter',
  symbol: 'ETH',
  state: 'live',
  age_ms: 200,
  mid: 3000.25,
  spread_bps: 1.6665,
  bids: [
    { price: 3000.0, size: 1.5 },
    { price: 2999.5, size: 2.0 },
    { price: 2999.0, size: 3.0 },
    { price: 2998.5, size: 4.0 },
    { price: 2998.0, size: 5.0 },
  ],
  asks: [
    { price: 3000.5, size: 1.2 },
    { price: 3001.0, size: 2.5 },
    { price: 3001.5, size: 3.5 },
    { price: 3002.0, size: 4.5 },
    { price: 3002.5, size: 5.5 },
  ],
}

const HL_ETH_DEPTH: DepthBook = {
  venue: 'Hyperliquid',
  symbol: 'ETH',
  state: 'stale',
  age_ms: 19_500,
  mid: 3000.4,
  spread_bps: 2.0,
  bids: [{ price: 3000.0, size: 2.0 }],
  asks: [{ price: 3000.8, size: 2.0 }],
}

const BINANCE_ETH_DEPTH: DepthBook = {
  venue: 'Binance',
  symbol: 'ETH',
  state: 'bbo_only',
  bids: [],
  asks: [],
}

const MARKETS: Market[] = [
  { venue: 'Binance', symbol: 'ETH', state: 'live', bid: 3000.1, ask: 3000.3, spread_bps: 0.67, age_ms: 100 },
]

const SAMPLE_ORDERS: Order[] = [
  {
    session_id: 's1',
    client_order_id: 101,
    order_index: 1,
    side: 'buy',
    price: 3000.0,
    size: 0.5,
    status: 'open',
    filled: 0,
    fill_notional: 0,
    fee: 0,
    created_ms: 1000,
    updated_ms: 1000,
  },
  {
    session_id: 's1',
    client_order_id: 102,
    order_index: 2,
    side: 'sell',
    price: 3001.0,
    size: 0.8,
    status: 'partial',
    filled: 0.3,
    fill_notional: 900.3,
    fee: 0,
    created_ms: 1000,
    updated_ms: 1500,
  },
  {
    session_id: 's1',
    client_order_id: 103,
    order_index: 3,
    side: 'buy',
    price: 2999.5,
    size: 1.0,
    status: 'canceled',
    filled: 0,
    fill_notional: 0,
    fee: 0,
    created_ms: 1000,
    updated_ms: 1600,
  },
]

describe('OrderBookLadder', () => {
  it('matches the Robinhood writer to its own SHM venue without conflating Core', () => {
    const rh = { ...LIGHTER_ETH_DEPTH, venue: 'LighterRH' }
    render(
      <OrderBookLadder depth={[LIGHTER_ETH_DEPTH, rh]} orders={SAMPLE_ORDERS}
        sessionVenue="lighter_robinhood" sessionSymbol="ETH" />,
    )
    expect(screen.getByTestId('own-order-overlay-count')).toBeTruthy()
    const selector = screen.getByLabelText('选择五档深度市场') as HTMLSelectElement
    expect(selector.value).toBe('LighterRH:ETH')
    fireEvent.change(selector, { target: { value: 'Lighter:ETH' } })
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
  })

  it('renders top-5 bids/asks and overlays matching open/partial resting orders only', () => {
    render(
      <OrderBookLadder
        depth={[LIGHTER_ETH_DEPTH, HL_ETH_DEPTH, BINANCE_ETH_DEPTH]}
        markets={MARKETS}
        orders={SAMPLE_ORDERS}
        sessionVenue="Lighter"
        sessionSymbol="ETH"
      />,
    )

    expect(screen.getByTestId('depth-ladder-grid')).toBeTruthy()
    for (let i = 1; i <= 5; i += 1) {
      expect(screen.getByTestId(`bid-level-${i}`)).toBeTruthy()
      expect(screen.getByTestId(`ask-level-${i}`)).toBeTruthy()
    }
    expect(screen.getByTestId('own-order-overlay-count').textContent).toContain('2')
    expect(screen.getByTestId('own-order-bid-1').textContent).toContain('0.5')
    expect(screen.getByTestId('own-order-ask-2').textContent).toContain('0.5')
    expect(screen.queryByTestId('own-order-bid-2')).toBeNull()
  })

  it('does not overlay Lighter orders when switched to another venue and shows Binance BBO-only notice', () => {
    render(
      <OrderBookLadder
        depth={[LIGHTER_ETH_DEPTH, HL_ETH_DEPTH, BINANCE_ETH_DEPTH]}
        markets={MARKETS}
        orders={SAMPLE_ORDERS}
        sessionVenue="Lighter"
        sessionSymbol="ETH"
      />,
    )

    const selector = screen.getByLabelText('选择五档深度市场') as HTMLSelectElement
    fireEvent.change(selector, { target: { value: 'Hyperliquid:ETH' } })
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
    expect(screen.getByText(/过期/)).toBeTruthy()

    fireEvent.change(selector, { target: { value: 'Binance:ETH' } })
    const bboBox = screen.getByTestId('depth-bbo-only')
    expect(bboBox.textContent).toContain('BBO only (no depth feed)')
    expect(bboBox.textContent).toContain('3,000.10')
    expect(bboBox.textContent).toContain('3,000.30')
  })

  it('degrades gracefully when depth SHM is missing or unavailable', () => {
    const { rerender } = render(<OrderBookLadder depth={undefined} />)
    expect(screen.getByText('暂无 SHM 深度数据')).toBeTruthy()

    rerender(
      <OrderBookLadder
        depth={[{ venue: 'Lighter', symbol: 'ETH', state: 'unavailable', bids: [], asks: [] }]}
      />,
    )
    expect(screen.getByText(/五档深度 SHM 不可用/)).toBeTruthy()
  })

  it('fails closed when sessionVenue or sessionSymbol is absent and omits zero-remaining or invalid orders', () => {
    const { rerender } = render(
      <OrderBookLadder
        depth={[LIGHTER_ETH_DEPTH]}
        orders={SAMPLE_ORDERS}
        sessionVenue={undefined}
        sessionSymbol={undefined}
      />,
    )
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()

    rerender(
      <OrderBookLadder
        depth={[LIGHTER_ETH_DEPTH]}
        orders={SAMPLE_ORDERS}
        sessionVenue="Lighter"
        sessionSymbol={null}
      />,
    )
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()

    const edgeOrders: Order[] = [
      { ...SAMPLE_ORDERS[0]!, client_order_id: 204, price: null },
      { ...SAMPLE_ORDERS[0]!, client_order_id: 205, size: null },
      {
        ...SAMPLE_ORDERS[0]!,
        client_order_id: 201,
        price: 3000.0,
        size: 0.5,
        filled: 0.5,
        status: 'partial',
      },
      {
        ...SAMPLE_ORDERS[0]!,
        client_order_id: 202,
        price: 2999.5,
        size: 0.4,
        filled: Number.NaN,
        status: 'open',
      },
      {
        ...SAMPLE_ORDERS[0]!,
        client_order_id: 203,
        price: 2999.0,
        size: Number.NaN,
        filled: 0,
        status: 'open',
      },
    ]
    rerender(
      <OrderBookLadder
        depth={[LIGHTER_ETH_DEPTH]}
        orders={edgeOrders}
        sessionVenue="Lighter"
        sessionSymbol="ETH"
      />,
    )
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
    expect(screen.queryByTestId('own-order-bid-1')).toBeNull()
    expect(screen.queryByTestId('own-order-bid-2')).toBeNull()
    expect(screen.queryByTestId('own-order-bid-3')).toBeNull()
  })

  it('suppresses stale or invalid overlays, spread and imbalance even with a matching session', () => {
    const props = { orders: SAMPLE_ORDERS, sessionVenue: 'Lighter', sessionSymbol: 'ETH' }
    const stale = { ...LIGHTER_ETH_DEPTH, state: 'stale' as const, age_ms: 15_001 }
    const { rerender } = render(<OrderBookLadder depth={[stale]} {...props} />)
    expect(screen.getByText(/过期/)).toBeTruthy()
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
    expect(screen.getByTestId('depth-imbalance-value').textContent).toBe('—')
    expect(screen.getByTestId('spread-bps-badge').textContent).toContain('—')

    const locked = { ...LIGHTER_ETH_DEPTH, asks: [{ price: 3000, size: 1 }] }
    rerender(<OrderBookLadder depth={[locked]} {...props} />)
    expect(screen.getByText('无效深度')).toBeTruthy()
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
    expect(screen.getByTestId('spread-bps-badge').textContent).toContain('—')
  })

  it('does not display stale or crossed top-of-book fallback prices', () => {
    const stale = { ...MARKETS[0]!, state: 'stale', age_ms: 15_001 }
    const { rerender } = render(<OrderBookLadder depth={[BINANCE_ETH_DEPTH]} markets={[stale]} />)
    expect(screen.getByText('最优报价过期')).toBeTruthy()
    expect(screen.queryByText('3,000.10')).toBeNull()
    const crossed = { ...MARKETS[0]!, ask: 2999 }
    rerender(<OrderBookLadder depth={[BINANCE_ETH_DEPTH]} markets={[crossed]} />)
    expect(screen.getByText('最优报价不可用')).toBeTruthy()
    expect(screen.queryByText('3,000.10')).toBeNull()
  })

  it('does not count an order twice across low-priced adjacent ticks', () => {
    const depth = {
      ...LIGHTER_ETH_DEPTH,
      bids: [{ price: 1e-8, size: 1 }, { price: 0.9e-8, size: 1 }],
      asks: [{ price: 1.1e-8, size: 2 }],
    }
    const order = { ...SAMPLE_ORDERS[0]!, price: 1e-8 }
    render(<OrderBookLadder depth={[depth]} orders={[order]} sessionVenue="Lighter" sessionSymbol="ETH" />)
    expect(screen.getByTestId('own-order-overlay-count').textContent).toContain('1')
    expect(screen.queryByTestId('own-order-bid-2')).toBeNull()
  })

  it('keeps DEX namespaces distinct even when the letters and price agree', () => {
    render(
      <OrderBookLadder
        depth={[{ ...LIGHTER_ETH_DEPTH, symbol: 'xyz:ETH' }]}
        orders={SAMPLE_ORDERS}
        sessionVenue="Lighter"
        sessionSymbol="xyzETH"
      />,
    )
    expect(screen.queryByTestId('own-order-overlay-count')).toBeNull()
  })

  it('handles partial/legacy DepthBook payloads omitting bids or asks without throwing', () => {
    const legacyBook = {
      venue: 'Lighter',
      symbol: 'ETH',
      state: 'waiting',
    } as unknown as DepthBook
    render(<OrderBookLadder depth={[legacyBook]} orders={SAMPLE_ORDERS} sessionVenue="Lighter" sessionSymbol="ETH" />)
    expect(screen.getByText(/等待五档深度快照/)).toBeTruthy()
  })

  it('displays SSE 5Hz emerald pill when streamMode is sse and REST 3s zinc pill otherwise', () => {
    const { rerender } = render(<OrderBookLadder depth={[LIGHTER_ETH_DEPTH]} streamMode="sse" />)
    const ssePill = screen.getByTestId('book-stream-mode')
    expect(ssePill.textContent).toContain('SSE 5Hz')
    expect(ssePill.className).toContain('emerald')

    rerender(<OrderBookLadder depth={[LIGHTER_ETH_DEPTH]} streamMode="rest" />)
    const restPill = screen.getByTestId('book-stream-mode')
    expect(restPill.textContent).toContain('REST 3s')
    expect(restPill.className).toContain('zinc')
  })

  it('computes Top-5 depth imbalance and spread bps accurately and guards crossed or empty books', () => {
    const { rerender } = render(<OrderBookLadder depth={[LIGHTER_ETH_DEPTH]} />)
    // bidVol = 15.5, askVol = 17.2 -> (15.5 - 17.2) / 32.7 = -5.198...% -> -5.2%
    expect(screen.getByTestId('depth-imbalance-value').textContent).toBe('-5.2%')
    // bestBid = 3000.0, bestAsk = 3000.5 -> mid = 3000.25 -> 1.67 bps
    expect(screen.getByTestId('spread-bps-badge').textContent).toContain('1.67 bps')

    const bidHeavyBook: DepthBook = {
      ...LIGHTER_ETH_DEPTH,
      bids: [{ price: 100.0, size: 9.0 }],
      asks: [{ price: 100.2, size: 1.0 }],
    }
    rerender(<OrderBookLadder depth={[bidHeavyBook]} />)
    // (9 - 1) / 10 = +80.0%
    expect(screen.getByTestId('depth-imbalance-value').textContent).toBe('+80.0%')
    // (100.2 - 100.0) / 100.1 * 10000 = 19.98 bps
    expect(screen.getByTestId('spread-bps-badge').textContent).toContain('19.98 bps')

    const crossedZeroBook: DepthBook = {
      ...LIGHTER_ETH_DEPTH,
      mid: 0,
      spread_bps: -5,
      bids: [{ price: 101.0, size: 0 }],
      asks: [{ price: 100.0, size: Number.NaN }],
    }
    rerender(<OrderBookLadder depth={[crossedZeroBook]} />)
    expect(screen.getByTestId('depth-imbalance-value').textContent).toBe('—')
    expect(screen.getByTestId('spread-bps-badge').textContent).toContain('—')
  })

  it('applies LadderMotion price flash (1000ms) and size pulse (400ms) classes on tick updates and cleans up', () => {
    vi.useFakeTimers()

    const { rerender, unmount } = render(<OrderBookLadder depth={[LIGHTER_ETH_DEPTH]} streamMode="sse" />)
    // No motion on initial mount
    expect(screen.getByTestId('ask-price-1').className).not.toContain('ladder-price-')
    expect(screen.getByTestId('bid-price-1').className).not.toContain('ladder-price-')
    expect(screen.getByTestId('ask-size-2').className).not.toContain('ladder-size-')
    expect(screen.getByTestId('bid-size-2').className).not.toContain('ladder-size-')

    const updatedDepth: DepthBook = {
      ...LIGHTER_ETH_DEPTH,
      asks: [
        { price: 3000.75, size: 1.2 }, // price uptick
        { price: 3001.0, size: 1.5 }, // size decrease
        ...LIGHTER_ETH_DEPTH.asks.slice(2),
      ],
      bids: [
        { price: 2999.75, size: 1.5 }, // price downtick
        { price: 2999.5, size: 3.5 }, // size increase
        ...LIGHTER_ETH_DEPTH.bids.slice(2),
      ],
    }

    rerender(<OrderBookLadder depth={[updatedDepth]} streamMode="sse" />)

    expect(screen.getByTestId('ask-price-1').className).toContain('ladder-price-up')
    expect(screen.getByTestId('bid-price-1').className).toContain('ladder-price-down')
    expect(screen.getByTestId('ask-size-2').className).toContain('ladder-size-dec')
    expect(screen.getByTestId('bid-size-2').className).toContain('ladder-size-inc')

    // After 400ms, size pulses clear while price flashes remain active.
    act(() => {
      vi.advanceTimersByTime(400)
    })
    expect(screen.getByTestId('ask-size-2').className).not.toContain('ladder-size-')
    expect(screen.getByTestId('bid-size-2').className).not.toContain('ladder-size-')
    expect(screen.getByTestId('ask-price-1').className).toContain('ladder-price-up')
    expect(screen.getByTestId('bid-price-1').className).toContain('ladder-price-down')

    // After another 600ms (total 1000ms), price flashes clear.
    act(() => {
      vi.advanceTimersByTime(600)
    })
    expect(screen.getByTestId('ask-price-1').className).not.toContain('ladder-price-')
    expect(screen.getByTestId('bid-price-1').className).not.toContain('ladder-price-')

    // Trigger another flash and immediately unmount to confirm clean timer teardown.
    rerender(<OrderBookLadder depth={[LIGHTER_ETH_DEPTH]} streamMode="sse" />)
    expect(screen.getByTestId('ask-price-1').className).toContain('ladder-price-down')
    unmount()
    act(() => {
      vi.advanceTimersByTime(2000)
    })
  })

  it('renews a continuing move, then clears timers on market switch', () => {
    vi.useFakeTimers()
    const books = (price: number) => [
      { ...LIGHTER_ETH_DEPTH, asks: [{ price, size: 1 }] },
      { ...LIGHTER_ETH_DEPTH, symbol: 'BTC' },
    ]
    const { rerender } = render(<OrderBookLadder depth={books(3001)} />)
    rerender(<OrderBookLadder depth={books(3002)} />)
    act(() => { vi.advanceTimersByTime(900) })
    rerender(<OrderBookLadder depth={books(3003)} />)
    act(() => { vi.advanceTimersByTime(100) })
    expect(screen.getByTestId('ask-price-1').dataset.priceFlash).toBe('up')
    fireEvent.change(screen.getByLabelText('选择五档深度市场'), { target: { value: 'Lighter:BTC' } })
    expect(screen.getByTestId('ask-price-1').dataset.priceFlash).toBeUndefined()
    expect(vi.getTimerCount()).toBe(0)
  })

  it('does not enter an infinite render loop or poison cumulative depth bars on NaN/non-finite level prices or sizes', () => {
    const poisonedBook: DepthBook = {
      ...LIGHTER_ETH_DEPTH,
      bids: [
        { price: Number.NaN, size: Number.NaN },
        { price: 2999.5, size: 2.0 },
      ],
      asks: [
        { price: 3000.5, size: -1.0 },
        { price: 3001.0, size: Number.POSITIVE_INFINITY },
        { price: 3001.5, size: 3.0 },
      ],
    }
    const { rerender } = render(<OrderBookLadder depth={[poisonedBook]} streamMode="sse" />)
    expect(screen.getByTestId('depth-ladder-grid')).toBeTruthy()
    expect(screen.getByTestId('bid-price-1').textContent).toBe('—')
    expect(screen.getByTestId('bid-size-1').textContent).toBe('—')
    // Cumulative sizes stay finite (NaN / negative / Infinity coerced to 0 in cumulative sum).
    expect(screen.getByTestId('bid-level-2').textContent).toContain('2')
    expect(screen.getByTestId('ask-level-3').textContent).toContain('3')
    // Re-rendering with the same non-finite snapshot remains reflexive without throwing.
    rerender(<OrderBookLadder depth={[{ ...poisonedBook }]} streamMode="sse" />)
    expect(screen.getByTestId('depth-ladder-grid')).toBeTruthy()
  })
})
