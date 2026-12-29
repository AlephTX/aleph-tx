import { useQuery } from '@tanstack/react-query'
import { api } from './api'
import type { LiveUnit, StatusResp } from './types'

export type Bucket = '1m' | '5m' | '15m' | '1h' | '1d'

const FAST = 3_000
const SLOW = 15_000
export const STATUS_POLL_MS = FAST

export const useStatus = () =>
  useQuery({ queryKey: ['status'], queryFn: api.status, refetchInterval: STATUS_POLL_MS })

export const useAlerts = (enabled: boolean) =>
  useQuery({ queryKey: ['alerts'], queryFn: api.alerts, refetchInterval: SLOW, enabled })

/** Units the emergency stop covered before the backend published `live_units`. */
const LEGACY_LIVE_UNITS: LiveUnit[] = [
  { unit: 'aleph-tx-live', label: '实盘策略' },
  { unit: 'aleph-tx-arcus-xyz', label: 'Arcus-XYZ 套利' },
]

/** The units the emergency stop actually covers, from the server when it reports them. */
export const liveUnitsOf = (status?: StatusResp): LiveUnit[] =>
  status?.live_units ?? LEGACY_LIVE_UNITS

/** A failed, missing, or transitioning service still requires verification. */
export const unconfirmedStopUnits = (units: string[], status?: StatusResp) =>
  units.filter((unit) => status?.services[unit]?.ActiveState !== 'inactive')

export const useStopConfirmation = (units: string[], submittedAt?: number) =>
  useQuery({
    queryKey: ['stop-confirmation', submittedAt, units],
    queryFn: api.status,
    enabled: submittedAt !== undefined,
    refetchInterval: (query) =>
      unconfirmedStopUnits(units, query.state.data).length ? 1_000 : false,
  })

export const useSummary = (session?: string) =>
  useQuery({
    queryKey: ['summary', session],
    queryFn: () => api.summary(session),
    refetchInterval: FAST,
  })

export const useOrders = (
  status: 'open' | 'all' = 'open',
  limit = 200,
  session?: string,
  enabled = true,
) =>
  useQuery({
    queryKey: ['orders', status, limit, session],
    queryFn: () => api.orders(status, limit, session),
    refetchInterval: FAST,
    enabled,
  })

export const useFills = (limit = 150, session?: string, enabled = true) =>
  useQuery({
    queryKey: ['fills', limit, session],
    queryFn: () => api.fills(limit, undefined, session),
    refetchInterval: FAST,
    enabled,
  })

export const useHedgeFills = (limit = 150, session?: string, enabled = true) =>
  useQuery({
    queryKey: ['hedge_fills', limit, session],
    queryFn: () => api.hedgeFills(limit, undefined, session),
    refetchInterval: FAST,
    enabled,
  })

export const useBasisFills = (session: string, beforeOffset?: number) =>
  useQuery({
    queryKey: ['basis_fills', session, beforeOffset],
    queryFn: () => api.basisFills(session, 200, beforeOffset),
    refetchInterval: FAST,
  })

export const useSessions = (limit = 100) =>
  useQuery({
    queryKey: ['sessions', limit],
    queryFn: () => api.sessions(limit),
    refetchInterval: SLOW,
  })

export const usePnl = (bucket: Bucket, since: number, session?: string, enabled = true, network?: string) =>
  useQuery({
    queryKey: ['pnl', bucket, since, session, network],
    queryFn: () => api.pnl(bucket, since, session),
    refetchInterval: SLOW,
    enabled,
  })

export const useLogs = (unit: string, enabled: boolean) =>
  useQuery({
    queryKey: ['logs', unit],
    queryFn: () => api.logs(unit, 300),
    refetchInterval: 5_000,
    enabled,
  })

export const useCoverage = (enabled: boolean) =>
  useQuery({
    queryKey: ['research-coverage'],
    queryFn: api.coverage,
    refetchInterval: 60_000,
    enabled,
  })
