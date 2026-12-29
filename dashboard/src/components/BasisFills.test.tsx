import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { api } from '../api'
import { BasisFills } from './BasisFills'
import type { BasisFillCoverage } from '../types'

afterEach(() => {
  cleanup()
  query.mockReset()
  vi.unstubAllGlobals()
})

const query = vi.hoisted(() => vi.fn())
vi.mock('../queries', () => ({ useBasisFills: query }))

const empty = { observed_count: 0, usd_count: 0, observed_notional_usd: null,
  usd_fee_count: 0, observed_fees_usd: null }

it('shows observed partial fills of one order and preserves the currency of a rebate', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', observed_count: 2 },
    hedge: { ...empty, coverage: 'unavailable' },
  }
  const row = { session_id: 'synthetic', venue: 'arcus', leg: 'primary', order_id: 'same-order',
    side: 'buy', exchange_ts_ms: 1000, price: '10', size: '1', quote_asset: 'USDC' }
  query.mockReturnValue({ data: { coverage, fills: [
    { ...row, offset: 300, trade_id: '0002', fee_amount: '-0.50000000000000000001', fee_asset: 'USDC' },
    { ...row, offset: 200, trade_id: '0001', fee_amount: null, fee_asset: null },
  ] } })
  render(<BasisFills session="synthetic" coverage={coverage} />)
  expect(query).toHaveBeenCalledWith('synthetic', undefined)
  expect(screen.getByText('主腿 · 已记录 2 笔，覆盖不完整')).toBeTruthy()
  expect(screen.getByText('对冲腿 · 逐笔来源尚未接入')).toBeTruthy()
  expect(screen.getAllByText('same-order')).toHaveLength(2)
  expect(screen.getByText('0001')).toBeTruthy()
  expect(screen.getByText('0002')).toBeTruthy()
  expect(screen.getByText('-0.50000000000000000001 USDC')).toBeTruthy()
  expect(screen.getByText('—')).toBeTruthy()
})

it('renders verified Lighter hedge fills when hedge coverage is partial', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', observed_count: 1 },
    hedge: { ...empty, coverage: 'partial', observed_count: 1 },
  }
  query.mockReturnValue({ data: { coverage, fills: [{
    session_id: 's-hedge', offset: 120, venue: 'lighter', leg: 'hedge',
    order_id: 'tx-hedge-1', trade_id: '701', side: 'sell', exchange_ts_ms: 2000,
    price: '50', size: '0.4', quote_asset: 'USD', fee_amount: '0.004', fee_asset: 'USD',
    fee_source: 'rate_derived', order_id_source: 'legacy_reference',
  }] } })
  render(<BasisFills session="s-hedge" coverage={coverage} />)
  expect(screen.getByText('对冲腿 · 已记录 1 笔，覆盖不完整')).toBeTruthy()
  expect(screen.getByText('lighter · 对冲腿')).toBeTruthy()
  expect(screen.getByText('0.004 USD（费率估算）')).toBeTruthy()
  expect(screen.getByText('tx-hedge-1（历史交易引用）')).toBeTruthy()
  expect(screen.queryByText(/成交核验队列/)).toBeNull()
})

it('distinguishes stop-time queue gaps from disputed trades, unknown history and explicit zeros', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'unavailable' },
    hedge: { ...empty, coverage: 'partial', conflicted_count: 2, lighter_fill_gaps: null },
  }
  query.mockReturnValue({ error: new Error('synthetic error') })
  const { rerender } = render(<BasisFills session="synthetic" coverage={coverage} />)
  expect(screen.getByText('停机时 Lighter 成交核验队列统计未知')).toBeTruthy()
  const view = (gaps: BasisFillCoverage['hedge']['lighter_fill_gaps']) => {
    const hedge = { ...coverage.hedge, lighter_fill_gaps: gaps }
    query.mockReturnValue({ data: { coverage: { ...coverage, hedge }, fills: [] } })
    rerender(<BasisFills session="synthetic" coverage={coverage} />)
    return screen.getByText(/停机时 Lighter 成交核验队列/)
  }
  const warning = view({ pending_orders: 1, expired_orders: 2, queue_overflow_attempts: 3, conflicting_orders: 4 })
  expect(warning.className).toContain('text-warn')
  expect(warning.textContent).toContain('待核验订单 1 笔 · 已过期订单 2 笔 · 订单冲突 4 笔 · 入队溢出 3 次')
  expect(screen.getByText('2 笔成交证据冲突，已从明细和小计排除')).toBeTruthy()
  const known = view({ pending_orders: 0, expired_orders: 0, queue_overflow_attempts: 0, conflicting_orders: 0 })
  expect(known.textContent).toContain('待核验订单 0 笔')
  expect(known.className).not.toContain('text-warn')
  expect(screen.getByText('对冲腿 · 已记录 0 笔，覆盖不完整')).toBeTruthy()
})

