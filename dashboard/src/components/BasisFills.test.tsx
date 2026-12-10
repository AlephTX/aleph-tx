import { render, screen } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { BasisFills } from './BasisFills'
import type { BasisFillCoverage } from '../types'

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
