// Pure strategy telemetry analytics aligned with deploy/oasis/alerts.py and
// deploy/oasis/telemetry_store.py. Unknown telemetry stays null/unknown and is
// never coerced to zero; each session is evaluated independently.

import type { BadgeTone } from './components/ui'
import type { HaltState, Market, Session, Snapshot } from './types'

const EPS = 1e-12
const DAY_MS = 86_400_000
const BASIS_EQUITY_FRESH_MS = 120_000
export const DAILY_LOSS_WARN_FRACTION = 0.6
export const DAILY_LOSS_CRITICAL_FRACTION = 0.9

export function primaryVenueLabel(sessionId?: string, exchange?: string | null): string {
  if (!sessionId) return '全场所'
  if (exchange === 'pair_basis') return 'Pair Basis'
  if (exchange === 'pair_basis_portfolio') return 'Pair Basis 组合'
  if (exchange === 'arcus_xyz_portfolio') return 'Arcus × XYZ 组合'
  if (exchange === 'arcus_xyz_basis' || exchange === 'arcus_lighter_basis') return 'Arcus'
  if (exchange === 'entropy_lighter_basis') return 'Entropy'
  if (exchange === 'trade_xyz_lighter_basis') return 'TradeXYZ'
  if (exchange === 'lighter' || exchange?.startsWith('lighter_')) return 'Lighter'
  return exchange || '主场所'
}

export type SessionState = 'active' | 'stopped' | 'unconfirmed'

export interface ServerClockAnchor {
  serverMs: number | null | undefined
  updatedAt: number
  error?: unknown
}

/**
 * Align browser wall time to the VPS server clock domain using the freshest
 * healthy monitor response timestamp plus local elapsed monotonic/wall delta.
 * Eliminates false `last_ms > now` (`unconfirmed`) flips under browser-vs-VPS
 * clock skew or REST RTT jitter while keeping strict `last <= now` tamper checks.
 */
export function resolveServerNow(browserNow: number, anchors: readonly ServerClockAnchor[]): number {
  let best: number | null = null
  for (const anchor of anchors) {
    if (anchor.error) continue
    const srv = anchor.serverMs
    if (srv == null || !Number.isFinite(srv) || srv <= 0) continue
    if (!Number.isFinite(anchor.updatedAt) || anchor.updatedAt <= 0) continue
    const projected = srv + Math.max(0, browserNow - anchor.updatedAt)
    if (best === null || projected > best) best = projected
  }
  return best ?? browserNow
}

/** A missing end marker alone cannot establish that a runner is still active. */
export function sessionState(
  session: Pick<Session, 'last_ms' | 'stopped_ms'>,
  now: number,
): SessionState {
  if (session.stopped_ms != null) return 'stopped'
  const last = session.last_ms
  // SNAPSHOT_STALE_MS in deploy/oasis/alerts.py
  return last != null && last <= now && now - last <= 60_000 ? 'active' : 'unconfirmed'
}

export function sessionDuration(s: Pick<Session, 'started_ms' | 'last_ms' | 'stopped_ms'>): number | null {
  const end = s.stopped_ms ?? s.last_ms
  return s.started_ms !== null && end !== null && end >= s.started_ms ? end - s.started_ms : null
}

export function isPortfolio(exchange: Session['exchange'] | undefined): boolean {
  return exchange === 'pair_basis_portfolio' || exchange === 'arcus_xyz_portfolio'
}

export function hasBasisActivity(exchange: Session['exchange'] | undefined): boolean {
  return exchange === 'pair_basis' || isPortfolio(exchange)
}

export function isShadow(exchange?: string | null): boolean {
  const name = exchange?.trim().toLowerCase()
  return name === 'lighter_shadow' || name === 'lighter_robinhood_shadow'
}

export function isTestnet(network?: string | null): boolean {
  return network?.trim().toLowerCase() === 'testnet'
}

/** Fall back to known writer capabilities during a rolling monitor upgrade. */
export function executionSource(session: Session): NonNullable<Session['execution_source']> {
  if (isShadow(session.exchange)) return 'shadow'
  if (session.execution_source) return session.execution_source
  if (session.pair_basis_cycles != null) return 'pair_basis_cycles'
  if (session.basis_fill_coverage) return 'basis_fills'
  if (session.exchange === 'arcus_xyz_basis' || session.exchange === 'arcus_xyz_portfolio') return 'hedge_fills'
  if (session.exchange === 'pair_basis_portfolio' || session.exchange?.endsWith('_basis') ||
      session.valuation?.missing.some((key) => key.startsWith('lighter_hedge_fill_ledger'))) return 'snapshots'
  return 'orders'
}

