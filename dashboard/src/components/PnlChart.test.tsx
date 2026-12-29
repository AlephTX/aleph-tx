import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { NowContext } from '../clock'
import { PnlChart } from './PnlChart'

const mocks = vi.hoisted(() => ({ usePnl: vi.fn(), setData: [] as unknown[] }))

vi.mock('../queries', () => ({ usePnl: mocks.usePnl }))

vi.mock('lightweight-charts', () => ({
  AreaSeries: 'Area',
  ColorType: { Solid: 'solid' },
  CrosshairMode: { Normal: 0 },
  HistogramSeries: 'Histogram',
  LineSeries: 'Line',
  createChart: () => ({
    addSeries: () => ({
      setData: (rows: unknown) => mocks.setData.push(rows),
      applyOptions: () => {},
    }),
    priceScale: () => ({ applyOptions: () => {} }),
    timeScale: () => ({ fitContent: () => {} }),
    applyOptions: () => {},
    remove: () => {},
  }),
}))

const bucket = (net: number | null, cumulative: number | null) => ({
  t: 60_000,
  net,
  volume: 100,
  fills: 1,
  cumulative,
})

afterEach(() => {
  cleanup()
  mocks.setData.length = 0
  mocks.usePnl.mockReset()
})

describe('PnlChart', () => {
  it('suspends hidden queries and resumes the selected interval on the shared clock', () => {
    mocks.usePnl.mockReturnValue({ data: undefined })
    const panel = (active: boolean, now: number) => (
      <NowContext value={now}><PnlChart sessionId="s" active={active} /></NowContext>
    )
    const { rerender } = render(panel(false, 86_459_999))
    expect(mocks.usePnl).toHaveBeenLastCalledWith('5m', 0, 's', false, 'mainnet')
    rerender(panel(true, 86_460_000))
    expect(mocks.usePnl).toHaveBeenLastCalledWith('5m', 60_000, 's', true, 'mainnet')
  })

  it('separates network cache keys and clears results when the default network changes mid-request', () => {
    mocks.usePnl.mockReturnValue({ data: { network: 'testnet', pnl: [bucket(1, 1)], equity: [] } })
    const { rerender } = render(<PnlChart network="Testnet" />)
    expect(mocks.usePnl.mock.calls.at(-1)?.[4]).toBe('testnet')
    expect(screen.getByText(/区间已实现变动/)).toBeTruthy()
    rerender(<PnlChart network="Mainnet" />)
    expect(mocks.usePnl.mock.calls.at(-1)?.[4]).toBe('mainnet')
    expect(screen.getByText(/会话网络已变化/)).toBeTruthy()
    expect(screen.queryByText(/区间已实现变动/)).toBeNull()
    expect(mocks.setData.slice(-3)).toEqual([[], [], []])
  })

  it('titles the Arcus session by its own venue and scope', () => {
    mocks.usePnl.mockReturnValue({ data: { bucket: '5m', pnl: [], equity: [] }, error: null })
    render(<PnlChart sessionId="s1" exchange="arcus_xyz_basis" />)
    expect(screen.getByText('Arcus 累计净盈亏 / 权益（当前固定会话）')).toBeTruthy()
  })

  it('titles an unpinned series as a cross-session aggregate', () => {
    mocks.usePnl.mockReturnValue({ data: { bucket: '5m', pnl: [], equity: [] }, error: null })
    render(<PnlChart exchange="lighter" />)
    expect(screen.getByText('全场所累计净盈亏 / 最新会话权益')).toBeTruthy()
  })

  it('labels the window volume with the session venue', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(1, 1)], equity: [] },
      error: null,
    })
    render(<PnlChart sessionId="s1" exchange="arcus_xyz_basis" />)
    expect(screen.getByText('区间 Arcus 成交额：$100.00')).toBeTruthy()
  })

  it('plots unpinned equity only with a known session', () => {
    const values = { bucket: '5m', pnl: [], equity: [{ t: 60_000, equity: 42 }] }
    mocks.usePnl.mockReturnValue({ data: values })
    const { rerender } = render(<PnlChart />)
    expect(mocks.setData[1]).toEqual([])
    mocks.usePnl.mockReturnValue({ data: { ...values, equity_session_id: 'latest' } })
    rerender(<PnlChart />)
    expect(mocks.setData.at(-2)).toEqual([{ time: 60, value: 42 }])
  })

  it('plots nothing and says so when the store nulls the PnL fields', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(null, null)], equity: [] },
      error: null,
    })
    render(<PnlChart sessionId="s1" exchange="arcus_xyz_basis" />)
    // First series is the cumulative PnL area; unknown buckets are not plotted.
    expect(mocks.setData[0]).toEqual([])
    expect(screen.getByText('Arcus 主账本缺失，累计净盈亏不可用')).toBeTruthy()
    expect(screen.getByText('区间已实现变动：').textContent).toBe('区间已实现变动： —')
    expect(screen.getByText('区间 Arcus 已记录成交额：$100.00')).toBeTruthy()
    expect(screen.getByText('区间已记录成交笔数：1')).toBeTruthy()
  })

  it('preserves a known window delta when the opening balance is unknown', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(2, null)], equity: [], cumulative_ledger_missing: true },
      error: null,
    })
    render(<PnlChart />)
    expect(mocks.setData[0]).toEqual([])
    expect(screen.getByText('部分会话主账本缺失，累计净盈亏不可用')).toBeTruthy()
    expect(screen.getByText('区间已实现变动：').textContent).toContain('+$2.00')
    expect(screen.getByText('区间成交笔数：1')).toBeTruthy()
  })

  it('shows the coverage gap when a mixed window has no recorded trades or equity', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [], equity: [], cumulative_ledger_missing: true, window_ledger_missing: true },
    })
    render(<PnlChart />)
    expect(screen.getByText('该时段成交账本不完整，暂无可绘制的观测')).toBeTruthy()
  })

  it('clears the previous session while waiting for the selected session', () => {
    mocks.usePnl.mockReturnValue({ data: { bucket: '5m', pnl: [bucket(1, 2)], equity: [] } })
    const { rerender } = render(<PnlChart sessionId="s1" />)
    expect(mocks.setData[0]).toEqual([{ time: 60, value: 2 }])
    mocks.usePnl.mockReturnValue({ data: undefined })
    rerender(<PnlChart sessionId="s2" />)
    expect(mocks.setData.slice(-3)).toEqual([[], [], []])
  })

  it('keeps plotting a valued series', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(1, 2)], equity: [] },
      error: null,
    })
    render(<PnlChart sessionId="s1" exchange="lighter" />)
    expect(mocks.setData[0]).toEqual([{ time: 60, value: 2 }])
    expect(screen.getByText('区间已实现变动：').textContent).toBe('区间已实现变动： +$1.00')
  })

  it('titles arcus_lighter_basis as Arcus and missing exchange as 全场所', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(1, 1)], equity: [] },
      error: null,
    })
    const { rerender } = render(<PnlChart sessionId="s1" exchange="arcus_lighter_basis" />)
    expect(screen.getByText('Arcus 累计净盈亏 / 权益（当前固定会话）')).toBeTruthy()
    expect(screen.getByText('区间 Arcus 成交额：$100.00')).toBeTruthy()

    rerender(<PnlChart />)
    expect(screen.getByText('全场所累计净盈亏 / 最新会话权益')).toBeTruthy()
    expect(screen.getByText('区间 全场所 成交额：$100.00')).toBeTruthy()
  })
})
