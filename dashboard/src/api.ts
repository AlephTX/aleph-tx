// HTTP client for the monitor backend (deploy/oasis/monitor.py).

import type {
  AlertsResp,
  BasisFill,
  BasisFillCoverage,
  CoverageResp,
  Fill,
  HedgeFill,
  LogLine,
  Order,
  PnLResp,
  SessionsResp,
  StatusResp,
  StopResp,
  SummaryResp,
} from './types'

export class ApiError extends Error {
  readonly status: number

  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

const REQUEST_TIMEOUT_MS = 10_000

async function call<T>(route: string, init?: RequestInit & { timeoutMs?: number }): Promise<T> {
  const { timeoutMs = REQUEST_TIMEOUT_MS, signal, ...rest } = init ?? {}
  const controller = new AbortController()
  let timedOut = false
  const timer = setTimeout(() => {
    timedOut = true
    controller.abort()
  }, timeoutMs)
  const forward = () => controller.abort()
  if (signal?.aborted) controller.abort()
  else signal?.addEventListener('abort', forward, { once: true })
  try {
    const resp = await fetch(`/api${route}`, {
      ...rest,
      signal: controller.signal,
      headers: { Accept: 'application/json', ...rest.headers },
    })
    if (resp.ok) return (await resp.json()) as T
    const text = await resp.text()
    let message = `HTTP ${resp.status}`
    try {
      const body = JSON.parse(text) as { error?: unknown }
      if (typeof body.error === 'string') message = body.error
    } catch {
      if (text) message = `${message}: ${text.slice(0, 200)}`
    }
    throw new ApiError(resp.status, message)
  } catch (error) {
    if (timedOut) throw new ApiError(0, `请求超时（${timeoutMs / 1000}s）`)
    throw error
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', forward)
  }
}

const qs = (params: Record<string, string | number | undefined>) => {
  const q = new URLSearchParams()
  for (const [k, v] of Object.entries(params)) if (v !== undefined && v !== '') q.set(k, String(v))
  return q.toString()
}

const withQuery = (path: string, params: Record<string, string | number | undefined>) => {
  const query = qs(params)
  return query ? `${path}?${query}` : path
}

export const api = {
  status: () => call<StatusResp>('/status'),
  alerts: () => call<AlertsResp>('/alerts'),
  summary: (session?: string) => call<SummaryResp>(withQuery('/summary', { session })),
  fills: (limit = 200, before?: number, session?: string) =>
    call<{ fills: Fill[] }>(withQuery('/fills', { limit, before, session })),
  hedgeFills: (limit = 200, before?: number, session?: string) =>
    call<{ fills: HedgeFill[] }>(withQuery('/hedge_fills', { limit, before, session })),
  basisFills: async (session: string, limit = 200, beforeOffset?: number) => {
    // The monitor caps responses at 1,000 rows. Ask for one extra so a full
    // final page has no next cursor, even if the live session keeps growing.
    if (!Number.isInteger(limit) || limit < 1 || limit >= 1000) {
      throw new RangeError('基差成交分页大小应为 1 至 999 的整数')
    }
    const { fills, coverage } = await call<{ fills: BasisFill[]; coverage: BasisFillCoverage }>(
      withQuery('/basis_fills', { session, limit: limit + 1, before_offset: beforeOffset }),
    )
    return {
      coverage,
      fills: fills.slice(0, limit),
      nextBeforeOffset: fills.length > limit ? fills[limit - 1]?.offset : undefined,
    }
  },
  orders: (status: 'open' | 'all' = 'open', limit = 200, session?: string) =>
    call<{ orders: Order[] }>(withQuery('/orders', { status, limit, session })),
  pnl: (bucket: string, since = 0, session?: string) =>
    call<PnLResp>(withQuery('/pnl', { bucket, since, session })),
  sessions: (limit = 50) => call<SessionsResp>(withQuery('/sessions', { limit })),
  logs: (unit: string, lines = 200) => call<{ logs: LogLine[] }>(withQuery('/logs', { unit, lines })),
  coverage: () => call<CoverageResp>('/research/coverage'),
  stopLive: (token: string, expectedUnits: string[], signal?: AbortSignal) =>
    call<StopResp>('/live/stop', {
      method: 'POST',
      headers: { 'X-Aleph-Control': token, 'X-Aleph-Expected-Units': expectedUnits.join(',') },
      signal,
    }),
}