export interface HaltStateMeta {
  state: HaltState | 'legacy'
  tone: BadgeTone
  label: string
}

/** Map explicit M51 3-state `halt_state` (with legacy `defense_regime` fallback). */
export function haltStateMeta(
  haltState: HaltState | string | null | undefined,
  defenseRegime?: string | null,
): HaltStateMeta {
  if (haltState === 'running') {
    return { state: 'running', tone: 'ok', label: 'running (运行中)' }
  }
  if (haltState === 'risk_flatten_allowed') {
    return {
      state: 'risk_flatten_allowed',
      tone: 'warn',
      label: 'risk_flatten_allowed (风控停机·允许平仓)',
    }
  }
  if (haltState === 'uncertain_fail_closed') {
    return {
      state: 'uncertain_fail_closed',
      tone: 'bad',
      label: 'uncertain_fail_closed (不确定停机·禁止自动平仓)',
    }
  }
  if (!defenseRegime) return { state: 'legacy', tone: 'idle', label: '未上报' }
  const normalized = defenseRegime.toLowerCase()
  if (normalized === 'normal') return { state: 'legacy', tone: 'ok', label: 'normal (正常)' }
  if (normalized === 'reduce_only') return { state: 'legacy', tone: 'warn', label: 'reduce_only (仅平仓)' }
  if (normalized === 'halt') return { state: 'legacy', tone: 'bad', label: 'halt (停机保护)' }
  return { state: 'legacy', tone: 'info', label: defenseRegime }
}

export type SessionArchetype = 'hedged' | 'single_leg'

export interface ArchetypeMeta {
  kind: SessionArchetype
  label: string
  shortLabel: string
  tone: BadgeTone
}

/** Structural execution mode observed in session telemetry (never guesses
 * unrecorded off-ledger intent and never merges budgets across sessions). */
export function classifySession(
  s: Partial<Pick<Session, 'exchange' | 'hedge_account' | 'hedge_fills' | 'hedge_position'>> | null | undefined,
): ArchetypeMeta {
  if (isShadow(s?.exchange)) {
    return { kind: 'single_leg', label: '影子观测（模拟）', shortLabel: '影子观测', tone: 'info' }
  }
  if (isPortfolio(s?.exchange)) {
    return { kind: 'hedged', label: '跨场所基差组合', shortLabel: '基差组合', tone: 'info' }
  }
  if (s?.exchange?.endsWith('_basis')) {
    return { kind: 'hedged', label: '跨场所基差策略', shortLabel: '双腿基差', tone: 'info' }
  }
  if (s?.hedge_account || (s?.hedge_fills ?? 0) > 0 || Math.abs(s?.hedge_position ?? 0) > EPS) {
    return {
      kind: 'hedged',
      label: '双腿对冲 (Maker + IOC Hedge)',
      shortLabel: '双腿对冲',
      tone: 'info',
    }
  }
  return {
    kind: 'single_leg',
    label: '单腿做市 / 量化刷量',
    shortLabel: '单腿做市',
    tone: 'idle',
  }
}

export interface SessionEfficiency {
  archetype: ArchetypeMeta
  grossVolume: number | null
  totalFills: number | null
  /** Realized cash PnL net of booked/estimated fees (excludes unrealized & funding). */
  realizedCombinedNet: number | null
  /** Marked total PnL across both legs; null when an open leg lacks a valid mark. */
  markedCombinedPnl: number | null
  /** Combined realized return in bps of gross 2-leg turnover; null when grossVolume == 0. */
  combinedRealizedBps: number | null
  /** Realized net cost in USD per $1M gross turnover (<0 means net realized profit). */
  costUsdPerMillionGross: number | null
  /** Gross turnover achieved per $1 of realized loss; null when profitable or flat. */
  volumePerDollarLoss: number | null
  /** Signed base-asset net exposure (Lighter + hedge when hedged). */
  netExposure: number | null
  isFlat: boolean | null
}

