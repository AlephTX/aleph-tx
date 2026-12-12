import { signedUsd, tone, toneClass } from '../format'
import type { EquityAttribution as EquityAttributionData } from '../types'
import { Card } from './ui'

export interface EquityAttributionProps {
  attribution: EquityAttributionData | null | undefined
}

const FLAG_META: Record<
  EquityAttributionData['drift_flag'],
  { label: string; className: string }
> = {
  ok: {
    label: 'ALIGNED',
    className: 'bg-emerald-500/15 text-emerald-400 ring-emerald-500/30',
  },
  transfer_or_funding_drift: {
    label: 'DRIFT WARNING',
    className: 'bg-amber-500/15 text-amber-300 ring-amber-500/40',
  },
  incomplete: {
    label: 'INCOMPLETE',
    className: 'bg-zinc-500/15 text-zinc-400 ring-zinc-500/30',
  },
}

interface MetricCell {
  key: string
  label: string
  value: number | null
  highlightDrift?: boolean
}

export function EquityAttribution({ attribution }: EquityAttributionProps) {
  if (!attribution) return null

  const flag = Object.hasOwn(FLAG_META, attribution.drift_flag)
    ? FLAG_META[attribution.drift_flag]
    : FLAG_META.incomplete
  const isDrift = attribution.drift_flag === 'transfer_or_funding_drift'

  const metrics: MetricCell[] = [
    { key: 'equity_change', label: 'Equity Δ', value: attribution.equity_change_usd },
    { key: 'realized', label: 'Realized', value: attribution.realized_pnl_usd },
    { key: 'unrealized', label: 'Unrealized', value: attribution.unrealized_pnl_usd },
    { key: 'fees', label: 'Fees', value: attribution.fees_usd },
    { key: 'funding', label: 'Funding', value: attribution.funding_usd },
    { key: 'transfers', label: 'Transfers', value: attribution.transfers_usd },
    { key: 'explained', label: 'Explained PnL', value: attribution.explained_pnl_usd },
    {
      key: 'drift',
      label: 'Unexplained Drift',
      value: attribution.unexplained_drift_usd,
      highlightDrift: isDrift,
    },
  ]

  return (
    <Card
      title="权益归因拆分 (Equity Attribution)"
      right={
        <span
          data-testid="equity-attribution-status"
          className={`inline-flex items-center gap-1.5 rounded px-2 py-0.5 text-[11px] font-semibold tracking-wide ring-1 ring-inset ${flag.className}`}
        >
          {flag.label}
        </span>
      }
    >
      <div
        data-testid="equity-attribution-card"
        className="grid grid-cols-2 gap-2 px-4 py-2.5 sm:grid-cols-4 xl:grid-cols-8"
      >
        {metrics.map((m) => {
          const val = typeof m.value === 'number' && Number.isFinite(m.value) ? m.value : null
          const formatted = signedUsd(val)
          const valueCls = m.highlightDrift
            ? 'text-amber-300'
            : val === null
              ? 'text-muted'
              : toneClass[tone(val)]
          return (
            <div
              key={m.key}
              data-testid={`attr-${m.key}`}
              className={`min-w-0 rounded border px-2.5 py-1.5 ${
                m.highlightDrift
                  ? 'border-amber-500/40 bg-amber-500/10'
                  : 'border-line/70 bg-bg/50'
              }`}
            >
              <div className="truncate text-[10px] uppercase tracking-wider text-muted">
                {m.label}
              </div>
              <div className={`num mt-0.5 truncate text-sm font-semibold ${valueCls}`}>
                {formatted}
              </div>
            </div>
          )
        })}
      </div>
    </Card>
  )
}
