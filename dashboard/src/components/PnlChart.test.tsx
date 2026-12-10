import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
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
  it('titles the Arcus session by its own venue and scope', () => {
    mocks.usePnl.mockReturnValue({ data: { bucket: '5m', pnl: [], equity: [] }, error: null })
    render(<PnlChart sessionId="s1" exchange="arcus_xyz_basis" />)
    expect(screen.getByText('Arcus 累计净盈亏 / 权益（当前固定会话）')).toBeTruthy()
  })

  it('titles an unpinned series as a cross-session aggregate', () => {
    mocks.usePnl.mockReturnValue({ data: { bucket: '5m', pnl: [], equity: [] }, error: null })
    render(<PnlChart exchange="lighter" />)
    expect(screen.getByText('Lighter 累计净盈亏 / 权益（跨会话聚合）')).toBeTruthy()
  })

  it('labels the window volume with the session venue', () => {
    mocks.usePnl.mockReturnValue({
      data: { bucket: '5m', pnl: [bucket(1, 1)], equity: [] },
      error: null,
    })
    render(<PnlChart sessionId="s1" exchange="arcus_xyz_basis" />)
    expect(screen.getByText('区间 Arcus 成交额：$100.00')).toBeTruthy()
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
    // Volume and fill counts stay reported.
    expect(screen.getByText('区间 Arcus 成交额：$100.00')).toBeTruthy()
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
    expect(screen.getByText('全场所 累计净盈亏 / 权益（跨会话聚合）')).toBeTruthy()
    expect(screen.getByText('区间 全场所 成交额：$100.00')).toBeTruthy()
  })
})