export function sessionEfficiency(s: Session | null | undefined): SessionEfficiency | null {
  if (!s) return null
  const archetype = classifySession(s)
  const hedged = archetype.kind === 'hedged'
  const source = executionSource(s)
  const isCycleSource = source === 'pair_basis_cycles'
  const hasLedger = source === 'orders'
  const cycles = s.pair_basis_cycles
  const hedgeVolume = hedged ? s.hedge_volume : 0
  const hedgeFills = hedged ? s.hedge_fills : 0
  const grossVolume = isCycleSource
    ? (cycles?.gross_volume_usd ?? s.volume)
    : !hasLedger || s.volume == null || hedgeVolume == null
      ? null
      : s.volume + hedgeVolume
  const totalFills = isCycleSource
    ? (cycles?.count ?? s.fills)
    : !hasLedger || s.fills == null || hedgeFills == null
      ? null
      : s.fills + hedgeFills
  const hedgeNet = hedged ? s.hedge_net_pnl : 0
  const realizedCombinedNet = isCycleSource
    ? (cycles != null ? cycles.realized_net_cash_usd : s.net_pnl)
    : !hasLedger || s.net_pnl == null || hedgeNet == null
      ? null
      : s.net_pnl + hedgeNet
  const markedCombinedPnl = isCycleSource
    ? (s.combined_pnl ?? s.total_pnl)
    : !hasLedger
      ? null
      : hedged
        ? s.combined_pnl
        : s.total_pnl
  const returnRate = realizedCombinedNet != null && grossVolume != null && grossVolume > 0
    ? realizedCombinedNet / grossVolume
    : null
  const combinedRealizedBps = returnRate == null ? null : returnRate * 10_000
  const costUsdPerMillionGross = returnRate == null ? null : -returnRate * 1_000_000
  const volumePerDollarLoss =
    realizedCombinedNet != null && realizedCombinedNet < -EPS && grossVolume != null && grossVolume > 0
      ? grossVolume / Math.abs(realizedCombinedNet)
      : null
  const hedgePosition = source === 'shadow' || hasBasisActivity(s.exchange) ? null : hedged ? s.hedge_position : 0
  const netExposure = s.position == null || hedgePosition == null ? null : s.position + hedgePosition
  const isFlat = s.position == null || hedgePosition == null
    ? null
    : Math.abs(s.position) <= EPS && Math.abs(hedgePosition) <= EPS
  return {
    archetype,
    grossVolume,
    totalFills,
    realizedCombinedNet,
    markedCombinedPnl,
    combinedRealizedBps,
    costUsdPerMillionGross,
    volumePerDollarLoss,
    netExposure,
    isFlat,
  }
}

export type DailyLossState = 'active_utc_day' | 'historical_day' | 'unknown'
export type GuardSeverity = 'ok' | 'warn' | 'critical' | 'unknown'

export interface DailyLossBudget {
  state: DailyLossState
  severity: GuardSeverity
  utcDayLabel: string | null
  startEquity: number | null
  currentEquity: number | null
  limitPct: number | null
  budgetUsd: number | null
  drawdownUsd: number | null
  drawdownPct: number | null
  remainingUsd: number | null
  usedFraction: number | null
}

function formatUtcDay(dayStartMs: number): string {
  const d = new Date(dayStartMs)
  const yyyy = d.getUTCFullYear()
  const mm = String(d.getUTCMonth() + 1).padStart(2, '0')
  const dd = String(d.getUTCDate()).padStart(2, '0')
  return `${yyyy}-${mm}-${dd} UTC`
}

/** Evaluates the persisted UTC daily loss guard from strategy snapshots,
 * preserving legacy/unreported baselines as unknown (never 0). */
