import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeAll, describe, expect, it } from 'vitest'
import type { LiveUnit, Service, StatusResp } from '../types'
import { StatusBar } from './StatusBar'

const LIVE_UNITS: LiveUnit[] = [
  { unit: 'aleph-tx-live', label: '实盘策略' },
  { unit: 'aleph-tx-arcus-xyz', label: 'Arcus-XYZ 套利' },
  { unit: 'aleph-tx-arcus-core-mu', label: 'Arcus-Core MU 策略' },
  { unit: 'aleph-tx-xyz-lighter', label: 'XYZ-Lighter 套利策略' },
]

function statusWith(activeUnits: string[]): StatusResp {
  const services: Record<string, Service> = {
    'aleph-tx-feeder': { ActiveState: 'active', SubState: 'running' },
    'aleph-tx-monitor': { ActiveState: 'active', SubState: 'running' },
  }
  for (const { unit } of LIVE_UNITS) {
    services[unit] = {
      ActiveState: activeUnits.includes(unit) ? 'active' : 'inactive',
      SubState: activeUnits.includes(unit) ? 'running' : 'dead',
    }
  }
  return {
    host: 'test-host',
    checked_at: '2026-12-09T00:00:00+00:00',
    release: { id: 'test' },
    services,
    markets: [],
    accounts: {},
    control_enabled: true,
    live_units: LIVE_UNITS,
  }
}

function renderStatusBar(status: StatusResp) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  render(
    <QueryClientProvider client={client}>
      <StatusBar status={status} error={null} updatedAt={0} sessionStarted={null} sessionStopped={null} />
    </QueryClientProvider>,
  )
}

const stopButton = () => screen.getByRole('button', { name: /紧急停止/ }) as HTMLButtonElement

function openDialog(this: HTMLDialogElement) {
  this.open = true
}

function closeDialog(this: HTMLDialogElement) {
  this.open = false
}

beforeAll(() => {
  // jsdom has no modal dialog implementation; the component only needs open/close.
  const proto = HTMLDialogElement.prototype as unknown as {
    showModal: (this: HTMLDialogElement) => void
    close: (this: HTMLDialogElement) => void
  }
  proto.showModal = openDialog
  proto.close = closeDialog
})

afterEach(() => {
  cleanup()
})

describe('emergency stop gating', () => {
  it.each(LIVE_UNITS.map((u) => u.unit))('enables the stop button when only %s is active', (unit) => {
    renderStatusBar(statusWith([unit]))
    expect(stopButton().disabled).toBe(false)
  })

  it('disables the stop button when no live unit is active', () => {
    renderStatusBar(statusWith([]))
    expect(stopButton().disabled).toBe(true)
  })

  it('names every live unit in the confirmation dialog', () => {
    renderStatusBar(statusWith(['aleph-tx-arcus-core-mu']))
    fireEvent.click(stopButton())
    const text = document.querySelector('dialog')?.textContent ?? ''
    expect(text).toContain('systemctl stop --no-block')
    for (const { unit } of LIVE_UNITS) expect(text).toContain(unit)
  })
})
