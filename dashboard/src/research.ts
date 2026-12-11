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
  inputSha256?: string | null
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
  rejectedOrIncompleteCount: number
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
  if (
    upper === 'PASS' ||
    upper === 'PROMOTE' ||
    upper === 'OK' ||
    upper === 'SURVIVED' ||
    upper === 'CANDIDATE' ||
    upper === 'ADMISSION_READY'
  ) {
    return 'ok'
  }
  if (
    upper === 'KILL' ||
    upper === 'FAIL' ||
    upper === 'REJECT' ||
    upper === 'BREAKER_KILLED' ||
    upper === 'DEAD' ||
    upper === 'REJECTED_INCOMPLETE_COVERAGE' ||
    upper.startsWith('REJECTED_')
  ) {
    return 'bad'
  }
  if (
    upper === 'WARN' ||
    upper === 'HOLD' ||
    upper === 'NOT_EVALUATED' ||
    upper === 'NOT_EVALUATED_BY_GATEWAY' ||
    upper === 'DIAGNOSTIC_ONLY' ||
    upper === 'NOT_PROVEN' ||
    upper === 'INCOMPLETE_DIAGNOSTIC' ||
    upper === 'INCOMPLETE_EVIDENCE' ||
    upper === 'SUB_10H_DIAGNOSTIC_WINDOW'
  ) {
    return 'warn'
  }
  return 'idle'
}

function isPassingGateStatus(status: string): boolean {
  const v = status.trim().toUpperCase()
  return (
    v === 'PASS' ||
    v === 'PROMOTE' ||
    v === 'OK' ||
    v === 'SURVIVED' ||
    v === 'CANDIDATE' ||
    v === 'ADMISSION_READY'
  )
}

function verdictSeverityRank(verdict: string): number {
  const v = verdict.trim().toUpperCase()
  if (v === 'KILL' || v === 'FAIL' || v === 'REJECT' || v === 'BREAKER_KILLED' || v === 'DEAD') {
    return 3
  }
  if (v === 'REJECTED_INCOMPLETE_COVERAGE' || v.startsWith('REJECTED_')) {
    return 2
  }
  if (
    v === 'INCOMPLETE_DIAGNOSTIC' ||
    v === 'INCOMPLETE_EVIDENCE' ||
    v === 'DIAGNOSTIC_ONLY' ||
    v === 'NOT_PROVEN' ||
    v === 'SUB_10H_DIAGNOSTIC_WINDOW' ||
    v === 'NOT_EVALUATED' ||
    v === 'NOT_EVALUATED_BY_GATEWAY' ||
    v === 'WARN' ||
    v === 'HOLD' ||
    v === 'UNKNOWN'
  ) {
    return 1
  }
  if (isPassingGateStatus(v)) {
    return 0
  }
  return 1
}

export function effectiveGateVerdict(
  run: Pick<NormalizedResearchRun, 'breaker' | 'recommendedStatus'>,
): string {
  const breakerVerdict = run.breaker.verdict.trim().toUpperCase() || 'UNKNOWN'
  const recommended = run.recommendedStatus?.trim().toUpperCase() ?? ''
  if (!recommended || isPassingGateStatus(recommended)) {
    return breakerVerdict
  }
  if (
    recommended === 'INCOMPLETE_EVIDENCE' ||
    recommended === 'REJECTED_INCOMPLETE_COVERAGE' ||
    recommended === 'INCOMPLETE_DIAGNOSTIC' ||
    recommended.startsWith('REJECTED_')
  ) {
    return recommended
  }
  const breakerRank = verdictSeverityRank(breakerVerdict)
  const recRank = verdictSeverityRank(recommended)
  if (recRank > breakerRank || breakerRank === 0) {
    return recommended
  }
  return breakerVerdict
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
    recommendedStatus: strOrNull(raw.recommended_status),
    splitRole: strOrNull(raw.split_role),
    decisionUnit: strOrNull(raw.decision_unit),
    coverageSufficient10h:
      typeof raw.coverage_sufficient_10h === 'boolean' ? raw.coverage_sufficient_10h : null,
    killReason: strOrNull(raw.kill_reason) ?? breaker.counterexamples[0] ?? null,
    observedUtc: strOrNull(raw.observed_utc),
    evidenceSha256: strOrNull(raw.evidence_sha256),
    inputSha256: strOrNull(raw.input_sha256),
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
  const artifactsObj = isObj(raw.artifacts) ? raw.artifacts : {}
  const inputArtifactObj = isObj(artifactsObj.input) ? artifactsObj.input : {}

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
    inputSha256: strOrNull(raw.input_sha256) ?? strOrNull(inputArtifactObj.sha256),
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

const SHA256_K = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]

function rotr32(v: number, n: number): number {
  return (v >>> n) | (v << (32 - n))
}

