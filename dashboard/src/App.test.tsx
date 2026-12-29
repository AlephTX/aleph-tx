import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import App from './App'
import { buildUrlWithState, parseUrlState } from './urlState'
import type { Session, StatusResp } from './types'

const mockStatus: StatusResp = {
  host: 'test-oasis',
  checked_at: new Date().toISOString(),
  release: { id: 'test-rel' },
  services: {
    'aleph-tx-feeder': { ActiveState: 'active', SubState: 'running' },
    'aleph-tx-monitor': { ActiveState: 'active', SubState: 'running' },
  },
  markets: [],
  depth: [],
  accounts: {},
  control_enabled: false,
}

const mockSession: Session = {
  session_id: 'sess-42',
  network: 'mainnet',
  exchange: 'Lighter',
  symbol: 'ETH',
  market_id: 0,
  account: 100,
  hedge_account: null,
  started_ms: 1_796_525_000_000,
  last_ms: Date.now() - 1_000,
  stopped_ms: null,
  position: 0,
  avg_cost: null,
  realized: 0,
  fees: 0,
  volume: 0,
  fills: 0,
  buy_volume: 0,
  sell_volume: 0,
  stream_lost: 0,
  rejected: 0,
  unrealized: 0,
  net_pnl: 0,
  total_pnl: 0,
  equity_change: 0,
  open_orders: 0,
  hedge_position: null,
  hedge_avg_cost: null,
  hedge_realized: null,
  hedge_fees: null,
  hedge_volume: null,
  hedge_fills: null,
  hedge_unrealized: null,
  hedge_net_pnl: null,
  hedge_total_pnl: null,
  combined_pnl: null,
}

const useOrdersMock = vi.fn((..._args: unknown[]) => ({ data: { orders: [] }, error: null }))
const useCoverageMock = vi.fn((..._args: unknown[]) => ({
  data: undefined,
  isLoading: false,
  error: null,
}))
let activeMockSession: Session = mockSession

vi.mock('./queries', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./queries')>()
  return {
    ...actual,
    useAlerts: () => ({ data: undefined, error: null }),
    useStatus: () => ({ data: mockStatus, error: null, dataUpdatedAt: Date.now() }),
    useSessions: () => ({ data: { sessions: [activeMockSession], checked_ms: Date.now() }, error: null, dataUpdatedAt: Date.now() }),
    useSummary: () => ({
      data: {
        session: activeMockSession,
        snapshot: null,
        windows: { today: {}, '24h': {}, '7d': {}, all: {} },
        checked_ms: Date.now(),
      },
      error: null,
      dataUpdatedAt: Date.now(),
    }),
    useFills: () => ({ data: { fills: [] }, error: null }),
    useHedgeFills: () => ({ data: { fills: [] }, error: null }),
    useOrders: (...args: unknown[]) => useOrdersMock(...args),
    usePnl: () => ({ data: { bucket: '5m', pnl: [], equity: [] }, error: null }),
    useLogs: () => ({ data: { logs: [] }, error: null }),
    useCoverage: (...args: unknown[]) => useCoverageMock(...args),
  }
})

vi.mock('./components/PnlChart', () => ({
  PnlChart: () => <div data-testid="pnl-chart-stub" />,
}))

afterEach(() => {
  cleanup()
  useOrdersMock.mockClear()
  useCoverageMock.mockClear()
  activeMockSession = mockSession
  window.history.replaceState(null, '', '/')
})

