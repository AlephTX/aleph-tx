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

it('renders M51 pair_basis_portfolio cycle PnL, 3-state halt_state, USD residual, and webhook_health', async () => {
  const response = structuredClone(portfolio) as SummaryResp
  response.session!.execution_source = 'pair_basis_cycles'
  response.session!.fills = 4
  response.session!.volume = 800.0
  response.session!.net_pnl = 0.42
  response.session!.total_pnl = 0.42
  response.session!.combined_pnl = 0.42
  response.session!.pair_basis_cycles = {
    count: 4,
    closed_round_trips: 2,
    open_pairs: 0,
    priced_count: 4,
    incomplete_count: 0,
    realized_net_cash_usd: 0.42,
    trade_cash_usd: 0.56,
    est_fee_usd: 0.14,
    gross_volume_usd: 800.0,
    avg_realized_edge_bps: 7.0,
    avg_net_edge_bps: 5.25,
    net_bps: 5.25,
    winning: 2,
    losing: 0,
    orphan_unwind_cycles: 0,
    avg_exec_ms: 28.5,
  }
  response.session!.basis_activity = {
    ...response.session!.basis_activity!,
    halt_state: 'uncertain_fail_closed',
    unhedged_residual_usd: 64.25,
    worst_residual_pair_id: 'arcus_xyz_wdc',
    residual_progress_resets: 2,
    arrival_rtt_ms: 19.5,
    step_size_drift_count: 1,
    step_size_drift_warning: 'arcus_xyz_wdc:primary 0.001->0.0000001',
  }
  response.snapshot!.halt_state = 'uncertain_fail_closed'
  response.snapshot!.unhedged_residual_usd = 64.25
  response.snapshot!.worst_residual_pair_id = 'arcus_xyz_wdc'
  response.snapshot!.residual_progress_resets = 2
  response.snapshot!.arrival_rtt_ms = 19.5
  response.snapshot!.step_size_drift_count = 1
  response.snapshot!.step_size_drift_warning = 'arcus_xyz_wdc:primary 0.001->0.0000001'
  response.snapshot!.defense_regime = 'halt'

  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 60_000 } } })
  vi.spyOn(api, 'summary').mockResolvedValue(response)
  vi.spyOn(api, 'status').mockResolvedValue({
    host: 'test', release: null, checked_at: '', services: {}, accounts: {}, markets: [], control_enabled: false,
  })
  vi.spyOn(api, 'alerts').mockResolvedValue({
    alerts: [],
    webhook: true,
    webhook_health: {
      enabled: true,
      target: 'https://hooks.example.invalid',
      state: 'error',
      last_attempt_ms: 2_000,
      last_success_ms: 1_000,
      last_failure_ms: 2_000,
      consecutive_failures: 3,
      last_error: 'HTTP 502',
      success_count: 1,
      failure_count: 3,
    },
    heartbeat: {
      enabled: false, state: 'disabled', last_ok_ms: null, last_error: null, last_error_ms: null,
      interval_sec: 60, ok_count: 0, consecutive_failures: 0,
    },
  })
  vi.spyOn(api, 'sessions').mockResolvedValue({ sessions: [response.session!] })
  vi.spyOn(api, 'logs').mockResolvedValue({ logs: [] })
  vi.spyOn(api, 'orders').mockResolvedValue({ orders: [] })
  vi.spyOn(api, 'fills').mockResolvedValue({ fills: [] })
  vi.spyOn(api, 'hedgeFills').mockResolvedValue({ fills: [] })
  vi.spyOn(api, 'basisFills').mockRejectedValue(new Error('unexpected basis request'))

  render(<QueryClientProvider client={client}><App /></QueryClientProvider>)

  expect((await screen.findAllByText('周期已实现净盈亏')).length).toBeGreaterThanOrEqual(1)
  expect((await screen.findAllByText('未对冲敞口 (USD)')).length).toBeGreaterThanOrEqual(1)
  expect(screen.getByText('$64.25')).toBeTruthy()
  expect(screen.getByText(/最大敞口 arcus_xyz_wdc/)).toBeTruthy()
  expect(screen.getAllByText(/uncertain_fail_closed/).length).toBeGreaterThanOrEqual(2)
  expect(screen.getAllByText(/19\.50 ms/).length).toBeGreaterThanOrEqual(1)

  fireEvent.click(screen.getByRole('tab', { name: '行情矩阵与系统日志' }))
  expect(await screen.findByTestId('webhook-health-badge')).toBeTruthy()
  expect(screen.getByTestId('webhook-health-badge').textContent).toContain('推送失败 (3)')
  expect(screen.getByTestId('webhook-health-detail').textContent).toContain('HTTP 502')
})
