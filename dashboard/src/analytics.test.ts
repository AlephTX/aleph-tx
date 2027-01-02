import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import {
  classifySession,
  crossVenueSpreads,
  dailyLossBudget,
  markoutSummary,
  primaryVenueLabel,
  resolveServerNow,
  sessionEfficiency,
  sessionState,
  executionSource,
  haltStateMeta,
  isShadow,
  isTestnet,
} from './analytics'
import { NowContext } from './clock'
import {
  DailyLossGuardCard,
  Headline,
  MarkoutQualityCard,
  Risk,
  SessionEfficiencyCard,
} from './components/Kpis'
import { HedgeFillFee, HedgeFillPrice, Markets, Sessions } from './components/Tables'
import costSummary from './fixtures/summary_cost.json'
import legacySummary from './fixtures/summary_legacy.json'
import type { HedgeFill, Market, Session, Snapshot, SummaryResp } from './types'
import { hedgeFeeSourceBadge, hedgePriceSourceBadge } from './valuation'

const cost = costSummary as unknown as SummaryResp
const legacy = legacySummary as unknown as SummaryResp

describe('strategy analytics & guard invariants', () => {
  it('treats simulated order activity as observations even on monitors that infer an orders ledger', () => {
    for (const exchange of ['lighter_shadow', ' LIGHTER_ROBINHOOD_SHADOW ']) {
      const session: Session = { ...cost.session!, exchange, execution_source: 'orders', position: 0 }
      expect(isShadow(exchange)).toBe(true)
      expect(executionSource(session)).toBe('shadow')
      expect(classifySession(session).shortLabel).toBe('影子观测')
      expect(sessionEfficiency(session)).toMatchObject({
        netExposure: null, isFlat: null, totalFills: null, grossVolume: null,
        realizedCombinedNet: null, markedCombinedPnl: null,
      })
    }
    expect(isShadow('lighter_robinhood')).toBe(false)
    expect(isTestnet(' Testnet ')).toBe(true)
    expect(isTestnet('Mainnet')).toBe(false)
    expect(isTestnet(null)).toBe(false)
  })

  it('keeps primary account risk separate from hedged session exposure and batch errors', () => {
    const summary: SummaryResp = {
      ...cost,
      session: { ...cost.session!, position: 2, hedge_position: -2, inventory_fill_gap: 1 },
      snapshot: { ...cost.snapshot!, confirmed_position: 2, orders_placed: 5, orders_rejected: 1 },
    }
    const risk = renderToStaticMarkup(createElement(Risk, { summary }))
    expect(risk).toContain('主腿已确认持仓')
    expect(risk).toContain('对冲腿会话持仓')
    expect(risk).toContain('提交订单 / 失败批次')
    expect(risk).toContain('主腿成交记录缺口')
    expect(risk).not.toContain('两腿净敞口')
    const headline = renderToStaticMarkup(createElement(Headline, { summary }))
    expect(headline).toContain('Lighter 主账户权益')
    expect(headline).toContain('已记录主腿成交额')
    expect(headline).toContain('组合盈亏（含对冲）')
  })

  it('treats an old or future snapshot as historical even after a recent session event', () => {
    const dayStart = 1_763_164_800_000
    const now = dayStart + 90_000
    const badge = (ts_ms: number) => {
      const summary: SummaryResp = {
        ...cost,
        session: { ...cost.session!, last_ms: now, stopped_ms: null },
        snapshot: { ...cost.snapshot!, ts_ms, equity: 1000, daily_loss_day_start_ms: dayStart,
          daily_loss_start_equity: 1000, daily_loss_limit_pct: 0.02 },
      }
      return renderToStaticMarkup(createElement(NowContext, { value: now },
        createElement(DailyLossGuardCard, { summary })))
    }
    expect(badge(now - 60_000)).toContain('生效中')
    expect(badge(now - 60_001)).toContain('历史快照')
    expect(badge(now + 1)).not.toContain('生效中')
  })

  it('labels allocated Arcus equity and suppresses an unscoped historical portfolio residual', () => {
    const summary: SummaryResp = {
      ...cost,
      session: { ...cost.session!, exchange: 'arcus_xyz_portfolio', execution_source: 'hedge_fills',
        basis_activity: { abs_net_imbalance: null } },
    }
    const portfolio = renderToStaticMarkup(createElement(Headline, { summary }))
    expect(portfolio).toContain('策略估算权益')
    expect(portfolio).toContain('历史快照范围未核实')
    summary.session!.exchange = 'arcus_xyz_basis'
    const single = renderToStaticMarkup(createElement(Headline, { summary }))
    expect(single).toContain('策略估算权益')
    expect(single).not.toContain('保证金')
  })

  it('requires fresh, ordered heartbeat times for an active session', () => {
    const at = (last_ms: number | null, stopped_ms: number | null = null) =>
      sessionState({ last_ms, stopped_ms }, 90_000)
    expect(at(30_000)).toBe('active')
    expect(at(29_999)).toBe('unconfirmed')
    expect(at(90_001)).toBe('unconfirmed')
    expect(at(null)).toBe('unconfirmed')
    expect(at(90_000, 90_000)).toBe('stopped')

    // Browser clock behind VPS by 5 seconds must align to VPS `checked_at`/`checked_ms`
    // while still rejecting a truly future-tampered `last_ms > serverNow`.
    const vpsNow = 1_796_525_000_000
    const laggedBrowser = vpsNow - 5_000
    const aligned = resolveServerNow(laggedBrowser + 250, [
      { serverMs: vpsNow - 100, updatedAt: laggedBrowser, error: null },
      { serverMs: vpsNow, updatedAt: laggedBrowser + 50, error: null },
      { serverMs: vpsNow + 99_999, updatedAt: laggedBrowser + 50, error: new Error('ignore errored') },
    ])
    expect(aligned).toBe(vpsNow + 200)
    expect(sessionState({ last_ms: vpsNow + 100, stopped_ms: null }, aligned)).toBe('active')
    expect(sessionState({ last_ms: aligned + 1, stopped_ms: null }, aligned)).toBe('unconfirmed')
    // Falls back cleanly to browserNow when no healthy server clock anchor exists.
    expect(resolveServerNow(laggedBrowser, [{ serverMs: vpsNow, updatedAt: laggedBrowser, error: new Error('down') }]))
      .toBe(laggedBrowser)
  })

  it('identifies legacy routes and never infers flat exposure from portfolio placeholders', () => {
    const original = cost.session!
    for (const exchange of ['pair_basis', 'pair_basis_portfolio', 'arcus_xyz_portfolio']) {
      const session = { ...original, exchange, execution_source: undefined, position: 0, hedge_position: 0 }
      expect(executionSource(session)).toBe(exchange === 'arcus_xyz_portfolio' ? 'hedge_fills' : 'snapshots')
      expect(sessionEfficiency(session)).toMatchObject({ netExposure: null, isFlat: null, totalFills: null })
    }
    const hedged = sessionEfficiency({ ...original, hedge_account: null })!
    expect(hedged.archetype.kind).toBe('hedged')
    expect(hedged.totalFills).toBe(original.fills! + original.hedge_fills!)
  })

  it('compares configured venues even without Lighter and never switches a stale reference', () => {
    const rows: Market[] = [
      { venue: 'TradeXYZ', symbol: 'SYNTH', state: 'live', mid: 101 },
      { venue: 'Arcus', symbol: 'SYNTH', state: 'live', mid: 100 },
      { venue: 'Entropy', symbol: 'OTHER', state: 'live', mid: 1 },
    ]
    expect(crossVenueSpreads(rows)).toEqual([{
      symbol: 'SYNTH', reference: 'Arcus', comparisons: [{ venue: 'TradeXYZ', bps: 100 }],
    }])
    rows.push({ venue: 'Lighter', symbol: 'SYNTH', state: 'stale', mid: 90 })
    const result = crossVenueSpreads(rows)[0]!
    expect(result.reference).toBe('Lighter')
    expect(result.comparisons.every((item) => item.bps === null)).toBe(true)
  })

  it('uses the primary venue and preserves unknown basis turnover and PnL', () => {
    for (const [exchange, label] of [
      ['arcus_lighter_basis', 'Arcus'], ['trade_xyz_lighter_basis', 'TradeXYZ'], ['entropy_lighter_basis', 'Entropy'],
    ]) {
      const session = { ...costSummary.session, exchange, fills: null, hedge_fills: null, volume: null,
        hedge_volume: null, net_pnl: null, hedge_net_pnl: null, total_pnl: null, combined_pnl: null,
        position: 2, hedge_position: -2 } as Session
      const result = sessionEfficiency(session)
      expect(primaryVenueLabel(session.session_id, exchange)).toBe(label)
      expect(result?.archetype.shortLabel).toBe('双腿基差')
      expect(result?.grossVolume).toBeNull()
      expect(result?.totalFills).toBeNull()
      expect(result?.realizedCombinedNet).toBeNull()
      expect(result?.netExposure).toBe(0)
      expect(result?.isFlat).toBe(false)
      expect(sessionEfficiency({ ...session, hedge_position: null })?.netExposure).toBeNull()
    }
  })

  it('propagates the missing Arcus ledger through combined cost and efficiency', () => {
    const session = { ...cost.session, exchange: 'arcus_xyz_basis', net_pnl: null, combined_pnl: null } as Session
    const eff = sessionEfficiency(session)!
    expect(eff.realizedCombinedNet).toBeNull()
    expect(eff.markedCombinedPnl).toBeNull()
    expect(eff.costUsdPerMillionGross).toBeNull()
    expect(eff.volumePerDollarLoss).toBeNull()
  })

  it('keeps realized combined PnL distinct from unmarked combined_pnl and computes $/1M cost', () => {
    const base = cost.session as Session
    const eff = sessionEfficiency(base)
    expect(eff).not.toBeNull()
    if (!eff) return
    expect(eff.archetype.kind).toBe('hedged')
    // Unmarked open hedge leg keeps markedCombinedPnl null (never 0).
    expect(eff.markedCombinedPnl).toBeNull()
    // Realized cashflow across legs remains exact and finite.
    expect(eff.realizedCombinedNet).toBeCloseTo(costSummary.session.net_pnl + costSummary.session.hedge_net_pnl, 8)

    // Turnover efficiency check: -$100 realized net on $50M gross turnover => +$2.00 / $1M cost, $500k / $1 loss.
    const turnoverSession: Session = {
      ...base,
      hedge_account: '0x1111111111111111111111111111111111111111',
      volume: 25_000_000,
      hedge_volume: 25_000_000,
      net_pnl: -40,
      hedge_net_pnl: -60,
      position: 0,
      hedge_position: 0,
      combined_pnl: -100,
    }
    const tEff = sessionEfficiency(turnoverSession)!
    expect(tEff.grossVolume).toBe(50_000_000)
    expect(tEff.costUsdPerMillionGross).toBeCloseTo(2.0, 6)
    expect(tEff.combinedRealizedBps).toBeCloseTo(-0.02, 6)
    expect(tEff.volumePerDollarLoss).toBeCloseTo(500_000, 4)
    expect(tEff.isFlat).toBe(true)

    // Profitable session yields negative cost per $1M and null volumePerDollarLoss.
    const profitSession: Session = {
      ...turnoverSession,
      hedge_account: null,
      hedge_fills: 0,
      hedge_position: 0,
      hedge_volume: 0,
      hedge_net_pnl: 0,
      volume: 1_000_000,
      net_pnl: 50,
      total_pnl: 50,
    }
    const pEff = sessionEfficiency(profitSession)!
    expect(classifySession(profitSession).kind).toBe('single_leg')
    expect(pEff.costUsdPerMillionGross).toBeCloseTo(-50.0, 6)
    expect(pEff.volumePerDollarLoss).toBeNull()
  })

  it('evaluates UTC daily loss guard aligned with alerts.py and keeps legacy snapshots unknown', () => {
    // Legacy snapshot has no daily_loss_* fields -> unknown, never 0.
    const legBudget = dailyLossBudget(legacy.snapshot, 1_760_000_005_000)
    expect(legBudget.state).toBe('unknown')
    expect(legBudget.severity).toBe('unknown')
    expect(legBudget.budgetUsd).toBeNull()
    expect(legBudget.usedFraction).toBeNull()

    const dayStart = 1_763_164_800_000 // exact UTC midnight multiple of 86_400_000
    const nowSameDay = dayStart + 3_600_000
    const baseSnap: Snapshot = {
      ...(cost.snapshot as Snapshot),
      equity: 987,
      daily_loss_day_start_ms: dayStart,
      daily_loss_start_equity: 1000,
      daily_loss_limit_pct: 0.02, // $20 budget
    }
    // $13 loss out of $20 budget = 65% >= 60% warn threshold
    const warnBudget = dailyLossBudget(baseSnap, nowSameDay, false)
    expect(warnBudget.state).toBe('active_utc_day')
    expect(warnBudget.severity).toBe('warn')
    expect(warnBudget.budgetUsd).toBeCloseTo(20, 6)
    expect(warnBudget.drawdownUsd).toBeCloseTo(13, 6)
    expect(warnBudget.remainingUsd).toBeCloseTo(7, 6)
    expect(warnBudget.usedFraction).toBeCloseTo(0.65, 6)

    // $18.5 loss out of $20 budget = 92.5% >= 90% critical threshold
    const critBudget = dailyLossBudget({ ...baseSnap, equity: 981.5 }, nowSameDay, false)
    expect(critBudget.severity).toBe('critical')

    // Next UTC day without rollover or stopped session -> historical_day
    const histBudget = dailyLossBudget(baseSnap, dayStart + 90_000_000, false)
    expect(histBudget.state).toBe('historical_day')

    // Paired equity keeps DailyLossGuard active within 120s and falls back to unknown when stale
    const pairedSnap: Snapshot = {
      ...baseSnap,
      equity: null,
      paired_equity: 9_650,
      paired_hedge_equity: 4_650,
      paired_equity_ts_ms: dayStart + 10_000,
      paired_daily_loss_day_start_ms: dayStart,
      paired_daily_loss_start_equity: 10_000,
      paired_daily_loss_limit_pct: 0.05,
    }
    const freshPaired = dailyLossBudget(pairedSnap, dayStart + 70_000, false)
    expect(freshPaired.state).toBe('active_utc_day')
    expect(freshPaired.severity).toBe('warn')
    expect(freshPaired.currentEquity).toBe(9_650)
    const stalePaired = dailyLossBudget(pairedSnap, dayStart + 131_000, false)
    expect(stalePaired.state).toBe('unknown')

    // Zero or negative equity must be reported as critical breach, not masked as unknown.
    const wipeoutBudget = dailyLossBudget({ ...baseSnap, equity: 0 }, nowSameDay, false)
    expect(wipeoutBudget.state).toBe('active_utc_day')
    expect(wipeoutBudget.severity).toBe('critical')
    expect(wipeoutBudget.currentEquity).toBe(0)

    // Across UTC midnight or when paired daily-loss baseline is missing, never mix snapshots.
    const nextDayEarly = dayStart + 86_400_000 + 10_000
    const crossDayPaired = dailyLossBudget(
      { ...pairedSnap, paired_equity_ts_ms: dayStart + 86_400_000 - 5_000 },
      nextDayEarly,
      false,
    )
    expect(crossDayPaired.state).toBe('unknown')

    const partialPaired = dailyLossBudget(
      {
        ...pairedSnap,
        daily_loss_day_start_ms: dayStart,
        daily_loss_start_equity: 1_000,
        daily_loss_limit_pct: 0.02,
        paired_daily_loss_limit_pct: null,
      },
      dayStart + 70_000,
      false,
    )
    expect(partialPaired.state).toBe('unknown')
  })

  it('preserves unwarmed or missing markout EWMA as null rather than zero', () => {
    const unwarmed = markoutSummary(legacy.snapshot)
    expect(unwarmed.warm).toBe(false)
    expect(unwarmed.ewmaBps).toBeNull()
    expect(unwarmed.coverage).toBeNull()

    const warmed = markoutSummary({
      ...(cost.snapshot as Snapshot),
      markout_marked: 18,
      markout_expired: 1,
      markout_overwritten: 1,
      markout_missed: 0,
      markout_last_delay_ms: 512,
      markout_ewma_bps: -0.42,
    })
    expect(warmed.warm).toBe(true)
    expect(warmed.ewmaBps).toBeCloseTo(-0.42, 6)
    expect(warmed.totalTracked).toBe(20)
    expect(warmed.coverage).toBeCloseTo(0.9, 6)
  })

  it('computes cross-venue SHM basis only on live quotes and labels hedge fill provenance', () => {
    const markets: Market[] = [
      { venue: 'Lighter', symbol: 'ETH', state: 'live', mid: 2500 },
      { venue: 'Hyperliquid', symbol: 'ETH', state: 'live', mid: 2501.25 },
      { venue: 'Binance', symbol: 'ETH', state: 'stale', mid: 2495 },
      { venue: 'Lighter', symbol: 'BTC', state: 'live', mid: 90_000 },
      { venue: 'Hyperliquid', symbol: 'BTC', state: 'waiting' },
      { venue: 'Binance', symbol: 'BTC', state: 'live', mid: 89_955 },
    ]
    const rows = crossVenueSpreads(markets)
    const eth = rows.find((r) => r.symbol === 'ETH')!
    expect(eth.comparisons.find((c) => c.venue === 'Hyperliquid')?.bps).toBeCloseTo(5.0, 6)
    expect(eth.comparisons.find((c) => c.venue === 'Binance')?.bps).toBeNull() // stale Binance feed excluded

    const btc = rows.find((r) => r.symbol === 'BTC')!
    expect(btc.comparisons.find((c) => c.venue === 'Hyperliquid')?.bps).toBeNull()
    expect(btc.comparisons.find((c) => c.venue === 'Binance')?.bps).toBeCloseTo(-5.0, 6)

    const sampleHedge: HedgeFill = {
      session_id: 's1',
      offset: 1,
      ts_ms: 1000,
      venue: 'hyperliquid',
      client_order_id: '0xabc',
      side: 'sell',
      price: 2500,
      price_source: 'limit',
      size: 0.1,
      notional: 250,
      fee: 0.1125,
      realized_delta: 0,
      position_after: -0.1,
      fee_source: 'configured_rate',
    }
    expect(hedgePriceSourceBadge('fill')).toBeNull()
    expect(hedgePriceSourceBadge(sampleHedge.price_source)?.label).toBe('IOC限价估算')
    expect(hedgePriceSourceBadge(undefined)?.label).toBe('价源未知')
    expect(hedgeFeeSourceBadge(sampleHedge.fee_source)?.label).toBe('配置费率')
    expect(hedgeFeeSourceBadge(null)?.label).toBe('费源未知')
  })

  it('renders guard cards, hedge provenance badges, 6-slot SHM markets, and accessible sortable sessions', () => {
    const dayStart = 1_763_164_800_000
    const guardHtml = renderToStaticMarkup(
      createElement(
        NowContext,
        { value: dayStart + 10_000 },
        createElement(DailyLossGuardCard, { summary: legacy }),
        createElement(MarkoutQualityCard, { summary: legacy }),
        createElement(SessionEfficiencyCard, { summary: cost }),
      ),
    )
    expect(guardHtml).toContain('基线未知')
    expect(guardHtml).toContain('预热中 / 未知')
    expect(guardHtml).toContain('双腿对冲')

    const limitFill: HedgeFill = {
      session_id: 's1',
      offset: 1,
      ts_ms: 1000,
      venue: 'hyperliquid',
      client_order_id: '0xabc',
      side: 'sell',
      price: 2500,
      price_source: 'limit',
      size: 0.1,
      notional: 250,
      fee: 0.1125,
      realized_delta: 0,
      position_after: -0.1,
      fee_source: 'configured_rate',
    }
    const priceHtml = renderToStaticMarkup(createElement(HedgeFillPrice, { fill: limitFill }))
    const feeHtml = renderToStaticMarkup(createElement(HedgeFillFee, { fill: limitFill }))
    expect(priceHtml).toContain('IOC限价估算')
    expect(feeHtml).toContain('配置费率')

    const marketsHtml = renderToStaticMarkup(
      createElement(Markets, {
        markets: [
          { venue: 'Lighter', symbol: 'ETH', state: 'live', bid: 2499.9, ask: 2500.1, mid: 2500 },
          { venue: 'Binance', symbol: 'ETH', state: 'live', bid: 2501.0, ask: 2501.5, mid: 2501.25 },
          { venue: 'Arcus', symbol: 'BTC', state: 'unavailable' },
        ],
      }),
    )
    expect(marketsHtml).toContain('跨所实时参考基差')
    expect(marketsHtml).toContain('+5.00 bps')
    expect(marketsHtml).toContain('不可用')

    const sessionsHtml = renderToStaticMarkup(
      createElement(
        NowContext,
        { value: dayStart + 10_000 },
        createElement(Sessions, {
          sessions: [cost.session as Session],
          error: null,
          selectedSessionId: undefined,
          onSelectSession: () => {},
        }),
      ),
    )
    // Sortable headers use <button type="button"> inside <th scope="col">, with no aria-sort="none".
    expect(sessionsHtml).toContain('<th scope="col" class="sortable-col')
    expect(sessionsHtml).not.toContain('aria-sort="none"')
    expect(sessionsHtml).toContain('查看详情')
  })

  it('computes pair_basis_cycles efficiency, maps 3-state halt_state, and keeps legacy snapshot fallback', () => {
    const baseSession = cost.session as Session
    const legacyPair: Session = {
      ...baseSession,
      exchange: 'pair_basis_portfolio',
      execution_source: 'snapshots',
      pair_basis_cycles: null,
      volume: null,
      fills: null,
      net_pnl: null,
      total_pnl: null,
      combined_pnl: null,
    }
    const legacyEff = sessionEfficiency(legacyPair)
    expect(executionSource(legacyPair)).toBe('snapshots')
    expect(legacyEff?.grossVolume).toBeNull()
    expect(legacyEff?.realizedCombinedNet).toBeNull()
    expect(legacyEff?.totalFills).toBeNull()

    const cyclePair: Session = {
      ...legacyPair,
      execution_source: undefined,
      pair_basis_cycles: {
        count: 4,
        closed_round_trips: 2,
        open_pairs: 0,
        priced_count: 4,
        incomplete_count: 0,
        realized_net_cash_usd: 0.42,
        trade_cash_usd: 0.56,
        est_fee_usd: 0.14,
        gross_volume_usd: 800.0,
        avg_realized_edge_bps: 7.0,
        avg_net_edge_bps: 5.25,
        net_bps: 5.25,
        winning: 2,
        losing: 0,
        orphan_unwind_cycles: 0,
        avg_exec_ms: 28.5,
      },
      volume: 800.0,
      fills: 4,
      net_pnl: 0.42,
      total_pnl: 0.42,
      combined_pnl: 0.42,
    }
    expect(executionSource(cyclePair)).toBe('pair_basis_cycles')
    const cycleEff = sessionEfficiency(cyclePair)
    expect(cycleEff?.grossVolume).toBeCloseTo(800.0, 6)
    expect(cycleEff?.totalFills).toBe(4)
    expect(cycleEff?.realizedCombinedNet).toBeCloseTo(0.42, 6)
    expect(cycleEff?.markedCombinedPnl).toBeCloseTo(0.42, 6)
    expect(cycleEff?.combinedRealizedBps).toBeCloseTo(5.25, 6)

    // Open half-cycle with null realized_net_cash_usd keeps realizedCombinedNet null (never falls back to net_pnl).
    const openCyclePair: Session = {
      ...cyclePair,
      pair_basis_cycles: {
        ...cyclePair.pair_basis_cycles!,
        count: 1,
        closed_round_trips: 0,
        open_pairs: 1,
        realized_net_cash_usd: null,
        winning: 0,
        losing: 0,
      },
      net_pnl: null,
      total_pnl: null,
      combined_pnl: null,
    }
    expect(sessionEfficiency(openCyclePair)?.realizedCombinedNet).toBeNull()

    expect(haltStateMeta('running', 'normal')).toMatchObject({ state: 'running', tone: 'ok' })
    expect(haltStateMeta('risk_flatten_allowed', 'halt')).toMatchObject({
      state: 'risk_flatten_allowed',
      tone: 'warn',
    })
    expect(haltStateMeta('uncertain_fail_closed', 'halt')).toMatchObject({
      state: 'uncertain_fail_closed',
      tone: 'bad',
    })
    expect(haltStateMeta(null, 'halt')).toMatchObject({ state: 'legacy', tone: 'bad' })
  })
})