describe('session environment boundaries', () => {
  function selectSession(session: Session) {
    activeMockSession = session
    window.history.replaceState(null, '', '/?session=sess-42')
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(<QueryClientProvider client={client}><App /></QueryClientProvider>)
  }

  it('keeps legacy shadow counters out of trading views and account labels', () => {
    selectSession({ ...mockSession, exchange: 'lighter_shadow', execution_source: 'orders', account: 0 })
    expect(document.title).toContain('影子观测')
    expect(document.title).not.toContain('$')
    expect(screen.getByText('模拟提交订单')).toBeTruthy()
    expect(screen.getByText('模拟运行快照')).toBeTruthy()
    expect(screen.queryByTestId('pnl-chart-stub')).toBeNull()
    expect(screen.queryByText(/#0/)).toBeNull()
    fireEvent.click(screen.getByRole('tab', { name: '委托与双腿成交' }))
    expect(within(screen.getByRole('tabpanel')).getByText(/模拟订单仅在本地处理/)).toBeTruthy()
    fireEvent.click(screen.getByRole('tab', { name: '行情矩阵与系统日志' }))
    expect(useOrdersMock.mock.calls.every((call) => call[3] === false)).toBe(true)
    expect(screen.getByText(/监控主机的实时行情与账户独立于所选会话/)).toBeTruthy()
  })

  it('shows Testnet orders on request without attaching them to the host book', () => {
    selectSession({ ...mockSession, network: 'Testnet' })
    expect(document.title).toContain('测试网')
    expect(screen.getByRole('option', { name: /测试网/ })).toBeTruthy()
    expect(screen.getByTestId('pnl-chart-stub')).toBeTruthy()
    fireEvent.click(screen.getByRole('tab', { name: '委托与双腿成交' }))
    expect(useOrdersMock.mock.calls.slice(-2)).toEqual([
      ['open', 200, 'sess-42', false],
      ['open', 200, 'sess-42', true],
    ])
    expect(within(screen.getByRole('tabpanel')).queryByText(/SHM 五档深度阶梯/)).toBeNull()
    fireEvent.click(screen.getByRole('tab', { name: '行情矩阵与系统日志' }))
    expect(useOrdersMock.mock.calls.slice(-2)).toEqual([
      ['open', 200, 'sess-42', false],
      ['open', 200, 'sess-42', false],
    ])
    expect(within(screen.getByRole('tabpanel')).getByText(/SHM 五档深度阶梯/)).toBeTruthy()
  })
})

describe('URL query-param state sync (?tab=&session=)', () => {
  it('parses valid/invalid tab and session params and builds canonical URLs', () => {
    expect(parseUrlState('')).toEqual({ tab: 'overview', session: undefined })
    expect(parseUrlState('?tab=infra&session=sess-42')).toEqual({ tab: 'infra', session: 'sess-42' })
    expect(parseUrlState('?tab=unknown&session=%20')).toEqual({ tab: 'overview', session: undefined })

    expect(
      buildUrlWithState({ pathname: '/', search: '?foo=bar', hash: '#top' }, { tab: 'execution', session: 's1' }),
    ).toBe('/?foo=bar&tab=execution&session=s1#top')
    expect(
      buildUrlWithState({ pathname: '/', search: '?tab=infra&session=s1', hash: '' }, { tab: 'overview', session: undefined }),
    ).toBe('/')
  })

  it('initializes from ?tab=&session= and synchronizes updates via history.replaceState', () => {
    window.history.replaceState(null, '', '/?tab=infra&session=sess-42')
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <App />
      </QueryClientProvider>,
    )

    const lastTwoOrdersCalls = () =>
      useOrdersMock.mock.calls.filter((call) => call.length === 4).slice(-2)

    expect(screen.getByRole('tab', { name: '行情矩阵与系统日志' }).getAttribute('aria-selected')).toBe('true')
    expect(lastTwoOrdersCalls()).toEqual([
      ['open', 200, 'sess-42', true],
      ['open', 200, 'sess-42', false],
    ])
    const selector = screen.getByLabelText('会话切换：') as HTMLSelectElement
    expect(selector.value).toBe('sess-42')

    fireEvent.click(screen.getByRole('tab', { name: '委托与双腿成交' }))
    expect(new URLSearchParams(window.location.search).get('tab')).toBe('execution')
    expect(new URLSearchParams(window.location.search).get('session')).toBe('sess-42')
    expect(lastTwoOrdersCalls()).toEqual([
      ['open', 200, 'sess-42', true],
      ['open', 200, 'sess-42', true],
    ])

    fireEvent.change(selector, { target: { value: '' } })
    expect(new URLSearchParams(window.location.search).get('tab')).toBe('execution')
    expect(new URLSearchParams(window.location.search).get('session')).toBeNull()

    fireEvent.click(screen.getByRole('tab', { name: '总览与风控护栏' }))
    expect(lastTwoOrdersCalls()).toEqual([
      ['open', 200, 'sess-42', false],
      ['open', 200, 'sess-42', false],
    ])
    expect(window.location.search).toBe('')
  })

  it('gates useCoverage strictly on activeTab === research and renders EquityAttribution when present', () => {
    activeMockSession = {
      ...mockSession,
      equity_attribution: {
        equity_change_usd: 15.0,
        realized_pnl_usd: 12.0,
        unrealized_pnl_usd: 4.0,
        fees_usd: -1.0,
        funding_usd: null,
        transfers_usd: null,
        explained_pnl_usd: 15.0,
        unexplained_drift_usd: 0.0,
        drift_flag: 'ok',
      },
    }
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <App />
      </QueryClientProvider>,
    )

    expect(screen.getByTestId('equity-attribution-card')).toBeTruthy()
    expect(screen.getByTestId('equity-attribution-status').textContent).toBe('ALIGNED')
    expect(useCoverageMock.mock.calls.at(-1)).toEqual([false])

    fireEvent.click(screen.getByRole('tab', { name: '研究成绩单与 Breaker' }))
    expect(useCoverageMock.mock.calls.at(-1)).toEqual([true])
  })
})
