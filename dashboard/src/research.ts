import type { BadgeTone } from './components/ui'

export interface TrackBadge {
  trackId: string
  label: string
  policy: string | null
  tone: BadgeTone
}

export interface RiskSummary {
  totalPnlUsd: number | null
  sortino: number | null
  calmar: number | null
  ulcerIndex: number | null
  maxDrawdownUsd: number | null
  maxDrawdownPct: number | null
  winRate: number | null
  profitFactor: number | null
}

export interface StatisticsSummary {
  hacTStat: number | null
  hacSe: number | null
  longRunVarRatio: number | null
  bootstrapCi95Lower: number | null
  bootstrapCi95Upper: number | null
  bootstrapPValue: number | null
  dsrRaw: number | null
  dsrEffective: number | null
  psrZero: number | null
}

export interface CostSweepRow {
  extraBps: number
  netCashUsd: number | null
  costPerMillionUsd: number | null
}

export interface BreakerAttackEntry {
  attack: string
  name: string
  status: string
  passed: boolean | null
  metrics: Record<string, number | string | boolean | null>
  counterexamples: string[]
}

export interface BreakerSummary {
  verdict: string
  killedAttacks: string[]
  notEvaluatedAttacks: string[]
  counterexamples: string[]
  attacks: BreakerAttackEntry[]
}

export interface NormalizedResearchRun {
  id: string
  schema: string
  trackBadge: TrackBadge
  selectedArm: string
  recommendedStatus: string | null
  splitRole?: string | null
  decisionUnit?: string | null
  coverageSufficient10h?: boolean | null
  killReason: string | null
  observedUtc: string | null
  evidenceSha256: string | null
  windowCount: number | null
  windowIds: string[]
  windowPnlsUsd: number[]
  cumulativeNetCashUsd: number[]
  underwaterPct: number[]
  totalTradedNotionalUsd: number | null
  breakevenExtraBps: number | null
  costRows: CostSweepRow[]
  risk: RiskSummary
  statistics: StatisticsSummary
  breaker: BreakerSummary
}

export interface TrackIsolationSummary {
  trackId: string
  label: string
  tone: BadgeTone
  runCount: number
  passCount: number
  failOrKillCount: number
  totalPnlUsd: number | null
  totalTradedNotionalUsd: number | null
  bestArm: string | null
  worstBreakerVerdict: string
}

type JsonObj = Record<string, unknown>

function isObj(v: unknown): v is JsonObj {
  return typeof v === 'object' && v !== null && !Array.isArray(v)
}

function numOrNull(v: unknown): number | null {
  return typeof v === 'number' && Number.isFinite(v) ? v : null
}

function strOrNull(v: unknown): string | null {
  return typeof v === 'string' && v.trim() !== '' ? v : null
}

function strArray(v: unknown): string[] {
  if (!Array.isArray(v)) return []
  return v.filter((item): item is string => typeof item === 'string')
}

function numArray(v: unknown): number[] {
  if (!Array.isArray(v)) return []
  return v.filter((item): item is number => typeof item === 'number' && Number.isFinite(item))
}

function badgeTone(raw: unknown, trackId: string): BadgeTone {
  if (raw === 'ok' || raw === 'bad' || raw === 'warn' || raw === 'idle' || raw === 'info') {
    return raw
  }
  const lower = trackId.toLowerCase()
  if (lower.includes('track01')) return 'ok'
  if (lower.includes('track02')) return 'info'
  if (lower.includes('track03')) return 'warn'
  return 'idle'
}

export function verdictTone(verdict: string): BadgeTone {
  const upper = verdict.trim().toUpperCase()
  if (upper === 'PASS' || upper === 'PROMOTE' || upper === 'OK' || upper === 'SURVIVED') {
    return 'ok'
  }
  if (
    upper === 'KILL' ||
    upper === 'FAIL' ||
    upper === 'REJECT' ||
    upper === 'BREAKER_KILLED' ||
    upper === 'DEAD' ||
    upper === 'REJECTED_INCOMPLETE_COVERAGE'
  ) {
    return 'bad'
  }
  if (
    upper === 'WARN' ||
    upper === 'HOLD' ||
    upper === 'NOT_EVALUATED' ||
    upper === 'SUB_10H_DIAGNOSTIC_WINDOW'
  ) {
    return 'warn'
  }
  return 'idle'
}

