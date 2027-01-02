import { useState, type ReactNode } from 'react'
import {
  dailyLossBudget,
  executionSource,
  haltStateMeta,
  hasBasisActivity,
  isShadow,
  classifySession,
  primaryVenueLabel,
  markoutSummary,
  sessionEfficiency,
  sessionState,
  type GuardSeverity,
} from '../analytics'
import { useNow } from '../clock'
import { bps, compactUsd, num, pct, price, signedUsd, size, tone, toneClass, usd } from '../format'
import type { SummaryResp, Window } from '../types'
import { sessionValuation, type QualityBadge } from '../valuation'
import { Badge, type BadgeTone, Card } from './ui'

function Stat({
  label,
  value,
  sub,
  valueClass = '',
  badge,
}: {
  label: string
  value: ReactNode
  sub?: ReactNode
  valueClass?: string
  badge?: QualityBadge | null
}) {
  return (
    <div className="card min-w-0 px-4 py-3">
      <div className="flex items-center justify-between gap-2 text-[11px] uppercase tracking-wider text-muted">
        <span className="truncate">{label}</span>
        {badge && <Badge tone={badge.tone}>{badge.label}</Badge>}
      </div>
      <div className={`num mt-1 truncate text-xl font-semibold ${valueClass}`}>{value}</div>
      {sub && <div className="num mt-0.5 truncate text-xs text-muted">{sub}</div>}
    </div>
  )
}

