import { cleanup, render, screen, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { CoverageResp } from '../types'
import { CoverageHeatmap } from './CoverageHeatmap'

afterEach(cleanup)

const VALID_COVERAGE: CoverageResp = {
  scope: 'selection_dev_only',
  sealed_holdout_excluded: true,
  available: true,
  generated_at: '2026-12-12T04:00:00Z',
  rows: [
    {
      window: 'w35',
      venue: 'lighter',
      stream: 'bbo_quotes',
      coverage_pct: 99.6,
      gap_count: 1,
      max_gap_ms: 850,
      row_count: 142000,
      status: 'healthy',
    },
    {
      window: 'w36',
      venue: 'lighter',
      stream: 'bbo_quotes',
      coverage_pct: 97.4,
      gap_count: 4,
      max_gap_ms: 3400,
      row_count: 130500,
      status: 'degraded',
    },
    {
      window: 'w35',
      venue: 'hyperliquid',
      stream: 'bbo_quotes',
      coverage_pct: 88.2,
      gap_count: 12,
      max_gap_ms: 19500,
      row_count: 98000,
      status: 'missing',
    },
  ],
}

describe('CoverageHeatmap', () => {
  it('renders Venue x Window matrix with color-coded statuses, scope badge, and cell/hover stats', () => {
    render(<CoverageHeatmap data={VALID_COVERAGE} />)

    expect(screen.getByTestId('coverage-scope-badge').textContent).toBe(
      'selection_dev ONLY · W41–W43 SEALED',
    )

    const healthyCell = screen.getByTestId('coverage-cell-lighter-bbo_quotes-w35')
    expect(healthyCell.getAttribute('data-status')).toBe('healthy')
    expect(healthyCell.className).toContain('emerald')
    expect(healthyCell.textContent).toContain('99.6%')
    expect(healthyCell.textContent).toContain('1g · 850ms')
    expect(healthyCell.getAttribute('title')).toContain('max_gap_ms: 850ms')
    expect(healthyCell.getAttribute('title')).toContain('gaps: 1')

    const degradedCell = screen.getByTestId('coverage-cell-lighter-bbo_quotes-w36')
    expect(degradedCell.getAttribute('data-status')).toBe('degraded')
    expect(degradedCell.className).toContain('amber')
    expect(degradedCell.textContent).toContain('97.4%')
    expect(degradedCell.textContent).toContain('4g · 3.4s')

    const missingCell = screen.getByTestId('coverage-cell-hyperliquid-bbo_quotes-w35')
    expect(missingCell.getAttribute('data-status')).toBe('missing')
    expect(missingCell.className).toContain('rose')
    expect(missingCell.textContent).toContain('88.2%')
    expect(missingCell.textContent).toContain('12g · 19.5s')

    // Missing window for hyperliquid w36 renders dash cell cleanly.
    const emptyCrossCell = screen.getByTestId('coverage-cell-hyperliquid-bbo_quotes-w36')
    expect(emptyCrossCell.textContent).toBe('—')
  })

  it('filters and blocks synthetic w41/w43/holdout/sealed rows via frontend defense-in-depth', () => {
    const poisoned: CoverageResp = {
      scope: 'selection_dev_only',
      sealed_holdout_excluded: true,
      available: true,
      rows: [
        ...VALID_COVERAGE.rows,
        {
          window: 'w41',
          venue: 'lighter',
          stream: 'bbo_quotes',
          coverage_pct: 99.9,
          gap_count: 0,
          max_gap_ms: 0,
          row_count: 200000,
          status: 'healthy',
        },
        {
          window: 'holdout_vault_w43',
          venue: 'lighter',
          stream: 'bbo_quotes',
          coverage_pct: 99.8,
          gap_count: 0,
          max_gap_ms: 0,
          row_count: 200000,
          status: 'healthy',
        },
        {
          window: 'sealed_eval',
          venue: 'binance',
          stream: 'bbo_quotes',
          coverage_pct: 100.0,
          gap_count: 0,
          max_gap_ms: 0,
          row_count: 200000,
          status: 'healthy',
        },
      ],
    }

    render(<CoverageHeatmap data={poisoned} />)

    expect(screen.getByTestId('coverage-guard-alert').textContent).toContain('3')

    const table = screen.getByTestId('coverage-heatmap-table')
    expect(within(table).queryByText(/w41/i)).toBeNull()
    expect(within(table).queryByText(/holdout/i)).toBeNull()
    expect(within(table).queryByText(/sealed/i)).toBeNull()
    expect(screen.queryByTestId('coverage-cell-lighter-bbo_quotes-w41')).toBeNull()
    expect(screen.queryByTestId('coverage-cell-binance-bbo_quotes-sealed_eval')).toBeNull()

    // Legitimate selection_dev rows still render intact.
    expect(screen.getByTestId('coverage-cell-lighter-bbo_quotes-w35')).toBeTruthy()
  })

  it('fails closed when sealed_holdout_excluded is false', () => {
    render(
      <CoverageHeatmap
        data={{
          ...VALID_COVERAGE,
          sealed_holdout_excluded: false,
        }}
      />,
    )

    expect(screen.queryByTestId('coverage-heatmap-table')).toBeNull()
    expect(screen.queryByTestId('coverage-scope-badge')).toBeNull()
    expect(screen.getByTestId('coverage-scope-rejected').textContent).toBe('SCOPE REJECTED')
    expect(screen.queryByText(/2026-12-12T04:00:00Z/)).toBeNull()
    expect(screen.getByTestId('coverage-guard-alert')).toBeTruthy()
    expect(screen.getByTestId('coverage-empty-state').textContent).toContain('拒绝渲染')
  })

  it('fails closed on null/malformed rows and separator-obfuscated holdout tokens (w_41, window-43, hold_out)', () => {
    const malicious = {
      scope: 'selection_dev_only',
      sealed_holdout_excluded: true,
      available: true,
      rows: [
        ...VALID_COVERAGE.rows,
        null,
        { window: 41, venue: 'lighter', stream: 'bbo_quotes', coverage_pct: 99, gap_count: 0, max_gap_ms: 0, row_count: 1, status: 'healthy' },
        { window: 'w_41', venue: 'lighter', stream: 'bbo_quotes', coverage_pct: 99, gap_count: 0, max_gap_ms: 0, row_count: 1, status: 'healthy' },
        { window: 'window-43', venue: 'lighter', stream: 'bbo_quotes', coverage_pct: 99, gap_count: 0, max_gap_ms: 0, row_count: 1, status: 'healthy' },
        { window: 'hold_out_eval', venue: 'lighter', stream: 'bbo_quotes', coverage_pct: 99, gap_count: 0, max_gap_ms: 0, row_count: 1, status: 'healthy' },
        { window: '   ', venue: 'lighter', stream: 'bbo_quotes', coverage_pct: 99, gap_count: 0, max_gap_ms: 0, row_count: 1, status: 'healthy' },
      ],
    } as unknown as CoverageResp

    render(<CoverageHeatmap data={malicious} />)
    expect(screen.getByTestId('coverage-guard-alert').textContent).toContain('6')
    const table = screen.getByTestId('coverage-heatmap-table')
    expect(within(table).queryByText(/w_41|window-43|hold_out/i)).toBeNull()
    expect(screen.getByTestId('coverage-cell-lighter-bbo_quotes-w35')).toBeTruthy()
  })

  it('renders graceful empty state when available is false or rows is empty', () => {
    const { rerender } = render(
      <CoverageHeatmap
        data={{
          scope: 'selection_dev_only',
          sealed_holdout_excluded: true,
          available: false,
          rows: [],
        }}
      />,
    )
    expect(screen.getByTestId('coverage-empty-state')).toBeTruthy()
    expect(screen.queryByTestId('coverage-heatmap-table')).toBeNull()

    rerender(
      <CoverageHeatmap
        data={{
          scope: 'selection_dev_only',
          sealed_holdout_excluded: true,
          available: true,
          rows: [],
        }}
      />,
    )
    expect(screen.getByTestId('coverage-empty-state')).toBeTruthy()
  })
})