function parseBreaker(raw: unknown): BreakerSummary {
  if (!isObj(raw)) {
    return {
      verdict: 'UNKNOWN',
      killedAttacks: [],
      notEvaluatedAttacks: [],
      counterexamples: [],
      attacks: [],
    }
  }
  const attacksObj = isObj(raw.attacks) ? raw.attacks : {}
  const attacks: BreakerAttackEntry[] = Object.entries(attacksObj).map(([key, val]) => {
    const a = isObj(val) ? val : {}
    const rawMetrics = isObj(a.metrics) ? a.metrics : {}
    const metrics: Record<string, number | string | boolean | null> = {}
    for (const [mk, mv] of Object.entries(rawMetrics)) {
      if (
        mv === null ||
        typeof mv === 'number' ||
        typeof mv === 'string' ||
        typeof mv === 'boolean'
      ) {
        metrics[mk] = mv
      }
    }
    return {
      attack: strOrNull(a.attack) ?? key,
      name: strOrNull(a.name) ?? key,
      status: strOrNull(a.status) ?? 'UNKNOWN',
      passed: typeof a.passed === 'boolean' ? a.passed : null,
      metrics,
      counterexamples: strArray(a.counterexamples),
    }
  })

  return {
    verdict: strOrNull(raw.verdict) ?? 'UNKNOWN',
    killedAttacks: strArray(raw.killed_attacks),
    notEvaluatedAttacks: strArray(raw.not_evaluated_attacks),
    counterexamples: strArray(raw.counterexamples),
    attacks,
  }
}

function parseTearsheetRun(raw: JsonObj, index: number): NormalizedResearchRun {
  const tb = isObj(raw.track_badge) ? raw.track_badge : {}
  const trackId = strOrNull(tb.track_id) ?? 'unassigned_track'
  const label = strOrNull(tb.label) ?? trackId
  const policy = strOrNull(tb.policy)
  const tone = badgeTone(tb.tone, trackId)

  const selectedArm = strOrNull(raw.selected_arm) ?? `arm_${index + 1}`
  const riskObj = isObj(raw.risk) ? raw.risk : {}
  const statsObj = isObj(raw.statistics) ? raw.statistics : {}
  const hacObj = isObj(statsObj.hac) ? statsObj.hac : {}
  const bootObj = isObj(statsObj.bootstrap) ? statsObj.bootstrap : {}
  const dsrObj = isObj(statsObj.dsr) ? statsObj.dsr : {}
  const costObj = isObj(raw.cost_breakeven) ? raw.cost_breakeven : {}
  const rawCostRows = Array.isArray(costObj.rows) ? costObj.rows : []

  const costRows: CostSweepRow[] = rawCostRows
    .filter(isObj)
    .map((row) => ({
      extraBps: numOrNull(row.extra_bps) ?? 0,
      netCashUsd: numOrNull(row.net_cash_usd),
      costPerMillionUsd: numOrNull(row.cost_per_million_usd),
    }))

  const breaker = parseBreaker(raw.breaker)

  return {
    id: `${trackId}::${selectedArm}::${index}`,
    schema: 'alephtx_quant_tearsheet_v1',
    trackBadge: { trackId, label, policy, tone },
    selectedArm,
    recommendedStatus: null,
    splitRole: strOrNull(raw.split_role),
    decisionUnit: strOrNull(raw.decision_unit),
    coverageSufficient10h:
      typeof raw.coverage_sufficient_10h === 'boolean' ? raw.coverage_sufficient_10h : null,
    killReason: breaker.counterexamples[0] ?? null,
    observedUtc: strOrNull(raw.observed_utc),
    evidenceSha256: strOrNull(raw.evidence_sha256),
    windowCount: numOrNull(raw.window_count),
    windowIds: strArray(raw.window_ids),
    windowPnlsUsd: numArray(raw.window_pnls_usd),
    cumulativeNetCashUsd: numArray(raw.cumulative_net_cash_usd),
    underwaterPct: numArray(raw.underwater_pct),
    totalTradedNotionalUsd: numOrNull(costObj.total_traded_notional_usd),
    breakevenExtraBps: numOrNull(costObj.breakeven_extra_bps),
    costRows,
    risk: {
      totalPnlUsd: numOrNull(riskObj.total_pnl_usd),
      sortino: numOrNull(riskObj.sortino),
      calmar: numOrNull(riskObj.calmar),
      ulcerIndex: numOrNull(riskObj.ulcer_index),
      maxDrawdownUsd: numOrNull(riskObj.max_drawdown_usd),
      maxDrawdownPct: numOrNull(riskObj.max_drawdown_pct),
      winRate: numOrNull(riskObj.win_rate),
      profitFactor: numOrNull(riskObj.profit_factor),
    },
    statistics: {
      hacTStat: numOrNull(hacObj.hac_t_stat),
      hacSe: numOrNull(hacObj.hac_se),
      longRunVarRatio: numOrNull(hacObj.long_run_var_ratio),
      bootstrapCi95Lower: numOrNull(bootObj.mean_ci95_lower),
      bootstrapCi95Upper: numOrNull(bootObj.mean_ci95_upper),
      bootstrapPValue: numOrNull(bootObj.p_value),
      dsrRaw: numOrNull(dsrObj.dsr_raw),
      dsrEffective: numOrNull(dsrObj.dsr_effective),
      psrZero: numOrNull(statsObj.psr_zero),
    },
    breaker,
  }
}