export function Headline({ summary }: { summary: SummaryResp | undefined }) {
  const s = summary?.session
  const snap = summary?.snapshot
  const position = snap?.exchange_position ?? s?.position
  const activity = hasBasisActivity(s?.exchange)
  const inventory = !s || executionSource(s) === 'orders'
  const valuation = sessionValuation(s)
  const primary = primaryVenueLabel(s?.session_id, s?.exchange)
  const arcusXyz = s?.exchange === 'arcus_xyz_basis'
  const hedgedInventory = inventory && classifySession(s).kind === 'hedged'
  const displayEquity = snap?.equity ?? snap?.paired_equity ?? null
  const displayPrimaryEquity =
    snap?.equity == null ? (snap?.paired_primary_equity ?? null) : (snap?.primary_equity ?? null)
  const displayHedgeEquity =
    snap?.equity == null ? (snap?.paired_hedge_equity ?? null) : (snap?.hedge_equity ?? null)
  const displayEquityChange =
    s?.equity_change ??
    (snap?.equity == null &&
    snap?.paired_equity != null &&
    snap.session_start_equity != null && snap.session_start_equity > 0
      ? snap.paired_equity - snap.session_start_equity
      : null)
  if (isShadow(s?.exchange)) {
    return (
      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
        <Stat label="影子参考价" value={price(snap?.mid && snap.mid > 0 ? snap.mid : null)} />
        <Stat label="模拟报价价差" value={bps(snap?.spread_bps)} />
        <Stat label="模拟挂单" value={num(snap?.active_orders, 0)} />
        <Stat label="模拟提交订单" value={num(snap?.orders_placed, 0)} />
      </div>
    )
  }
  if (activity) {
    const metrics = s?.basis_activity
    const cycles = s?.pair_basis_cycles
    const hasCycles = Boolean(cycles && cycles.count > 0)
    const single = s?.exchange === 'pair_basis'
    const pair = single || s?.exchange === 'pair_basis_portfolio'
    const residualUsd = snap?.unhedged_residual_usd ?? metrics?.unhedged_residual_usd ?? null
    const worstPair = snap?.worst_residual_pair_id ?? metrics?.worst_residual_pair_id ?? null
    const halt = snap?.halt_state ? haltStateMeta(snap.halt_state, snap.defense_regime) : null
    const cols = hasCycles
      ? (single ? 'lg:grid-cols-5' : 'lg:grid-cols-6')
      : (single ? 'lg:grid-cols-4' : pair ? 'lg:grid-cols-5' : 'lg:grid-cols-3')
    return (
      <div className={`grid grid-cols-2 gap-3 ${cols}`}>
        <Stat
          label={single ? '双腿权益' : pair ? '组合权益' : '策略估算权益'}
          value={usd(snap?.equity)}
          badge={halt && halt.state !== 'running' ? { label: halt.state, tone: halt.tone } : undefined}
          sub={<>起始 {usd(snap?.session_start_equity)}</>}
        />
        {hasCycles && cycles && (
          <Stat
            label="周期已实现净盈亏"
            value={signedUsd(cycles.realized_net_cash_usd)}
            valueClass={toneClass[tone(cycles.realized_net_cash_usd)]}
            badge={
              cycles.incomplete_count > 0
                ? { label: '含未定价', tone: 'bad' }
                : cycles.realized_net_cash_usd == null && (cycles.open_pairs ?? 0) > 0
                  ? { label: '持仓未平', tone: 'info' }
                  : { label: '估算', tone: 'warn' }
            }
            sub={
              <>
                成交额 {compactUsd(cycles.gross_volume_usd)} ·{' '}
                {cycles.closed_round_trips != null
                  ? `${num(cycles.closed_round_trips, 0)} 闭环 (${num(cycles.count, 0)} 步)`
                  : `${num(cycles.count, 0)} 步`}
                {' '}· 净边际 {bps(cycles.avg_net_edge_bps)}
              </>
            }
          />
        )}
        <Stat label="权益变化" value={signedUsd(s?.equity_change)} valueClass={toneClass[tone(s?.equity_change)]}
          sub="包含交易以外的资金变动" />
        {pair && (
          <>
            {!single && <Stat label="持仓槽位" value={num(metrics?.open_slots, 0)} />}
            <Stat label="持仓名义金额" value={usd(metrics?.open_notional_usd)} />
          </>
        )}
        {residualUsd != null ? (
          <Stat
            label="未对冲敞口 (USD)"
            value={usd(residualUsd)}
            valueClass={residualUsd >= 50 ? 'text-down' : residualUsd > 1e-12 ? 'text-warn' : ''}
            sub={worstPair ? `最大敞口 ${worstPair}` : '全组合按 USD 估值'}
          />
        ) : (
          <Stat
            label={single ? '两腿绝对残差' : '各槽绝对残差之和'}
            value={size(metrics?.abs_net_imbalance)}
            valueClass={metrics?.abs_net_imbalance ? 'text-warn' : ''}
            sub={
              worstPair
                ? `最大敞口 ${worstPair}（缺少中价）`
                : !pair && s?.snapshot_scope !== 'portfolio'
                  ? '历史快照范围未核实'
                  : '按各品种原始数量计算'
            }
          />
        )}
      </div>
    )
  }
  return (
    <div className="space-y-2">
      <div className="grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-6">
        <Stat
          label={arcusXyz ? '策略估算权益' : hedgedInventory ? 'Lighter 主账户权益' : '账户权益'}
          value={usd(displayEquity)}
          sub={
            arcusXyz ? '分配本金及两腿损益' : snap?.observed_ms != null
              ? <>
                  {primary} {usd(displayPrimaryEquity)} · Lighter {usd(displayHedgeEquity)}
                  {snap.equity == null && snap.paired_equity != null ? ' (配对)' : ''}
                </>
              : <>可用 {usd(snap?.available_balance)} · 保证金 {pct(snap?.margin_usage)}</>
          }
        />
        <Stat
          label={`${primary} 会话盈亏`}
          value={signedUsd(s?.total_pnl)}
          valueClass={toneClass[tone(s?.total_pnl)]}
          badge={valuation?.lighter}
          sub={
            <>
              已实现 {signedUsd(s?.net_pnl)} · 浮动 {signedUsd(s?.unrealized)}
            </>
          }
        />
        {classifySession(s).kind === 'hedged' && (
          <Stat
            label="组合盈亏（含对冲）"
            value={signedUsd(s?.combined_pnl)}
            valueClass={toneClass[tone(s?.combined_pnl)]}
            badge={valuation?.combined}
            sub={
              <>
                对冲 {signedUsd(s?.hedge_total_pnl)} · {num(s?.hedge_fills, 0)} 笔 · 持仓{' '}
                {size(s?.hedge_position)}
              </>
            }
          />
        )}
        <Stat
          label={hedgedInventory ? '主账户权益变化' : '权益变化'}
          value={signedUsd(displayEquityChange)}
          valueClass={toneClass[tone(displayEquityChange)]}
          sub={<>起始 {usd(snap?.session_start_equity)}</>}
        />
        <Stat
          label={`持仓 ${s?.symbol ?? ''}`}
          value={size(position)}
          valueClass={toneClass[tone(position)]}
          sub={
            <>
              均价 {price(s?.avg_cost)} · 标记 {price(s?.valuation?.mark.price ?? snap?.mid)}
            </>
          }
        />
        {inventory ? (
          <>
            <Stat
              label={s?.inventory_fill_gap ? '已记录主腿成交额' : hedgedInventory ? '主腿成交额' : '会话成交额'}
              value={compactUsd(s?.volume)}
              sub={
                <>
                  {num(s?.fills, 0)} 笔 · 买 {compactUsd(s?.buy_volume)} / 卖 {compactUsd(s?.sell_volume)}
                </>
              }
            />
            <Stat
              label="挂单 / 价差"
              value={
                <>
                  {num(snap?.active_orders ?? s?.open_orders, 0)}
                  <span className="text-sm text-muted"> 单</span>
                </>
              }
              sub={<>报价价差 {bps(snap?.spread_bps)}</>}
            />
          </>
        ) : (
          <Stat label="两腿净敞口" value={size(snap?.confirmed_position)} sub="策略快照" />
        )}
      </div>
      {valuation && (
        <div className="text-xs text-muted" data-testid="valuation-notes">
          {valuation.mark && <>{valuation.mark}。</>}
          盈亏口径：{valuation.notes.join(' · ')}
        </div>
      )}
    </div>
  )
}

