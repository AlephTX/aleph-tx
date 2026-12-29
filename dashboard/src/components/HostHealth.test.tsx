import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import type { FlywheelStatus, StatusResp, SummaryResp } from '../types'
import { HostHealth } from './HostHealth'
import { Risk } from './Kpis'
import { StatusBar } from './StatusBar'

afterEach(cleanup)

const SAMPLE_STATUS: StatusResp = {
  host: 'oasis-tokyo',
  checked_at: '2026-12-12T00:00:00Z',
  release: { id: '20261212-abcdef012345' },
  services: {
    'aleph-tx-feeder': { ActiveState: 'active', SubState: 'running' },
    'aleph-tx-monitor': { ActiveState: 'active', SubState: 'running' },
  },
  markets: [],
  accounts: {},
  disk: {
    state: 'ok',
    path: '/var/lib/aleph-tx-captures',
    free_gib: 84.25,
    total_gib: 200.0,
    used_pct: 57.9,
  },
  clock: {
    state: 'ok',
    offset_s: 0.00012,
    root_delay_s: 0.002,
    root_dispersion_s: 0.0005,
    leap_status: 'Normal',
    synchronized: true,
    worst_case_utc_bound_s: 0.00162,
    worst_case_utc_bound_ms: 1.62,
  },
  cpu_stat: {
    state: 'ok',
    path: '/sys/fs/cgroup/system.slice/cpu.stat',
    nr_throttled: 3,
    throttled_usec: 18_500,
    throttled_ms: 18.5,
    nr_periods: 4000,
    usage_usec: 12_340_000,
  },
  flywheel: {
    capture_dir: '/var/lib/aleph-tx-captures',
    backoff_active: true,
    retry_not_before_utc: '2026-12-12T02:00:00Z',
    journal_state: 'ok',
    upload_failure_count: 1,
    seal_failure_count: 1,
    drive_rate_limit_count: 2,
    drive_deferred_count: 4,
    progress: {
      active: [
        {
          scope: 'bulk',
          lane: 'bulk',
          capture: 'tokyo-bulk-20261212T000000Z-w49.ndjson.gz',
          phase: 'upload',
          artifact: 'archive',
          stage_started_at: 1_796_524_900,
          last_progress_at: 1_796_525_000,
          bytes_done: 50_000_000,
          bytes_total: 100_000_000,
        },
      ],
      unavailable: [],
      queue: {
        pending_count: 2,
        oldest: { capture: 'tokyo-crypto-20261212T000000Z-w49.ndjson.gz', closed_at: 1_796_524_500 },
        rejected_count: 1,
        rejected_bytes: 2 * 1024 * 1024,
        rejected: [
          {
            lane: 'rwa',
            capture: 'tokyo-rwa-20261212T000000Z-w49.ndjson.gz',
            bytes: 2 * 1024 * 1024,
            reason: 'corrupt_gzip',
          },
        ],
        unavailable: [],
      },
      quarantine: {
        file_count: 1,
        total_bytes: 1024 * 1024,
        unavailable: false,
      },
    },
  },
  control_enabled: false,
}

function makeSummary(defenseRegime: string | null, volumeQuotaRemaining: number | null): SummaryResp {
  return {
    session: {
      session_id: 's-1',
      network: 'mainnet',
      exchange: 'Lighter',
      symbol: 'ETH',
      market_id: 0,
      account: 42,
      hedge_account: null,
      started_ms: 1000,
      last_ms: 2000,
      stopped_ms: null,
      position: 0,
      avg_cost: null,
      realized: 0,
      fees: 0,
      volume: 1000,
      fills: 2,
      buy_volume: 500,
      sell_volume: 500,
      stream_lost: 0,
      rejected: 0,
      unrealized: 0,
      net_pnl: 0,
      total_pnl: 0,
      equity_change: 0,
      open_orders: 0,
      hedge_position: null,
      hedge_avg_cost: null,
      hedge_realized: null,
      hedge_fees: null,
      hedge_volume: null,
      hedge_fills: null,
      hedge_unrealized: null,
      hedge_net_pnl: null,
      hedge_total_pnl: null,
      combined_pnl: null,
    },
    snapshot: {
      equity: 1000,
      session_start_equity: 1000,
      available_balance: 950,
      margin_usage: 0.05,
      exchange_position: 0,
      quote_position: 0,
      confirmed_position: 0,
      pending_exposure: 0,
      worst_case_long: 0.1,
      worst_case_short: -0.1,
      mid: 3000,
      spread_bps: 1.5,
      adverse_selection: 0.1,
      trade_cash_flow: 0,
      total_fees: 0,
      fill_count: 2,
      orders_placed: 10,
      orders_rejected: 0,
      active_orders: 2,
      dropped: 0,
      defense_regime: defenseRegime,
      volume_quota_remaining: volumeQuotaRemaining,
    },
    windows: {
      today: { fills: 0, volume: 0, realized: 0, fees: 0, rebates: 0, buy_volume: 0, sell_volume: 0, winning: 0, losing: 0, net_pnl: 0, win_rate: null, net_bps: null },
      '24h': { fills: 0, volume: 0, realized: 0, fees: 0, rebates: 0, buy_volume: 0, sell_volume: 0, winning: 0, losing: 0, net_pnl: 0, win_rate: null, net_bps: null },
      '7d': { fills: 0, volume: 0, realized: 0, fees: 0, rebates: 0, buy_volume: 0, sell_volume: 0, winning: 0, losing: 0, net_pnl: 0, win_rate: null, net_bps: null },
      all: { fills: 0, volume: 0, realized: 0, fees: 0, rebates: 0, buy_volume: 0, sell_volume: 0, winning: 0, losing: 0, net_pnl: 0, win_rate: null, net_bps: null },
    },
  }
}