function sha256HexUtf8(raw: string): string {
  const bytes = new TextEncoder().encode(raw)
  const paddedLen = Math.ceil((bytes.length + 9) / 64) * 64
  const buf = new Uint8Array(paddedLen)
  buf.set(bytes)
  buf[bytes.length] = 0x80
  const view = new DataView(buf.buffer)
  const bitLen = bytes.length * 8
  view.setUint32(paddedLen - 8, Math.floor(bitLen / 0x100000000), false)
  view.setUint32(paddedLen - 4, bitLen >>> 0, false)
  const h = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
    0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
  ]
  const w = new Uint32Array(64)
  for (let off = 0; off < paddedLen; off += 64) {
    for (let i = 0; i < 16; i += 1) w[i] = view.getUint32(off + i * 4, false)
    for (let i = 16; i < 64; i += 1) {
      const s0 = rotr32(w[i - 15]!, 7) ^ rotr32(w[i - 15]!, 18) ^ (w[i - 15]! >>> 3)
      const s1 = rotr32(w[i - 2]!, 17) ^ rotr32(w[i - 2]!, 19) ^ (w[i - 2]! >>> 10)
      w[i] = (w[i - 16]! + s0 + w[i - 7]! + s1) >>> 0
    }
    let [a, b, c, d, e, f, g, hh] = h as [number, number, number, number, number, number, number, number]
    for (let i = 0; i < 64; i += 1) {
      const s1 = rotr32(e, 6) ^ rotr32(e, 11) ^ rotr32(e, 25)
      const ch = (e & f) ^ (~e & g)
      const t1 = (hh + s1 + ch + SHA256_K[i]! + w[i]!) >>> 0
      const s0 = rotr32(a, 2) ^ rotr32(a, 13) ^ rotr32(a, 22)
      const maj = (a & b) ^ (a & c) ^ (b & c)
      const t2 = (s0 + maj) >>> 0
      hh = g
      g = f
      f = e
      e = (d + t1) >>> 0
      d = c
      c = b
      b = a
      a = (t1 + t2) >>> 0
    }
    h[0] = (h[0]! + a) >>> 0
    h[1] = (h[1]! + b) >>> 0
    h[2] = (h[2]! + c) >>> 0
    h[3] = (h[3]! + d) >>> 0
    h[4] = (h[4]! + e) >>> 0
    h[5] = (h[5]! + f) >>> 0
    h[6] = (h[6]! + g) >>> 0
    h[7] = (h[7]! + hh) >>> 0
  }
  return h.map((x) => (x >>> 0).toString(16).padStart(8, '0')).join('')
}

function dedupKeysForRun(r: NormalizedResearchRun): string[] {
  const keys: string[] = []
  const evSha = typeof r.evidenceSha256 === 'string' ? r.evidenceSha256.trim() : ''
  if (evSha) keys.push(`ev:${evSha}`)
  return keys
}

function hashesConflict(a: NormalizedResearchRun, b: NormalizedResearchRun): boolean {
  const evA = typeof a.evidenceSha256 === 'string' ? a.evidenceSha256.trim() : ''
  const evB = typeof b.evidenceSha256 === 'string' ? b.evidenceSha256.trim() : ''
  if (evA && evB && evA !== evB) return true
  const inA = typeof a.inputSha256 === 'string' ? a.inputSha256.trim() : ''
  const inB = typeof b.inputSha256 === 'string' ? b.inputSha256.trim() : ''
  if (inA && inB && inA !== inB) return true
  return false
}

function sameRunFallback(a: NormalizedResearchRun, b: NormalizedResearchRun): boolean {
  if (a.schema === b.schema || hashesConflict(a, b)) return false
  const evA = typeof a.evidenceSha256 === 'string' ? a.evidenceSha256.trim() : ''
  const evB = typeof b.evidenceSha256 === 'string' ? b.evidenceSha256.trim() : ''
  if (evA && evB) return false
  const isPair =
    (a.schema === 'alephtx_quant_tearsheet_v1' && b.schema === 'alephtx_quant_research_run_v1') ||
    (b.schema === 'alephtx_quant_tearsheet_v1' && a.schema === 'alephtx_quant_research_run_v1')
  if (!isPair) return false
  if (a.trackBadge.trackId !== b.trackBadge.trackId || a.selectedArm !== b.selectedArm) return false
  if (a.windowCount !== b.windowCount) return false
  if (a.breaker.verdict.toUpperCase() !== b.breaker.verdict.toUpperCase()) return false
  if (a.observedUtc && b.observedUtc && a.observedUtc !== b.observedUtc) return false
  if (a.splitRole && b.splitRole && a.splitRole !== b.splitRole) return false
  const pnlA = a.risk.totalPnlUsd
  const pnlB = b.risk.totalPnlUsd
  const ntlA = a.totalTradedNotionalUsd
  const ntlB = b.totalTradedNotionalUsd
  const beA = a.breakevenExtraBps
  const beB = b.breakevenExtraBps
  const eq = (x: number | null, y: number | null) =>
    x !== null && y !== null && Math.abs(x - y) <= 1e-6
  if (beA !== null && beB !== null && Math.abs(beA - beB) > 1e-6) return false
  return eq(pnlA, pnlB) && eq(ntlA, ntlB)
}