function severityTone(sev: GuardSeverity): BadgeTone {
  switch (sev) {
    case 'ok':
      return 'ok'
    case 'warn':
      return 'warn'
    case 'critical':
      return 'bad'
    default:
      return 'idle'
  }
}

function WindowRow({
  label,
  value,
  valueClass = '',
}: {
  label: string
  value: ReactNode
  valueClass?: string
}) {
  return (
    <div className="flex items-baseline justify-between gap-3 py-1">
      <span className="text-xs text-muted">{label}</span>
      <span className={`num text-sm ${valueClass}`}>{value}</span>
    </div>
  )
}

export function DailyLossGuardCard({ summary }: { summary: SummaryResp | undefined }) {
  const now = useNow()
  const s = summary?.session
  const snapshot = summary?.snapshot
  const live = s && sessionState(s, now) === 'active' && snapshot &&
    sessionState({ last_ms: snapshot.ts_ms ?? null, stopped_ms: null }, now) === 'active'
  const budget = dailyLossBudget(snapshot, now, !live)
  const barPct =
    budget.usedFraction !== null ? Math.min(100, Math.max(0, budget.usedFraction * 100)) : 0
  const barColor =
    budget.severity === 'critical'
      ? 'bg-down'
      : budget.severity === 'warn'
        ? 'bg-warn'
        : 'bg-up'

  const stateBadge: { tone: BadgeTone; text: string } =
    budget.state === 'unknown'
      ? { tone: 'bad', text: '基线未知' }
      : budget.state === 'historical_day'
        ? { tone: 'idle', text: `历史快照 ${budget.utcDayLabel ?? ''}` }
        : budget.severity === 'critical'
          ? { tone: 'bad', text: '逼近熔断 (>=90%)' }
          : budget.severity === 'warn'
            ? { tone: 'warn', text: '预警 (>=60%)' }
            : { tone: severityTone(budget.severity), text: `生效中 ${budget.utcDayLabel ?? ''}` }

  return (
    <Card
      title={s && executionSource(s) === 'orders' && classifySession(s).kind === 'hedged'
        ? 'Lighter 主账户 UTC 日亏熔断护栏' : 'UTC 日亏熔断护栏'}
      right={
        <Badge tone={stateBadge.tone} dot={budget.state === 'active_utc_day'}>
          {stateBadge.text}
        </Badge>
      }
    >
      <div className="space-y-2 px-4 py-3">
        <div className="flex items-baseline justify-between gap-2">
          <span className="text-xs text-muted">已用风险预算</span>
          <span className="num text-base font-semibold">
            {budget.usedFraction !== null ? pct(budget.usedFraction, 1) : '—'}
          </span>
        </div>
        <div className="h-1.5 w-full overflow-hidden rounded-full bg-bg">
          {budget.usedFraction !== null && (
            <div
              className={`h-full transition-all duration-300 ${barColor}`}
              style={{ width: `${barPct}%` }}
            />
          )}
        </div>
        <div className="grid grid-cols-2 gap-x-5 pt-1">
          <WindowRow label="UTC 起始权益" value={usd(budget.startEquity)} />
          <WindowRow
            label="日亏阈值"
            value={
              budget.limitPct !== null && budget.budgetUsd !== null
                ? `${pct(budget.limitPct, 2)} (${usd(budget.budgetUsd)})`
                : '—'
            }
          />
          <WindowRow
            label="当日回撤"
            value={
              budget.drawdownUsd !== null && budget.drawdownPct !== null
                ? `${usd(budget.drawdownUsd)} (${pct(budget.drawdownPct, 2)})`
                : '—'
            }
            valueClass={(budget.drawdownUsd ?? 0) > 0 ? 'text-down' : ''}
          />
          <WindowRow
            label="剩余缓冲"
            value={usd(budget.remainingUsd)}
            valueClass={(budget.remainingUsd ?? 1) <= 0 ? 'text-down' : 'text-up'}
          />
        </div>
      </div>
    </Card>
  )
}