it('renders verified Hyperliquid primary fills with unknown quote currency and native rebate fee token', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', observed_count: 1 },
    hedge: { ...empty, coverage: 'partial', observed_count: 0 },
  }
  query.mockReturnValue({ data: { coverage, fills: [{
    session_id: 's-hl', offset: 140, venue: 'entropy', leg: 'primary',
    order_id: '502', trade_id: '21', side: 'buy', exchange_ts_ms: 3000,
    price: '100.25', size: '0.6', quote_asset: null, fee_amount: '-0.015', fee_asset: 'USDC',
  }] } })
  render(<BasisFills session="s-hl" coverage={coverage} />)
  expect(screen.getByText('主腿 · 已记录 1 笔，覆盖不完整')).toBeTruthy()
  expect(screen.getByText('entropy · 主腿')).toBeTruthy()
  expect(screen.getByText('100.25 报价币未知')).toBeTruthy()
  expect(screen.getByText('-0.015 USDC')).toBeTruthy()
})

it('distinguishes disputed fills and unverified history from exact subtotals on the other leg', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', conflicted_count: 1, history_recheck_pending: true,
      observed_fees_usd_exact: '0.42' },
    hedge: { ...empty, coverage: 'partial', observed_count: 2, usd_count: 2,
      observed_notional_usd_exact: '9007199254740992.01' },
  }
  query.mockReturnValue({ data: { coverage, fills: [] } })
  render(<BasisFills session="synthetic-audit" coverage={coverage} />)
  expect(screen.getByText('历史重核中的逐笔成交')).toBeTruthy()
  expect(screen.getByText('1 笔成交证据冲突，已从明细和小计排除')).toBeTruthy()
  expect(screen.getByText('历史成交记录待重核，USD 小计暂不可用')).toBeTruthy()
  expect(screen.queryByText(/已确认手续费/)).toBeNull()
  expect(screen.getByText('已记录成交额 9007199254740992.01 USD（2 笔）')).toBeTruthy()
})

it('uses the last displayed byte offset and stops on a full final page with identical timestamps', async () => {
  const fills = [400, 300, 200, 100].map((offset) => ({ offset, exchange_ts_ms: 5000 }))
  const fetchPage = vi.fn()
    .mockResolvedValueOnce(Response.json({ fills: fills.slice(0, 3), coverage: {} }))
    .mockResolvedValueOnce(Response.json({ fills: fills.slice(2), coverage: {} }))
  vi.stubGlobal('fetch', fetchPage)

  const latest = await api.basisFills('s&1', 2)
  expect(latest.nextBeforeOffset).toBe(300)
  const earlier = await api.basisFills('s&1', 2, latest.nextBeforeOffset)
  expect(earlier.nextBeforeOffset).toBeUndefined()
  expect([...latest.fills, ...earlier.fills]).toEqual(fills)
  expect(fetchPage.mock.calls.map(([url]) => url)).toEqual([
    '/api/basis_fills?session=s%261&limit=3',
    '/api/basis_fills?session=s%261&limit=3&before_offset=300',
  ])
  await expect(api.basisFills('s&1', 1000)).rejects.toThrow(RangeError)
})

it('moves back through cursor history and returns to the latest fills, even after a failed page', () => {
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', observed_count: 3 },
    hedge: { ...empty, coverage: 'unavailable' },
  }
  query.mockImplementation((session: string, before?: number) => {
    if (before === 200) return { error: new Error('synthetic error') }
    const offset = before == null ? 300 : 200
    const fill = { session_id: session, offset, trade_id: `trade-${offset}`, leg: 'primary', side: 'buy' }
    return { data: { coverage, fills: [fill], nextBeforeOffset: offset } }
  })
  const view = (session: string) => <BasisFills key={session} session={session} coverage={coverage} />
  const { rerender } = render(view('first'))
  const click = (name: string) => fireEvent.click(screen.getByRole('button', { name }))
  click('更早成交')
  expect(query).toHaveBeenLastCalledWith('first', 300)
  expect(screen.getByText('trade-200')).toBeTruthy()
  expect(screen.getByText('主腿 · 已记录 3 笔，覆盖不完整')).toBeTruthy()
  click('更早成交')
  expect(screen.getByText(/synthetic error/)).toBeTruthy()
  expect(screen.queryByText('尚无可展示的成交记录')).toBeNull()
  click('上一页')
  expect(query).toHaveBeenLastCalledWith('first', 300)
  click('返回最新')
  expect(query).toHaveBeenLastCalledWith('first', undefined)
  expect(screen.getByText('trade-300')).toBeTruthy()
  click('更早成交')
  rerender(view('second'))
  expect(query).toHaveBeenLastCalledWith('second', undefined)
  expect(screen.queryByText('返回最新')).toBeNull()
})