export function parseResearchJsonText(rawJson: string): NormalizedResearchRun[] {
  const parsed: unknown = JSON.parse(rawJson)
  const runs = parseResearchPayload(parsed)
  if (runs.length === 1 && runs[0]!.schema === 'alephtx_quant_tearsheet_v1' && !runs[0]!.evidenceSha256) {
    runs[0]!.evidenceSha256 = sha256HexUtf8(rawJson)
  }
  return runs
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
  const deduped: NormalizedResearchRun[] = []
  const pairedSchemas: Set<string>[] = []
  const byKey = new Map<string, number>()
  const preferTearsheet = (prev: NormalizedResearchRun, cand: NormalizedResearchRun) =>
    cand.schema.toLowerCase().includes('tearsheet') &&
    !prev.schema.toLowerCase().includes('tearsheet')

  const registerKeys = (run: NormalizedResearchRun, idx: number) => {
    for (const k of dedupKeysForRun(run)) byKey.set(k, idx)
  }

  const mergePairedRun = (primary: NormalizedResearchRun, secondary: NormalizedResearchRun): NormalizedResearchRun => ({
    ...primary,
    recommendedStatus: primary.recommendedStatus ?? secondary.recommendedStatus,
    killReason: primary.killReason ?? secondary.killReason,
    splitRole: primary.splitRole ?? secondary.splitRole ?? null,
    decisionUnit: primary.decisionUnit ?? secondary.decisionUnit ?? null,
    coverageSufficient10h: primary.coverageSufficient10h ?? secondary.coverageSufficient10h ?? null,
    evidenceSha256: primary.evidenceSha256 ?? secondary.evidenceSha256,
    inputSha256: primary.inputSha256 ?? secondary.inputSha256 ?? null,
  })

  for (const r of runs) {
    const keys = dedupKeysForRun(r)
    let existingIdx: number | undefined
    for (const k of keys) {
      const hit = byKey.get(k)
      if (hit !== undefined && !hashesConflict(deduped[hit]!, r)) {
        existingIdx = hit
        break
      }
    }
    if (existingIdx !== undefined) {
      const prev = deduped[existingIdx]!
      deduped[existingIdx] = preferTearsheet(prev, r)
        ? mergePairedRun(r, prev)
        : mergePairedRun(prev, r)
      pairedSchemas[existingIdx]!.add(r.schema)
      registerKeys(prev, existingIdx)
      registerKeys(r, existingIdx)
      continue
    }
    const fallbackIdx = deduped.findIndex(
      (prev, idx) => !pairedSchemas[idx]!.has(r.schema) && sameRunFallback(prev, r),
    )
    if (fallbackIdx < 0) {
      const nextIdx = deduped.length
      deduped.push(r)
      pairedSchemas.push(new Set([r.schema]))
      registerKeys(r, nextIdx)
    } else {
      const prev = deduped[fallbackIdx]!
      deduped[fallbackIdx] = preferTearsheet(prev, r)
        ? mergePairedRun(r, prev)
        : mergePairedRun(prev, r)
      pairedSchemas[fallbackIdx]!.add(r.schema)
      registerKeys(prev, fallbackIdx)
      registerKeys(r, fallbackIdx)
    }
  }

  const grouped = new Map<string, NormalizedResearchRun[]>()
  for (const run of deduped) {
    const list = grouped.get(run.trackBadge.trackId)
    if (list) list.push(run)
    else grouped.set(run.trackBadge.trackId, [run])
  }

  const summaries: TrackIsolationSummary[] = []
  for (const [trackId, list] of grouped.entries()) {
    const first = list[0]!
    let passCount = 0
    let failOrKillCount = 0
    let rejectedOrIncompleteCount = 0
    let pnlSum = 0
    let hasPnl = false
    let ntlSum = 0
    let hasNtl = false
    let bestArm: string | null = null
    let bestPnl = -Infinity
    let worstVerdict = 'PASS'

    for (const r of list) {
      const v = effectiveGateVerdict(r)
      if (isPassingGateStatus(v)) passCount += 1
      else if (
        v === 'KILL' ||
        v === 'FAIL' ||
        v === 'REJECT' ||
        v === 'BREAKER_KILLED' ||
        v === 'DEAD'
      ) {
        failOrKillCount += 1
      } else {
        rejectedOrIncompleteCount += 1
      }
      if (verdictSeverityRank(v) > verdictSeverityRank(worstVerdict)) {
        worstVerdict = v
      } else if (
        verdictSeverityRank(v) === verdictSeverityRank(worstVerdict) &&
        worstVerdict === 'PASS' &&
        v !== 'PASS'
      ) {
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
      rejectedOrIncompleteCount,
      totalPnlUsd: hasPnl ? pnlSum : null,
      totalTradedNotionalUsd: hasNtl ? ntlSum : null,
      bestArm,
      worstBreakerVerdict: worstVerdict,
    })
  }
  return summaries
}