export function MarkoutQualityCard({ summary }: { summary: SummaryResp | undefined }) {
  const snap = summary?.snapshot
  const m = markoutSummary(snap)
  return (
    <Card
      title="成交后 Markout 与逆向选择"
      right={
        m.warm ? (
          <Badge tone={(m.ewmaBps ?? 0) >= 0 ? 'ok' : (m.ewmaBps ?? 0) > -1.0 ? 'warn' : 'bad'}>
            EWMA 已预热
          </Badge>
        ) : (
          <Badge tone="idle">预热中 / 未知</Badge>
        )
      }
    >
      <div className="grid grid-cols-2 gap-x-5 px-4 py-3">
        <WindowRow
          label="Markout EWMA"
          value={bps(m.ewmaBps)}
          valueClass={toneClass[tone(m.ewmaBps)]}
        />
        <WindowRow
          label="逆向选择分"
          value={num(snap?.adverse_selection, 3)}
          valueClass={(snap?.adverse_selection ?? 0) > 0.6 ? 'text-warn' : ''}
        />
        <WindowRow
          label="样本覆盖率"
          value={m.coverage !== null ? `${pct(m.coverage, 1)} (${m.marked}/${m.totalTracked})` : '—'}
        />
        <WindowRow
          label="末次评估延迟"
          value={m.lastDelayMs !== null ? `${num(m.lastDelayMs, 0)} ms` : '—'}
        />
        <WindowRow
          label="已标记 / 过期"
          value={
            m.marked !== null && m.expired !== null
              ? `${num(m.marked, 0)} / ${num(m.expired, 0)}`
              : '—'
          }
        />
        <WindowRow
          label="覆盖重写 / 缺失"
          value={
            m.overwritten !== null && m.missed !== null
              ? `${num(m.overwritten, 0)} / ${num(m.missed, 0)}`
              : '—'
          }
          valueClass={(m.missed ?? 0) > 0 ? 'text-warn' : ''}
        />
      </div>
    </Card>
  )
}