describe('HostHealth, StatusBar telemetry, and Risk defense/quota rendering', () => {
  it('uses monitor severity even when the rounded free space appears sufficient', () => {
    const disk = { path: '/synthetic', free_gib: 41, free_bytes: 41 * 2 ** 30 - 1 }
    const { rerender } = render(<HostHealth disk={{ ...disk, severity: 'warning' }} />)
    expect(screen.getByText('空间偏低 · 41.00 GiB 可用')).toBeTruthy()
    rerender(<HostHealth disk={{ ...disk, severity: 'ok' }} />)
    expect(screen.getByText('41.00 GiB 可用').className).toContain('text-up')
    rerender(<HostHealth disk={{ path: '/synthetic', free_gib: 3, severity: 'critical' }} />)
    expect(screen.getByText('空间告急 · 3.00 GiB 可用')).toBeTruthy()
    rerender(<HostHealth disk={disk} />)
    expect(screen.getByText('41.00 GiB 可用').className).toContain('text-muted')
  })

  it('keeps incomplete archive probes distinct from healthy and idle states', () => {
    const progress = {
      active: [],
      unavailable: [],
      queue: { pending_count: 0, oldest: null, rejected_count: 0, rejected_bytes: 0, rejected: [], unavailable: [] },
      quarantine: { file_count: 0, total_bytes: 0, unavailable: false },
    }
    const healthy: FlywheelStatus = {
      backoff_active: false, journal_state: 'ok', upload_failure_count: 0, progress,
    }
    const { rerender } = render(<HostHealth flywheel={healthy} />)
    expect(screen.getByText('正常')).toBeTruthy()
    rerender(<HostHealth flywheel={{ ...healthy, journal_state: 'no_summary' }} />)
    expect(screen.queryByText('正常')).toBeNull()
    expect(screen.getByText(/日志计数来自缓存/)).toBeTruthy()
    rerender(<HostHealth flywheel={{ ...healthy, backoff_active: null, backoff_state: 'unavailable' }} />)
    expect(screen.getByText('退避记录无法核实')).toBeTruthy()
    expect(screen.queryByText('正常')).toBeNull()
    for (const partial of [
      undefined,
      { ...progress, unavailable: ['root'] },
      { ...progress, queue: { ...progress.queue, unavailable: ['bulk'] } },
    ]) {
      rerender(<HostHealth flywheel={{ ...healthy, progress: partial }} />)
      expect(screen.queryByText('正常')).toBeNull()
      expect(screen.getByTestId('flywheel-lane-bulk').textContent).toContain('探针不可用')
    }
  })

  it('renders clock, cpu_stat, disk, and per-lane flywheel metrics in HostHealth', () => {
    render(
      <HostHealth
        clock={SAMPLE_STATUS.clock}
        cpuStat={SAMPLE_STATUS.cpu_stat}
        disk={SAMPLE_STATUS.disk}
        flywheel={SAMPLE_STATUS.flywheel}
      />,
    )

    expect(screen.getByTestId('host-health-clock').textContent).toContain('+0.120 ms')
    expect(screen.getByTestId('host-health-clock').textContent).toContain('1.62 ms')
    expect(screen.getByTestId('host-health-cpu').textContent).toContain('18.50 ms')
    expect(screen.getByTestId('host-health-cpu').textContent).toContain('4,000')
    expect(screen.getByTestId('host-health-disk').textContent).toContain('/var/lib/aleph-tx-captures')
    expect(screen.getByTestId('host-health-disk').textContent).toContain('84.25 / 200.00 GiB')
    expect(screen.getByTestId('flywheel-lane-bulk').textContent).toContain('上传 50%')
    expect(screen.getByTestId('flywheel-lane-crypto').textContent).toContain('空闲')
    expect(screen.getByTestId('flywheel-lane-rwa').textContent).toContain('封存失败 1')
  })

  it('surfaces clock and cpu_stat badges in StatusBar', () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <StatusBar
          status={SAMPLE_STATUS}
          error={null}
          updatedAt={Date.now()}
          sessionStarted={null}
          sessionStopped={null}
        />
      </QueryClientProvider>,
    )
    const strip = screen.getByTestId('statusbar-host-telemetry')
    expect(strip.textContent).toContain('+0.12ms')
    expect(strip.textContent).toContain('CPU 节流 3次 (18.5ms)')
  })

  it('renders raw defense_regime and volume_quota_remaining in Risk card', () => {
    const { rerender } = render(<Risk summary={makeSummary('reduce_only', 180)} />)
    expect(screen.getByTestId('risk-defense-badges').textContent).toContain('reduce_only')
    expect(screen.getByTestId('risk-defense-badges').textContent).toContain('180')
    expect(screen.getByText('Lighter 剩余额度')).toBeTruthy()
    expect(screen.getByText('180')).toBeTruthy()

    rerender(<Risk summary={makeSummary('halt', 25)} />)
    expect(screen.getByTestId('risk-defense-badges').textContent).toContain('halt')
    expect(screen.getByTestId('risk-defense-badges').textContent).toContain('25')
  })

  it('does not mask seal_failure_count behind rejected_count=0, surfaces quarantine.unavailable, and guards non-finite numbers', () => {
    render(
      <HostHealth
        clock={{
          state: 'ok',
          offset_s: Number.NaN,
          worst_case_utc_bound_ms: Number.POSITIVE_INFINITY,
          synchronized: true,
        }}
        cpuStat={SAMPLE_STATUS.cpu_stat}
        disk={SAMPLE_STATUS.disk}
        flywheel={{
          backoff_active: false,
          journal_state: 'ok',
          upload_failure_count: 0,
          seal_failure_count: 2,
          drive_rate_limit_count: 0,
          drive_deferred_count: 0,
          progress: {
            active: [],
            unavailable: [],
            queue: {
              pending_count: 1,
              oldest: null,
              rejected_count: 0,
              rejected_bytes: 0,
              rejected: [],
              unavailable: [],
            },
            quarantine: {
              file_count: 0,
              total_bytes: 0,
              unavailable: true,
            },
          },
        }}
      />,
    )

    const clockBox = screen.getByTestId('host-health-clock')
    expect(clockBox.textContent).not.toContain('Infinity')
    expect(clockBox.textContent).not.toContain('NaN')

    const fwBox = screen.getByTestId('host-health-flywheel')
    expect(fwBox.textContent).toContain('存在异常')
    expect(fwBox.textContent).toContain('0 / 2 / 0')
    expect(fwBox.textContent).toContain('1 份 / 不可用')
    expect(fwBox.textContent).not.toContain('0 (0 B)')

    cleanup()

    // Quarantine unavailable alone (with zero failures and no backoff) elevates flywheel badge to warn / 探针不可用.
    render(
      <HostHealth
        clock={SAMPLE_STATUS.clock}
        cpuStat={SAMPLE_STATUS.cpu_stat}
        disk={SAMPLE_STATUS.disk}
        flywheel={{
          backoff_active: false,
          journal_state: 'ok',
          upload_failure_count: 0,
          seal_failure_count: 0,
          drive_rate_limit_count: 0,
          drive_deferred_count: 0,
          progress: {
            active: [],
            unavailable: [],
            queue: {
              pending_count: 0,
              oldest: null,
              rejected_count: 0,
              rejected_bytes: 0,
              rejected: [],
              unavailable: [],
            },
            quarantine: {
              file_count: 0,
              total_bytes: 0,
              unavailable: true,
            },
          },
        }}
      />,
    )
    const fwUnavailBox = screen.getByTestId('host-health-flywheel')
    expect(fwUnavailBox.textContent).toContain('探针不可用')
    expect(fwUnavailBox.textContent).toContain('0 份 / 不可用')
    expect(fwUnavailBox.innerHTML).toContain('text-warn')

    cleanup()

    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
    render(
      <QueryClientProvider client={client}>
        <StatusBar
          status={{
            ...SAMPLE_STATUS,
            cpu_stat: {
              state: 'ok',
              path: '/sys/fs/cgroup/cpu.stat',
              nr_throttled: 2,
              throttled_ms: Number.NaN,
            },
          }}
          error={null}
          updatedAt={Date.now()}
          sessionStarted={null}
          sessionStopped={null}
        />
      </QueryClientProvider>,
    )
    const strip = screen.getByTestId('statusbar-host-telemetry')
    expect(strip.textContent).toContain('CPU 节流 2次 (—ms)')
    expect(strip.textContent).not.toContain('NaN')
    expect(strip.innerHTML).toContain('throttled_ms=—')
  })
})
