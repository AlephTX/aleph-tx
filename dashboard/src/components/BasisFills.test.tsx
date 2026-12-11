import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { BasisFills } from './BasisFills'
import type { BasisFillCoverage } from '../types'

afterEach(cleanup)

const query = vi.hoisted(() => vi.fn())
vi.mock('../queries', () => ({ useBasisFills: query }))

it('shows observed partial fills of one order and preserves the currency of a rebate', () => {
  const empty = { observed_count: 0, usd_count: 0, observed_notional_usd: null,
    usd_fee_count: 0, observed_fees_usd: null }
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
  expect(query).toHaveBeenCalledWith('synthetic')
  expect(screen.getByText('主腿 · 已记录 2 笔，覆盖不完整')).toBeTruthy()
  expect(screen.getByText('对冲腿 · 逐笔来源尚未接入')).toBeTruthy()
  expect(screen.getAllByText('same-order')).toHaveLength(2)
  expect(screen.getByText('0001')).toBeTruthy()
  expect(screen.getByText('0002')).toBeTruthy()
  expect(screen.getByText('-0.50000000000000000001 USDC')).toBeTruthy()
  expect(screen.getByText('—')).toBeTruthy()
})

it('renders verified Lighter hedge fills when hedge coverage is partial', () => {
  const empty = { observed_count: 0, usd_count: 0, observed_notional_usd: null,
    usd_fee_count: 0, observed_fees_usd: null }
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
})

it('renders verified Hyperliquid primary fills with unknown quote currency and native rebate fee token', () => {
  const empty = { observed_count: 0, usd_count: 0, observed_notional_usd: null,
    usd_fee_count: 0, observed_fees_usd: null }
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
  const empty = { observed_count: 0, usd_count: 0, observed_notional_usd: null,
    usd_fee_count: 0, observed_fees_usd: null }
  const coverage: BasisFillCoverage = {
    primary: { ...empty, coverage: 'partial', conflicted_count: 1, history_recheck_pending: true },
    hedge: { ...empty, coverage: 'partial', observed_count: 2, usd_count: 2,
      observed_notional_usd_exact: '9007199254740992.01' },
  }
  query.mockReturnValue({ data: { coverage, fills: [] } })
  render(<BasisFills session="synthetic-audit" coverage={coverage} />)
  expect(screen.getByText('历史重核中的逐笔成交')).toBeTruthy()
  expect(screen.getByText('1 笔成交证据冲突，已从明细和小计排除')).toBeTruthy()
  expect(screen.getByText('历史成交记录待重核，USD 小计暂不可用')).toBeTruthy()
  expect(screen.getByText('已记录成交额 9007199254740992.01 USD（2 笔）')).toBeTruthy()
})