export function SessionEfficiencyCard({ summary }: { summary: SummaryResp | undefined }) {
  const s = summary?.session
  const eff = sessionEfficiency(s)
  const cost = eff?.costUsdPerMillionGross ?? null
  // Negative cost per $1M means net realized profit!
  const costClass =
    cost === null ? '' : cost <= 0 ? 'text-up' : cost <= 2.0 ? 'text-accent' : 'text-warn'

  return (
    <Card
      title="单会话单位成本与敞口效率"
      right={eff ? <Badge tone={eff.archetype.tone}>{eff.archetype.shortLabel}</Badge> : null}
    >
      <div className="grid grid-cols-2 gap-x-5 px-4 py-3">
        <WindowRow label={summary?.session?.inventory_fill_gap ? '已记录总成交额' : '会话总成交额'} value={compactUsd(eff?.grossVolume)} />
        <WindowRow
          label="已实现合并净利"
          value={signedUsd(eff?.realizedCombinedNet)}
          valueClass={toneClass[tone(eff?.realizedCombinedNet)]}
        />
        <WindowRow
          label="每 $1M 净损耗成本"
          value={cost !== null ? `${signedUsd(cost, 2)} / $1M` : '—'}
          valueClass={costClass}
        />
        <WindowRow
          label="已实现净收益率"
          value={bps(eff?.combinedRealizedBps, 3)}
          valueClass={toneClass[tone(eff?.combinedRealizedBps)]}
        />
        <WindowRow
          label="每 $1 亏损撬动量"
          value={
            eff?.volumePerDollarLoss != null
              ? compactUsd(eff.volumePerDollarLoss)
              : eff?.grossVolume != null && eff.grossVolume > 0 && eff.realizedCombinedNet != null && eff.realizedCombinedNet >= 0
                ? '净盈利 / 零损耗'
                : '—'
          }
          valueClass={eff?.grossVolume != null && eff.grossVolume > 0 && eff.realizedCombinedNet != null && eff.realizedCombinedNet >= 0 ? 'text-up' : ''}
        />
        <WindowRow
          label={eff?.archetype.kind === 'hedged' ? '两腿净敞口' : '会话净敞口'}
          value={eff ? size(eff.netExposure) : '—'}
          valueClass={eff?.isFlat === false ? 'text-warn' : ''}
        />
      </div>
    </Card>
  )
}

const WINDOWS = [
  ['today', '今日'],
  ['24h', '24 小时'],
  ['7d', '7 天'],
  ['all', '全部'],
] as const

export function Performance({ summary, sessionId }: { summary: SummaryResp | undefined; sessionId?: string }) {
  const [key, setKey] = useState<(typeof WINDOWS)[number][0]>('today')
  const w: Window | undefined = summary?.windows[key]
  return (
    <Card
      title={`${primaryVenueLabel(sessionId, summary?.session?.exchange)} 交易绩效`}
      right={
        <div className="flex rounded-md bg-bg p-0.5 text-xs">
          {WINDOWS.map(([k, label]) => (
            <button
              key={k}
              type="button"
              onClick={() => setKey(k)}
              className={`rounded px-2 py-0.5 ${k === key ? 'bg-panel-2 text-text' : 'text-muted hover:text-text'}`}
            >
              {label}
            </button>
          ))}
        </div>
      }
    >
      {w?.net_pnl === null && (
        <p className="px-4 pt-3 text-xs text-warn">所选时段缺少完整主腿成交账本，无法计算交易绩效。</p>
      )}
      <div className="grid grid-cols-1 gap-x-6 px-4 py-2 sm:grid-cols-2">
        <WindowRow label="净盈亏" value={signedUsd(w?.net_pnl)} valueClass={toneClass[tone(w?.net_pnl)]} />
        <WindowRow label="净收益率" value={bps(w?.net_bps)} valueClass={toneClass[tone(w?.net_bps)]} />
        <WindowRow label="已实现" value={signedUsd(w?.realized)} valueClass={toneClass[tone(w?.realized)]} />
        <WindowRow label="胜率" value={pct(w?.win_rate)} />
        <WindowRow label="手续费" value={usd(w?.fees)} valueClass={(w?.fees ?? 0) < 0 ? 'text-up' : ''} />
        <WindowRow label="Maker 返佣" value={usd(w?.rebates)} valueClass="text-up" />
        <WindowRow label="成交额" value={compactUsd(w?.volume)} />
        <WindowRow label="成交笔数" value={num(w?.fills, 0)} />
        <WindowRow label="买入额" value={compactUsd(w?.buy_volume)} />
        <WindowRow label="卖出额" value={compactUsd(w?.sell_volume)} />
        <WindowRow label="盈利平仓" value={num(w?.winning, 0)} valueClass="text-up" />
        <WindowRow label="亏损平仓" value={num(w?.losing, 0)} valueClass="text-down" />
      </div>
    </Card>
  )
}