function parseResearchManifestRun(raw: JsonObj, index: number): NormalizedResearchRun {
  const trackId = strOrNull(raw.track) ?? strOrNull(raw.strategy_family) ?? 'unassigned_track'
  const selectedArm = strOrNull(raw.arm) ?? `run_${index + 1}`
  const summary = isObj(raw.summary) ? raw.summary : {}
  const verdict = strOrNull(raw.breaker_verdict) ?? 'UNKNOWN'
  const killReason = strOrNull(raw.kill_reason)

  return {
    id: `${trackId}::${selectedArm}::${index}`,
    schema: 'alephtx_quant_research_run_v1',
    trackBadge: {
      trackId,
      label: trackId,
      policy: strOrNull(raw.strategy_family),
      tone: badgeTone(null, trackId),
    },
    selectedArm,
    recommendedStatus: strOrNull(raw.recommended_status),
    splitRole: strOrNull(raw.split_role),
    decisionUnit: strOrNull(raw.decision_unit) ?? strOrNull(summary.decision_unit),
    coverageSufficient10h:
      typeof raw.coverage_sufficient_10h === 'boolean'
        ? raw.coverage_sufficient_10h
        : typeof summary.coverage_sufficient_10h === 'boolean'
          ? summary.coverage_sufficient_10h
          : null,
    killReason,
    observedUtc: strOrNull(raw.observed_utc),
    evidenceSha256: strOrNull(raw.evidence_sha256),
    windowCount: numOrNull(summary.window_count),
    windowIds: [],
    windowPnlsUsd: [],
    cumulativeNetCashUsd: [],
    underwaterPct: [],
    totalTradedNotionalUsd: numOrNull(summary.total_traded_notional_usd),
    breakevenExtraBps: numOrNull(summary.breakeven_extra_bps),
    costRows: [],
    risk: {
      totalPnlUsd: numOrNull(summary.total_pnl_usd),
      sortino: null,
      calmar: null,
      ulcerIndex: null,
      maxDrawdownUsd: null,
      maxDrawdownPct: null,
      winRate: null,
      profitFactor: null,
    },
    statistics: {
      hacTStat: numOrNull(summary.hac_t_stat),
      hacSe: null,
      longRunVarRatio: null,
      bootstrapCi95Lower: numOrNull(summary.bootstrap_mean_ci95_lower),
      bootstrapCi95Upper: null,
      bootstrapPValue: null,
      dsrRaw: null,
      dsrEffective: null,
      psrZero: null,
    },
    breaker: {
      verdict,
      killedAttacks: [],
      notEvaluatedAttacks: [],
      counterexamples: killReason ? [killReason] : [],
      attacks: [],
    },
  }
}

function parseStandaloneBreakerReport(raw: JsonObj, index: number): NormalizedResearchRun {
  const summary = isObj(raw.summary) ? raw.summary : {}
  const breaker = parseBreaker(raw)
  const symbols = strArray(summary.symbols)
  const armLabel = symbols.length > 0 ? symbols.join('+') : `breaker_suite_${index + 1}`

  return {
    id: `breaker::${armLabel}::${index}`,
    schema: 'alephtx_quant_breaker_report_v1',
    trackBadge: {
      trackId: 'breaker_audit',
      label: 'Breaker Audit',
      policy: 'Standalone 5-attack adversarial audit',
      tone: verdictTone(breaker.verdict),
    },
    selectedArm: armLabel,
    recommendedStatus: breaker.verdict,
    killReason: breaker.counterexamples[0] ?? null,
    observedUtc: null,
    evidenceSha256: null,
    windowCount: numOrNull(summary.windows),
    windowIds: [],
    windowPnlsUsd: [],
    cumulativeNetCashUsd: [],
    underwaterPct: [],
    totalTradedNotionalUsd: numOrNull(summary.total_traded_notional_usd),
    breakevenExtraBps: null,
    costRows: [],
    risk: {
      totalPnlUsd: numOrNull(summary.total_net_usd),
      sortino: null,
      calmar: null,
      ulcerIndex: null,
      maxDrawdownUsd: null,
      maxDrawdownPct: null,
      winRate: null,
      profitFactor: null,
    },
    statistics: {
      hacTStat: null,
      hacSe: null,
      longRunVarRatio: null,
      bootstrapCi95Lower: null,
      bootstrapCi95Upper: null,
      bootstrapPValue: null,
      dsrRaw: null,
      dsrEffective: null,
      psrZero: null,
    },
    breaker,
  }
}

