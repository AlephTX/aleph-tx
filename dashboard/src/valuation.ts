// Turns the server's cost provenance labels into display badges and notes.
import type { BadgeTone } from './components/ui'
import { duration } from './format'
import type {
  HedgeFeeSource,
  HedgePriceSource,
  LegValuation,
  LighterFeeSource,
  Mark,
  Quality,
  Session,
} from './types'

export interface QualityBadge {
  label: string
  tone: BadgeTone
}

const BADGES: Partial<Record<Quality, QualityBadge>> = {
  estimated: { label: '估算', tone: 'warn' },
  unknown: { label: '未知', tone: 'bad' },
  missing: { label: '不完整', tone: 'bad' },
}

/** No badge means every component is venue-reported (or flat). */
export function qualityBadge(quality: Quality | undefined): QualityBadge | null {
  return quality ? (BADGES[quality] ?? null) : { label: '未知', tone: 'bad' }
}

const FEE_SOURCES: Record<LighterFeeSource, QualityBadge | null> = {
  rate_derived: null,
  explicit_zero: null,
  missing: { label: '费率缺失', tone: 'bad' },
  invalid: { label: '费率无效', tone: 'bad' },
  role_unknown: { label: '角色未知', tone: 'bad' },
}

/** A fill's fee badge: none when its trade declared a rate for the account's
 * role. Missing is shown apart from an explicit zero though both read $0. */
export function feeSourceBadge(source: LighterFeeSource | null | undefined): QualityBadge | null {
  return source && Object.hasOwn(FEE_SOURCES, source)
    ? FEE_SOURCES[source]
    : { label: '来源未知', tone: 'bad' }
}

const HEDGE_PRICE_BADGES: Record<HedgePriceSource, QualityBadge | null> = {
  fill: null,
  limit: { label: 'IOC限价估算', tone: 'warn' },
}

/** Hedge fill price provenance: venue fill reports need no badge; IOC limit
 * fallbacks are marked as estimates; legacy/unknown rows are flagged. */
export function hedgePriceSourceBadge(source: HedgePriceSource | null | undefined): QualityBadge | null {
  return source && Object.hasOwn(HEDGE_PRICE_BADGES, source)
    ? HEDGE_PRICE_BADGES[source]
    : { label: '价源未知', tone: 'bad' }
}

const HEDGE_FEE_BADGES: Record<HedgeFeeSource, QualityBadge | null> = {
  configured_rate: { label: '配置费率', tone: 'warn' },
}

/** Hedge fill fee provenance: configured taker rate is an estimate, while
 * legacy rows without `fee_source` remain unknown. */
export function hedgeFeeSourceBadge(source: HedgeFeeSource | null | undefined): QualityBadge | null {
  return source && Object.hasOwn(HEDGE_FEE_BADGES, source)
    ? HEDGE_FEE_BADGES[source]
    : { label: '费源未知', tone: 'bad' }
}

const FUNDING_NOTE = '资金费未计入'

const MISSING: Record<string, string> = {
  mark_price: '无有效标记价，浮动盈亏未知',
  mark_time: '标记价观测时间未知，仅知快照写入时间',
  pair_basis_fill_ledger: '基差策略未上报逐笔成交账本，交易盈亏与成交额未知',
  pair_basis_cycle_estimated: '基差周期盈亏按双腿成交均价与配置费率估算，非交易所实际扣款',
  pair_basis_incomplete_cash_cycle: '存在未完整定价的基差周期，周期净盈亏未知',
  pair_basis_open_unrealized: '当前仍有未平仓基差槽位，浮动盈亏未计入',
  lighter_fill_ledger_incomplete: 'Lighter 逐笔记录少于策略成交计数，成交额仅含已记录部分，盈亏未知',
  hedge_inventory_reconciliation: '对冲成交记录无法核实当前对冲持仓，成本与盈亏未知',
  arcus_fill_ledger: '缺少 Arcus 主腿成交账本，合计盈亏未知',
  arcus_fill_ledger_incomplete: 'Arcus 主腿逐笔成交覆盖不完整，合计盈亏未知',
  trade_xyz_fill_ledger: '缺少 TradeXYZ 主腿成交账本',
  trade_xyz_fill_ledger_incomplete: 'TradeXYZ 主腿逐笔成交覆盖不完整，合计盈亏未知',
  entropy_fill_ledger: '缺少 Entropy 主腿成交账本',
  entropy_fill_ledger_incomplete: 'Entropy 主腿逐笔成交覆盖不完整，合计盈亏未知',
  lighter_hedge_fill_ledger: '缺少 Lighter 对冲腿成交账本',
  lighter_hedge_fill_ledger_incomplete: 'Lighter 对冲腿逐笔成交覆盖不完整',
  lighter_actual_fee: 'Lighter 手续费按成交声明费率估算，非实际扣款',
  lighter_fee_rate: '部分 Lighter 成交费率缺失或无效，手续费未知',
  lighter_fee_source: '旧记录 Lighter 手续费来源未知',
  hedge_fill_price: '部分对冲成交按 IOC 限价估算',
  hedge_price_source: '旧记录对冲价来源未知',
  hedge_actual_fee: '对冲手续费按配置费率估算',
  hedge_fee_source: '旧记录对冲费来源未知',
  funding: FUNDING_NOTE,
}

export interface SessionValuation {
  lighter: QualityBadge | null
  hedge: QualityBadge | null
  combined: QualityBadge | null
  /** One line on where the mark came from and how old its evidence is. */
  mark: string | null
  notes: string[]
}

const SOURCES: Record<string, string> = {
  external_median: '外部中位价',
  lighter_book: 'Lighter 盘口',
  lighter_depth: 'Lighter 深度',
  lighter_touch_micro: 'Lighter 微价',
  local_book: '本所盘口',
  local_depth: '本所深度',
  local_touch_micro: '本所微价',
}

/** Ages compare evidence from the feeder and strategy clocks with the
 * monitor clock; a contradiction is shown as such, never as an age. */
export function markLine(m: Mark | undefined): string | null {
  if (!m || m.price === null) return null
  const source = SOURCES[m.source ?? ''] ?? '来源未知'
  switch (m.freshness) {
    case 'unknown':
      return `标记 ${source} · 观测时间未知`
    case 'clock_mismatch':
      return `标记 ${source} · 时钟不一致，新鲜度未知`
    default: {
      const age = m.feed_age_ms === null ? '未知' : `${duration(m.feed_age_ms)}前`
      const tail = m.freshness === 'historical' ? ' · 会话已停止' : ''
      return `标记 ${source} · 行情 ${age}${tail}`
    }
  }
}

const leg = (v: LegValuation | undefined) => qualityBadge(v?.quality)

export function sessionValuation(s: Session | null | undefined): SessionValuation | null {
  if (!s) return null
  const v = s.valuation
  if (!v) {
    // Older servers report 0 for an unmarked position and carry no provenance.
    const old = { label: '未知', tone: 'bad' } as const
    return {
      lighter: old,
      hedge: old,
      combined: old,
      mark: null,
      notes: ['服务端版本较旧，无成本来源信息', FUNDING_NOTE],
    }
  }
  const notes = v.missing.map((key) => MISSING[key] ?? key)
  notes.push('会话交易口径，不等于账户权益变化')
  if (v.mark.price !== null) notes.push('两腿按同一策略参考价标记，跨所基差未计')
  return {
    lighter: leg(v.lighter),
    hedge: leg(v.hedge),
    combined: qualityBadge(v.combined_quality),
    mark: markLine(v.mark),
    notes,
  }
}