function quotaTone(quota: number | null | undefined): { tone: BadgeTone; textClass: string } {
  if (quota == null || !Number.isFinite(quota)) return { tone: 'idle', textClass: '' }
  if (quota <= 50) return { tone: 'bad', textClass: 'text-down' }
  if (quota <= 250) return { tone: 'warn', textClass: 'text-warn' }
  return { tone: 'ok', textClass: 'text-up' }
}

export function BasisActivityCard({ summary }: { summary: SummaryResp | undefined }) {
  const session = summary?.session
  const snap = summary?.snapshot
  const metrics = session?.basis_activity
  const cycles = session?.pair_basis_cycles
  const hasCycles = Boolean(cycles && cycles.count > 0)
  const pair = session?.exchange === 'pair_basis' || session?.exchange === 'pair_basis_portfolio'
  const arcusSingle = session?.exchange === 'arcus_xyz_basis'
  const title = arcusSingle ? '对冲腿执行概况' : session?.exchange === 'pair_basis' ? '单对执行概况' : '组合执行概况'
  const arrivalRtt = snap?.arrival_rtt_ms ?? metrics?.arrival_rtt_ms
  const resets = snap?.residual_progress_resets ?? metrics?.residual_progress_resets
  const driftCount = snap?.step_size_drift_count ?? metrics?.step_size_drift_count
  const driftWarn = snap?.step_size_drift_warning ?? metrics?.step_size_drift_warning
  return (
    <Card title={title} right={<Badge tone="info">{hasCycles ? '周期成交' : pair ? '会话快照' : '成交记录'}</Badge>}>
      {pair && !metrics && !hasCycles ? (
        <p className="px-4 py-3 text-sm text-muted">暂无执行快照指标</p>
      ) : pair && (metrics || hasCycles) ? (
        <div className="grid gap-x-6 px-4 py-3 sm:grid-cols-2">
          {metrics && (
            <>
              <WindowRow label="开平仓信号" value={num(metrics.signals, 0)} />
              <WindowRow label="开平仓执行" value={num(metrics.executions, 0)} />
              <WindowRow label="孤腿回补" value={num(metrics.orphan_unwinds, 0)}
                valueClass={metrics.orphan_unwinds ? 'text-warn' : ''} />
              <WindowRow label="估算手续费" value={usd(metrics.estimated_fees_usd, 4)} />
            </>
          )}
          {hasCycles && cycles && (
            <>
              <WindowRow
                label="周期已实现净盈亏"
                value={signedUsd(cycles.realized_net_cash_usd, 4)}
                valueClass={toneClass[tone(cycles.realized_net_cash_usd)]}
              />
              <WindowRow label="周期双腿成交额" value={compactUsd(cycles.gross_volume_usd)} />
              <WindowRow
                label="平均毛 / 净边际"
                value={`${bps(cycles.avg_realized_edge_bps)} / ${bps(cycles.avg_net_edge_bps)}`}
                valueClass={toneClass[tone(cycles.avg_net_edge_bps)]}
              />
              <WindowRow label="开平仓步数" value={num(cycles.count, 0)} />
              <WindowRow
                label="闭环轮次 (胜 / 负)"
                value={
                  cycles.winning != null && cycles.losing != null
                    ? `${num(cycles.closed_round_trips ?? (cycles.winning + cycles.losing), 0)} (${num(cycles.winning, 0)} / ${num(cycles.losing, 0)})`
                    : '—'
                }
              />
              {cycles.avg_exec_ms != null && (
                <WindowRow label="平均执行耗时" value={`${num(cycles.avg_exec_ms, 1)} ms`} />
              )}
            </>
          )}
          {arrivalRtt != null && (
            <WindowRow label="到达 RTT" value={`${num(arrivalRtt, 2)} ms`} />
          )}
          {resets != null && (
            <WindowRow
              label="残差进度重置"
              value={num(resets, 0)}
              valueClass={resets > 0 ? 'text-warn' : ''}
            />
          )}
          {driftCount != null && (
            <WindowRow
              label="步长漂移"
              value={driftCount > 0 && driftWarn ? `${num(driftCount, 0)} (${driftWarn})` : num(driftCount, 0)}
              valueClass={driftCount > 0 ? 'text-warn' : ''}
            />
          )}
        </div>
      ) : (
        <div className="px-4 py-3">
          <WindowRow label="已记录对冲成交" value={num(session?.hedge_fills, 0)} />
          <WindowRow label="已记录对冲成交额" value={usd(session?.hedge_volume)} />
          {arcusSingle && <WindowRow label="对冲腿持仓" value={size(session?.hedge_position)} />}
        </div>
      )}
      <p className="border-t border-line px-4 py-2 text-xs text-muted">
        {hasCycles
          ? '周期盈亏与成交额来自结构化 pair_basis_cycle 记录（双腿估算现金口径，不含未平仓浮动盈亏与资金费）。'
          : pair ? '开平仓执行次数来自策略计数。该策略未上报委托与逐笔成交。'
            : arcusSingle ? '仅有对冲腿逐笔记录，无法推算主腿或组合盈亏。'
              : '对冲记录缺少逐笔品种信息，无法跨品种计算平均成本和持仓盈亏。'}
      </p>
    </Card>
  )
}

