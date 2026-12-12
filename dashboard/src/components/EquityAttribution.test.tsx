import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { EquityAttribution as EquityAttributionData } from '../types'
import { EquityAttribution } from './EquityAttribution'

afterEach(cleanup)

const ALIGNED_ATTR: EquityAttributionData = {
  equity_change_usd: 12.5,
  realized_pnl_usd: 10.0,
  unrealized_pnl_usd: 3.5,
  fees_usd: -1.0,
  funding_usd: null,
  transfers_usd: null,
  explained_pnl_usd: 12.5,
  unexplained_drift_usd: 0.0,
  drift_flag: 'ok',
}

describe('EquityAttribution', () => {
  it('renders nothing when attribution is null or undefined', () => {
    const { container, rerender } = render(<EquityAttribution attribution={null} />)
    expect(container.firstChild).toBeNull()

    rerender(<EquityAttribution attribution={undefined} />)
    expect(container.firstChild).toBeNull()
  })

  it('renders ALIGNED emerald badge and all breakdown metrics with dash for null fields', () => {
    render(<EquityAttribution attribution={ALIGNED_ATTR} />)

    const status = screen.getByTestId('equity-attribution-status')
    expect(status.textContent).toBe('ALIGNED')
    expect(status.className).toContain('emerald')

    expect(screen.getByTestId('attr-equity_change').textContent).toContain('Equity Δ')
    expect(screen.getByTestId('attr-equity_change').textContent).toContain('+$12.50')
    expect(screen.getByTestId('attr-realized').textContent).toContain('+$10.00')
    expect(screen.getByTestId('attr-unrealized').textContent).toContain('+$3.50')
    expect(screen.getByTestId('attr-fees').textContent).toContain('-$1.00')
    expect(screen.getByTestId('attr-funding').textContent).toContain('—')
    expect(screen.getByTestId('attr-transfers').textContent).toContain('—')
    expect(screen.getByTestId('attr-explained').textContent).toContain('+$12.50')
    expect(screen.getByTestId('attr-drift').textContent).toContain('$0.00')
  })

  it('renders DRIFT WARNING badge and highlights unexplained drift when transfer_or_funding_drift is flagged', () => {
    render(
      <EquityAttribution
        attribution={{
          ...ALIGNED_ATTR,
          equity_change_usd: 512.5,
          funding_usd: -0.25,
          transfers_usd: 0.0,
          explained_pnl_usd: 12.25,
          unexplained_drift_usd: 500.25,
          drift_flag: 'transfer_or_funding_drift',
        }}
      />,
    )

    const status = screen.getByTestId('equity-attribution-status')
    expect(status.textContent).toBe('DRIFT WARNING')
    expect(status.className).toContain('amber')
    expect(screen.getByTestId('attr-funding').textContent).toContain('-$0.25')
    expect(screen.getByTestId('attr-transfers').textContent).toContain('$0.00')
    expect(screen.getByTestId('attr-drift').textContent).toContain('+$500.25')
  })

  it('renders INCOMPLETE zinc badge when explained_pnl_usd and drift are null', () => {
    render(
      <EquityAttribution
        attribution={{
          equity_change_usd: -4.2,
          realized_pnl_usd: null,
          unrealized_pnl_usd: null,
          fees_usd: null,
          funding_usd: null,
          transfers_usd: null,
          explained_pnl_usd: null,
          unexplained_drift_usd: null,
          drift_flag: 'incomplete',
        }}
      />,
    )

    const status = screen.getByTestId('equity-attribution-status')
    expect(status.textContent).toBe('INCOMPLETE')
    expect(status.className).toContain('zinc')
    expect(screen.getByTestId('attr-equity_change').textContent).toContain('-$4.20')
    expect(screen.getByTestId('attr-explained').textContent).toContain('—')
    expect(screen.getByTestId('attr-drift').textContent).toContain('—')
  })

  it('guards prototype-key drift_flag and non-finite metric values without crashing', () => {
    const malformed = {
      ...ALIGNED_ATTR,
      equity_change_usd: Number.NaN,
      realized_pnl_usd: Number.POSITIVE_INFINITY,
      drift_flag: 'toString',
    } as unknown as EquityAttributionData

    render(<EquityAttribution attribution={malformed} />)
    const status = screen.getByTestId('equity-attribution-status')
    expect(status.textContent).toBe('INCOMPLETE')
    expect(screen.getByTestId('attr-equity_change').textContent).toContain('—')
    expect(screen.getByTestId('attr-realized').textContent).toContain('—')
  })
})
