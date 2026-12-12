// HTTP client for the monitor backend (deploy/oasis/monitor.py).

import type {
  BasisFill,
  BasisFillCoverage,
  CoverageResp,
  Fill,
  HedgeFill,
  LogLine,
  Order,
  PnLResp,
  Session,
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
  summary: (session?: string) => call<SummaryResp>(withQuery('/summary', { session })),
  fills: (limit = 200, before?: number, session?: string) =>
    call<{ fills: Fill[] }>(withQuery('/fills', { limit, before, session })),
  hedgeFills: (limit = 200, before?: number, session?: string) =>
    call<{ fills: HedgeFill[] }>(withQuery('/hedge_fills', { limit, before, session })),
  basisFills: (session: string, limit = 200) =>
    call<{ fills: BasisFill[]; coverage: BasisFillCoverage }>(withQuery('/basis_fills', { session, limit })),
  orders: (status: 'open' | 'all' = 'open', limit = 200, session?: string) =>
    call<{ orders: Order[] }>(withQuery('/orders', { status, limit, session })),
  pnl: (bucket: string, since = 0, session?: string) =>
    call<PnLResp>(withQuery('/pnl', { bucket, since, session })),
  sessions: (limit = 50) => call<{ sessions: Session[] }>(withQuery('/sessions', { limit })),
  logs: (unit: string, lines = 200) => call<{ logs: LogLine[] }>(withQuery('/logs', { unit, lines })),
  coverage: () => call<CoverageResp>('/research/coverage'),
  stopLive: (token: string, expectedUnits: string[], signal?: AbortSignal) =>
    call<StopResp>('/live/stop', {
      method: 'POST',
      headers: { 'X-Aleph-Control': token, 'X-Aleph-Expected-Units': expectedUnits.join(',') },
      signal,
    }),
}
