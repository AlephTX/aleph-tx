import { cleanup, render, screen, within } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { dateTime } from '../format'
import type { Position } from '../types'
import { Accounts } from './Tables'

afterEach(cleanup)

const position: Position = {
  symbol: 'SYNTH',
  size: '1.25',
  entry: '10',
  unrealized_pnl: null,
  liquidation: '5',
}

it('requires an explicit empty position list from every configured venue to report no positions', () => {
  const { rerender } = render(<Accounts accounts={undefined} />)
  expect(screen.getByText('账户快照不可用')).toBeTruthy()
  rerender(<Accounts accounts={{ A: { state: 'unconfigured' } }} />)
  expect(screen.getByText('未配置账户监控')).toBeTruthy()
  for (const state of ['waiting', 'error', 'ready'] as const) {
    rerender(<Accounts accounts={{ A: { state: 'ready', positions: [] }, B: { state } }} />)
    expect(screen.getByText('账户数据不完整，无法确认是否有持仓')).toBeTruthy()
  }
  rerender(<Accounts accounts={{ A: { state: 'ready', positions: [] }, B: { state: 'unconfigured' } }} />)
  expect(screen.getByText('已查询账户均无持仓')).toBeTruthy()
})

it('marks partial coverage and distinguishes missing PnL from an explicit zero', () => {
  const observed = '2026-01-01T10:00:00+00:00'
  render(
    <Accounts
      accounts={{
        A: {
          state: 'ready',
          as_of: observed,
          positions: [position, { ...position, symbol: 'ZERO', unrealized_pnl: '0' }],
        },
        B: { state: 'error', consecutive_errors: 3, positions: [{ ...position, symbol: 'STALE' }] },
      }}
    />,
  )
  expect(screen.getByText('账户数据不完整，仅展示已查询到的持仓。')).toBeTruthy()
  expect(screen.getByText(`A · ${dateTime(Date.parse(observed))}`)).toBeTruthy()
  expect(screen.getByText('B · 连续失败 3 次')).toBeTruthy()
  expect(screen.queryByText('STALE')).toBeNull()
  expect(within(screen.getByRole('row', { name: /SYNTH/ })).getByText('—')).toBeTruthy()
  expect(within(screen.getByRole('row', { name: /ZERO/ })).getByText('$0.00')).toBeTruthy()
})
