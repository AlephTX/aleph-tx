import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { api } from '../api'
import { liveUnitsOf } from '../queries'
import { Logs } from './Logs'

afterEach(() => {
  cleanup()
  vi.restoreAllMocks()
})

it('polls logs only in the active panel and preserves the filter when hidden', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const logs = vi.spyOn(api, 'logs').mockResolvedValue({ logs: [] })
  const panel = (active: boolean, units = liveUnitsOf()) => (
    <QueryClientProvider client={client}><Logs active={active} liveUnits={units} /></QueryClientProvider>
  )
  const { rerender } = render(panel(false))
  expect(logs).not.toHaveBeenCalled()
  rerender(panel(true))
  await waitFor(() => expect(logs).toHaveBeenCalled())
  fireEvent.change(screen.getByLabelText('过滤服务日志'), { target: { value: 'quote' } })
  rerender(panel(false))
  expect(client.getQueryCache().find({ queryKey: ['logs', 'aleph-tx-live'] })?.isActive()).toBe(false)
  rerender(panel(true))
  expect(screen.getByDisplayValue('quote')).toBeTruthy()
  rerender(panel(true, [{ unit: 'aleph-tx-pair-basis', label: '基差' }]))
  await waitFor(() => expect(logs).toHaveBeenCalledWith('aleph-tx-pair-basis', 300))
  expect(screen.getByRole('button', { name: '基差' }).getAttribute('aria-pressed')).toBe('true')
})