export function Risk({ summary }: { summary: SummaryResp | undefined }) {
  const snap = summary?.snapshot
  const s = summary?.session
  const warn = (cond: boolean) => (cond ? 'text-warn' : '')
  const haltMeta = haltStateMeta(snap?.halt_state, snap?.defense_regime)
  const quota = snap?.volume_quota_remaining
  const qStyle = quotaTone(quota)
  const activity = hasBasisActivity(s?.exchange)
  const inventory = !s || executionSource(s) === 'orders'
  const residualUsd = snap?.unhedged_residual_usd ?? s?.basis_activity?.unhedged_residual_usd ?? null
  const worstPair = snap?.worst_residual_pair_id ?? s?.basis_activity?.worst_residual_pair_id ?? null
  return (
    <Card
      title="风险与执行"
      right={
        <div className="flex flex-wrap items-center gap-1.5" data-testid="risk-defense-badges">
          <Badge tone={haltMeta.tone} dot={haltMeta.state === 'running' || snap?.defense_regime === 'normal'}>
            {snap?.halt_state ? `状态: ${haltMeta.label}` : `防御: ${haltMeta.label}`}
          </Badge>
          {quota != null && Number.isFinite(quota) && (
            <Badge tone={qStyle.tone}>
              <span className="num">额度 {num(quota, 0)}</span>
            </Badge>
          )}
        </div>
      }
    >
      <div className="grid grid-cols-1 gap-x-6 px-4 py-2 sm:grid-cols-2">
        {inventory ? (
          <>
            <WindowRow label="交易所持仓" value={size(snap?.exchange_position)} />
            <WindowRow
              label={classifySession(s).kind === 'hedged' ? '主腿已确认持仓' : '已确认持仓'}
              value={size(snap?.confirmed_position)}
            />
            {classifySession(s).kind === 'hedged' && (
              <WindowRow label="对冲腿会话持仓" value={size(s?.hedge_position)} />
            )}
            <WindowRow label="报价用持仓" value={size(snap?.quote_position)} />
            <WindowRow label="在途敞口" value={size(snap?.pending_exposure)} />
            <WindowRow label="最坏多头" value={size(snap?.worst_case_long)} />
            <WindowRow label="最坏空头" value={size(snap?.worst_case_short)} />
            <WindowRow
              label="Lighter 剩余额度"
              value={num(quota, 0)}
              valueClass={qStyle.textClass}
            />
            <WindowRow label="逆向选择分" value={num(snap?.adverse_selection, 3)} />
            <WindowRow
              label="提交订单 / 失败批次"
              value={`${num(snap?.orders_placed, 0)} / ${num(snap?.orders_rejected, 0)}`}
              valueClass={warn((snap?.orders_rejected ?? 0) > 0)}
            />
            {s?.inventory_fill_gap != null && s.inventory_fill_gap > 0 && (
              <WindowRow label="主腿成交记录缺口" value={num(s.inventory_fill_gap, 0)} valueClass="text-warn" />
            )}
            <WindowRow
              label="私有流中断"
              value={num(s?.stream_lost, 0)}
              valueClass={warn((s?.stream_lost ?? 0) > 0)}
            />
          </>
        ) : activity ? (
          <>
            {residualUsd != null ? (
              <WindowRow
                label="未对冲敞口 (USD)"
                value={worstPair ? `${usd(residualUsd)} (${worstPair})` : usd(residualUsd)}
                valueClass={residualUsd >= 50 ? 'text-down' : warn(residualUsd > 1e-12)}
              />
            ) : (
              <WindowRow
                label="绝对残差"
                value={worstPair ? `${size(s?.basis_activity?.abs_net_imbalance)} (${worstPair})` : size(s?.basis_activity?.abs_net_imbalance)}
              />
            )}
            {s?.exchange !== 'arcus_xyz_portfolio' && (
              <WindowRow label="可用保证金" value={usd(snap?.available_balance)} />
            )}
            {snap?.arrival_rtt_ms != null && (
              <WindowRow label="到达 RTT" value={`${num(snap.arrival_rtt_ms, 2)} ms`} />
            )}
            {snap?.residual_progress_resets != null && (
              <WindowRow
                label="残差进度重置"
                value={num(snap.residual_progress_resets, 0)}
                valueClass={warn(snap.residual_progress_resets > 0)}
              />
            )}
            {snap?.step_size_drift_count != null && (
              <WindowRow
                label="步长漂移"
                value={
                  snap.step_size_drift_count > 0 && snap.step_size_drift_warning
                    ? `${num(snap.step_size_drift_count, 0)} (${snap.step_size_drift_warning})`
                    : num(snap.step_size_drift_count, 0)
                }
                valueClass={warn(snap.step_size_drift_count > 0)}
              />
            )}
          </>
        ) : (
          <>
            <WindowRow label="主腿持仓" value={size(snap?.exchange_position)} />
            <WindowRow label="对冲腿持仓" value={size(s?.hedge_position)} />
            <WindowRow label="两腿净敞口" value={size(snap?.confirmed_position)} />
          </>
        )}
        {(inventory || (activity && s?.exchange !== 'arcus_xyz_portfolio')) && (
          <WindowRow
            label="保证金占用"
            value={pct(snap?.margin_usage)}
            valueClass={warn((snap?.margin_usage ?? 0) > 0.5)}
          />
        )}
        <WindowRow
          label="遥测丢弃"
          value={num(snap?.dropped, 0)}
          valueClass={warn((snap?.dropped ?? 0) > 0)}
        />
        <WindowRow label="网络" value={s?.network ?? '—'} />
      </div>
    </Card>
  )
}
