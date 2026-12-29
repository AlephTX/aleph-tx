import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import App from './App'
import { api } from './api'
import cost from './fixtures/summary_cost.json'
import portfolio from './fixtures/summary_portfolio.json'
import type { BasisLegCoverage, SummaryResp } from './types'

vi.mock('./components/PnlChart', () => ({ PnlChart: () => null }))

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
  window.history.replaceState(null, '', '/')
})

function showConsole(summary: SummaryResp) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 60_000 } } })
  vi.spyOn(api, 'summary').mockResolvedValue(summary)
  vi.spyOn(api, 'status').mockResolvedValue({
    host: 'test', release: null, checked_at: '', services: {}, accounts: {}, markets: [], control_enabled: false,
    ingest_health: { corrupt_lines: 4, truncated_files: 3, unreadable_files: 1, unreadable_errors: 2 },
  })
  vi.spyOn(api, 'alerts').mockResolvedValue({
    alerts: [], webhook: true, heartbeat: {
      enabled: true, state: 'error', last_ok_ms: null, last_error: 'TimeoutError', last_error_ms: 1000,
      interval_sec: 60, ok_count: 0, consecutive_failures: 2,
    },
  })
  vi.spyOn(api, 'sessions').mockResolvedValue({ sessions: summary.session ? [summary.session] : [] })
  vi.spyOn(api, 'logs').mockResolvedValue({ logs: [] })
  vi.spyOn(api, 'orders').mockResolvedValue({ orders: [] })
  vi.spyOn(api, 'fills').mockResolvedValue({ fills: [] })
  vi.spyOn(api, 'hedgeFills').mockResolvedValue({ fills: [] })
  vi.spyOn(api, 'basisFills').mockRejectedValue(new Error('unexpected basis request'))
  render(<QueryClientProvider client={client}><App /></QueryClientProvider>)
  return client
}

const execution = () => fireEvent.click(screen.getByRole('tab', { name: '委托与双腿成交' }))

it.each(['arcus_lighter_basis', 'entropy_lighter_basis', 'trade_xyz_lighter_basis'])(
  'keeps stop evidence visible for %s even when neither fill source is available', async (exchange) => {
    const response = structuredClone(portfolio) as SummaryResp
    const empty: BasisLegCoverage = {
      coverage: 'unavailable', observed_count: 0, usd_count: 0, usd_fee_count: 0,
      observed_notional_usd: null, observed_fees_usd: null,
    }
    const session = response.session!
    session.exchange = exchange
    session.execution_source = 'basis_fills'
    session.stopped_ms = session.last_ms
    session.basis_fill_coverage = {
      primary: empty,
      hedge: { ...empty, lighter_fill_gaps: {
        pending_orders: 2, expired_orders: 1, queue_overflow_attempts: 0, conflicting_orders: 0,
      } },
    }
    showConsole(response)
    const overview = within(screen.getByRole('tabpanel'))
    expect(await overview.findByText(/待核验订单 2 笔/)).toBeTruthy()
    expect(overview.queryByText(/Markout/)).toBeNull()
    execution()
    expect(within(screen.getByRole('tabpanel')).getByText(/已过期订单 1 笔/)).toBeTruthy()
    expect(api.basisFills).not.toHaveBeenCalled()
    expect(api.orders).not.toHaveBeenCalled()
  },
)

it.each(['pair_basis_portfolio', 'pair_basis'])('renders %s counters without order or trade queries', async (exchange) => {
  const response = structuredClone(portfolio) as SummaryResp
  response.session!.exchange = exchange
  showConsole(response)
  expect(await screen.findByText('持仓名义金额')).toBeTruthy()
  expect(screen.getByText('$450.00')).toBeTruthy()
  expect(Boolean(screen.queryByText('持仓槽位'))).toBe(exchange === 'pair_basis_portfolio')
  expect(screen.queryByText('下单 / 拒单')).toBeNull()
  expect(screen.queryByText('挂单 / 价差')).toBeNull()
  execution()
  const panel = within(screen.getByRole('tabpanel'))
  expect(panel.getByText('开平仓信号').parentElement?.textContent).toContain('17')
  expect(panel.getByText('开平仓执行').parentElement?.textContent).toContain('9')
  expect(panel.getByText('孤腿回补').parentElement?.textContent).toContain('2')
  expect(panel.getByText('$0.3750')).toBeTruthy()
  expect(api.fills).not.toHaveBeenCalled()
  expect(api.hedgeFills).not.toHaveBeenCalled()
  expect(api.orders).not.toHaveBeenCalled()
  expect(api.basisFills).not.toHaveBeenCalled()
})

it('keeps Arcus hedge evidence separate from the unavailable primary ledger', async () => {
  window.history.replaceState(null, '', '/?tab=execution')
  const response = structuredClone(portfolio) as SummaryResp
  response.session!.exchange = 'arcus_xyz_portfolio'
  response.session!.execution_source = 'hedge_fills'
  showConsole(response)
  await waitFor(() => expect(api.hedgeFills).toHaveBeenCalledWith(200, undefined, 's'))
  expect(api.fills).not.toHaveBeenCalled()
  expect(api.orders).not.toHaveBeenCalled()
  expect(within(screen.getByRole('tabpanel')).queryByText('已实现变动')).toBeNull()
})

it('polls only visible execution data and retains hedge fills without an account label', async () => {
  const response = structuredClone(cost) as SummaryResp
  response.session!.hedge_account = null
  const client = showConsole(response)
  await screen.findByText('组合盈亏（含对冲）')
  expect(api.orders).not.toHaveBeenCalled()
  expect(api.fills).not.toHaveBeenCalled()
  expect(api.hedgeFills).not.toHaveBeenCalled()
  execution()
  await waitFor(() => expect(api.hedgeFills).toHaveBeenCalledWith(200, undefined, response.session!.session_id))
  expect(api.fills).toHaveBeenCalledWith(200, undefined, response.session!.session_id)
  expect(api.orders).toHaveBeenCalledWith('open', 200, response.session!.session_id)
  fireEvent.click(screen.getByRole('tab', { name: '总览与风控护栏' }))
  for (const key of ['orders', 'fills', 'hedge_fills']) {
    expect(client.getQueryCache().findAll({ queryKey: [key], type: 'active' })).toHaveLength(0)
  }
})

it('separates notification configuration, failed heartbeats and cumulative ingest errors', async () => {
  const client = showConsole(portfolio as SummaryResp)
  await screen.findByText('持仓名义金额')
  expect(api.alerts).not.toHaveBeenCalled()
  fireEvent.click(screen.getByRole('tab', { name: '行情矩阵与系统日志' }))
  expect(await screen.findByText('上报失败')).toBeTruthy()
  expect(screen.getByText('Webhook 已配置')).toBeTruthy()
  expect(screen.getByText(/连续失败 2 次/)).toBeTruthy()
  expect(screen.getByText('当前不可读 1 个文件')).toBeTruthy()
  expect(screen.getByText(/累计损坏 4 行.*读取失败 2 次/)).toBeTruthy()
  execution()
  expect(client.getQueryCache().find({ queryKey: ['alerts'] })?.isActive()).toBe(false)
})