export function dailyLossBudget(
  snap: Snapshot | null | undefined,
  nowMs: number,
  sessionStopped = false,
): DailyLossBudget {
  const currentUtcDay = nowMs - (nowMs % DAY_MS)
  const pairedTs = snap?.paired_equity_ts_ms
  const usePaired =
    snap?.equity == null &&
    typeof pairedTs === 'number' &&
    Number.isFinite(pairedTs) &&
    pairedTs >= currentUtcDay &&
    nowMs - pairedTs >= 0 &&
    nowMs - pairedTs <= BASIS_EQUITY_FRESH_MS
  const dayStart = usePaired ? snap?.paired_daily_loss_day_start_ms : snap?.daily_loss_day_start_ms
  const start = usePaired ? snap?.paired_daily_loss_start_equity : snap?.daily_loss_start_equity
  const limit = usePaired ? snap?.paired_daily_loss_limit_pct : snap?.daily_loss_limit_pct
  const equity = usePaired ? snap?.paired_equity : snap?.equity

  const hasValidBaseline =
    typeof dayStart === 'number' &&
    Number.isFinite(dayStart) &&
    dayStart > 0 &&
    typeof start === 'number' &&
    Number.isFinite(start) &&
    start > 0 &&
    typeof limit === 'number' &&
    Number.isFinite(limit) &&
    limit > 0 &&
    limit < 1 &&
    typeof equity === 'number' &&
    Number.isFinite(equity)

  if (!hasValidBaseline) {
    return {
      state: 'unknown',
      severity: 'unknown',
      utcDayLabel: null,
      startEquity: null,
      currentEquity: typeof equity === 'number' && Number.isFinite(equity) ? equity : null,
      limitPct: null,
      budgetUsd: null,
      drawdownUsd: null,
      drawdownPct: null,
      remainingUsd: null,
      usedFraction: null,
    }
  }

  const state: DailyLossState =
    !sessionStopped && dayStart === currentUtcDay ? 'active_utc_day' : 'historical_day'
  const budgetUsd = start * limit
  const rawLoss = start - equity
  const drawdownUsd = Math.max(0, rawLoss)
  const drawdownPct = drawdownUsd / start
  const remainingUsd = equity - (start - budgetUsd)
  const usedFraction = budgetUsd > 0 ? Math.max(0, rawLoss / budgetUsd) : null

  let severity: GuardSeverity = 'ok'
  if (equity <= 0 || (usedFraction !== null && usedFraction >= DAILY_LOSS_CRITICAL_FRACTION)) {
    severity = 'critical'
  } else if (usedFraction !== null && usedFraction >= DAILY_LOSS_WARN_FRACTION) {
    severity = 'warn'
  }

  return {
    state,
    severity,
    utcDayLabel: formatUtcDay(dayStart),
    startEquity: start,
    currentEquity: equity,
    limitPct: limit,
    budgetUsd,
    drawdownUsd,
    drawdownPct,
    remainingUsd,
    usedFraction,
  }
}

export interface MarkoutSummary {
  /** True only when markout_ewma_bps is a finite reported number. */
  warm: boolean
  ewmaBps: number | null
  lastDelayMs: number | null
  marked: number | null
  expired: number | null
  overwritten: number | null
  missed: number | null
  totalTracked: number | null
  coverage: number | null
}

/** Summarizes post-fill markout telemetry without turning null/legacy fields into 0. */
export function markoutSummary(snap: Snapshot | null | undefined): MarkoutSummary {
  if (!snap) {
    return {
      warm: false,
      ewmaBps: null,
      lastDelayMs: null,
      marked: null,
      expired: null,
      overwritten: null,
      missed: null,
      totalTracked: null,
      coverage: null,
    }
  }
  const numOrNull = (v: number | null | undefined): number | null =>
    typeof v === 'number' && Number.isFinite(v) ? v : null

  const ewmaBps = numOrNull(snap.markout_ewma_bps)
  const lastDelayMs = numOrNull(snap.markout_last_delay_ms)
  const marked = numOrNull(snap.markout_marked)
  const expired = numOrNull(snap.markout_expired)
  const overwritten = numOrNull(snap.markout_overwritten)
  const missed = numOrNull(snap.markout_missed)

  const countsPresent = marked !== null && expired !== null && overwritten !== null && missed !== null
  const totalTracked = countsPresent ? marked + expired + overwritten + missed : null
  const coverage = totalTracked !== null && totalTracked > 0 && marked !== null ? marked / totalTracked : null

  return {
    warm: ewmaBps !== null,
    ewmaBps,
    lastDelayMs,
    marked,
    expired,
    overwritten,
    missed,
    totalTracked,
    coverage,
  }
}

export interface CrossVenueSpreadRow {
  symbol: string
  reference: string
  comparisons: { venue: string; bps: number | null }[]
}

/** Use a stable reference per configured symbol, even while its quote is stale. */
export function crossVenueSpreads(markets: Market[] | undefined): CrossVenueSpreadRow[] {
  const bySymbol = new Map<string, Map<string, number | null>>()
  for (const { symbol, venue, state, mid } of markets ?? []) {
    const quotes = bySymbol.get(symbol) ?? new Map<string, number | null>()
    quotes.set(venue, state === 'live' && mid != null && Number.isFinite(mid) && mid > 0 ? mid : null)
    bySymbol.set(symbol, quotes)
  }

  const rows: CrossVenueSpreadRow[] = []
  for (const [symbol, quotes] of bySymbol) {
    if (quotes.size < 2) continue
    const reference = quotes.has('Lighter') ? 'Lighter' : [...quotes.keys()].sort()[0]!
    const base = quotes.get(reference)
    quotes.delete(reference)
    const comparisons = Array.from(quotes, ([venue, mid]) => ({
      venue,
      bps: base == null || mid == null ? null : ((mid - base) / base) * 10_000,
    }))
    rows.push({ symbol, reference, comparisons })
  }
  return rows
}