function parseSingleItem(item: unknown, index: number): NormalizedResearchRun {
  if (!isObj(item)) {
    throw new Error(`Entry #${index + 1} is not a JSON object`)
  }
  const schema = strOrNull(item.schema)
  if (schema === 'alephtx_quant_tearsheet_v1') {
    return parseTearsheetRun(item, index)
  }
  if (schema === 'alephtx_quant_research_run_v1') {
    return parseResearchManifestRun(item, index)
  }
  if (schema === 'alephtx_quant_breaker_report_v1') {
    return parseStandaloneBreakerReport(item, index)
  }
  throw new Error(
    `Unsupported schema '${schema ?? 'missing'}' at entry #${index + 1}; expected alephtx_quant_tearsheet_v1, alephtx_quant_research_run_v1, or alephtx_quant_breaker_report_v1`,
  )
}

export function parseResearchPayload(payload: unknown): NormalizedResearchRun[] {
  if (Array.isArray(payload)) {
    if (payload.length === 0) {
      throw new Error('Research payload array is empty')
    }
    return payload.map((item, idx) => parseSingleItem(item, idx))
  }
  if (isObj(payload) && Array.isArray(payload.runs)) {
    if (payload.runs.length === 0) {
      throw new Error('Research bundle contains zero runs')
    }
    return payload.runs.map((item, idx) => parseSingleItem(item, idx))
  }
  return [parseSingleItem(payload, 0)]
}

export function parseResearchJsonText(rawJson: string): NormalizedResearchRun[] {
  const parsed: unknown = JSON.parse(rawJson)
  return parseResearchPayload(parsed)
}

export function filterByTrack(
  runs: readonly NormalizedResearchRun[],
  trackId: string | 'ALL',
): NormalizedResearchRun[] {
  if (trackId === 'ALL') return [...runs]
  return runs.filter((r) => r.trackBadge.trackId === trackId)
}

export function summarizeTrackIsolation(
  runs: readonly NormalizedResearchRun[],
): TrackIsolationSummary[] {
  const grouped = new Map<string, NormalizedResearchRun[]>()
  for (const run of runs) {
    const list = grouped.get(run.trackBadge.trackId)
    if (list) list.push(run)
    else grouped.set(run.trackBadge.trackId, [run])
  }

  const summaries: TrackIsolationSummary[] = []
  for (const [trackId, rawList] of grouped.entries()) {
    const bySha = new Map<string, NormalizedResearchRun>()
    const list: NormalizedResearchRun[] = []
    for (const r of rawList) {
      const sha = typeof r.evidenceSha256 === 'string' ? r.evidenceSha256.trim() : ''
      if (!sha) {
        list.push(r)
        continue
      }
      const prev = bySha.get(sha)
      if (!prev) {
        bySha.set(sha, r)
        list.push(r)
      } else if (
        r.schema.toLowerCase().includes('tearsheet') &&
        !prev.schema.toLowerCase().includes('tearsheet')
      ) {
        bySha.set(sha, r)
        const idx = list.indexOf(prev)
        if (idx >= 0) list[idx] = r
      }
    }
    const first = list[0]!
    let passCount = 0
    let failOrKillCount = 0
    let pnlSum = 0
    let hasPnl = false
    let ntlSum = 0
    let hasNtl = false
    let bestArm: string | null = null
    let bestPnl = -Infinity
    let worstVerdict = 'PASS'

    for (const r of list) {
      const v = r.breaker.verdict.toUpperCase()
      if (v === 'PASS' || v === 'PROMOTE' || v === 'SURVIVED') passCount += 1
      else if (v === 'KILL' || v === 'FAIL' || v === 'REJECT' || v === 'BREAKER_KILLED') {
        failOrKillCount += 1
        worstVerdict = v
      } else if (worstVerdict === 'PASS') {
        worstVerdict = v
      }

      if (r.risk.totalPnlUsd !== null) {
        hasPnl = true
        pnlSum += r.risk.totalPnlUsd
        if (r.risk.totalPnlUsd > bestPnl) {
          bestPnl = r.risk.totalPnlUsd
          bestArm = r.selectedArm
        }
      }
      if (r.totalTradedNotionalUsd !== null) {
        hasNtl = true
        ntlSum += r.totalTradedNotionalUsd
      }
    }

    summaries.push({
      trackId,
      label: first.trackBadge.label,
      tone: first.trackBadge.tone,
      runCount: list.length,
      passCount,
      failOrKillCount,
      totalPnlUsd: hasPnl ? pnlSum : null,
      totalTradedNotionalUsd: hasNtl ? ntlSum : null,
      bestArm,
      worstBreakerVerdict: worstVerdict,
    })
  }
  return summaries
}
