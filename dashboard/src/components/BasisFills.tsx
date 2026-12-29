import { useState } from 'react'
import { dateTime } from '../format'
import { useBasisFills } from '../queries'
import type { BasisFill, BasisFillCoverage } from '../types'
import { Card, ErrorNote, Side, Table, type Column } from './ui'

const columns: Column<BasisFill>[] = [
  { key: 'time', label: '交易所成交时间', render: (f) => dateTime(f.exchange_ts_ms) },
  { key: 'venue', label: '场所与腿', render: (f) => `${f.venue} · ${f.leg === 'primary' ? '主腿' : '对冲腿'}` },
  { key: 'side', label: '方向', render: (f) => <Side side={f.side} /> },
  { key: 'price', label: '成交价', render: (f) => `${f.price} ${f.quote_asset ?? '报价币未知'}` },
  { key: 'size', label: '成交量', render: (f) => f.size },
  { key: 'fee', label: '手续费', render: (f) => f.fee_amount == null ? '—' :
    `${f.fee_amount} ${f.fee_asset ?? '单位未知'}${f.fee_source === 'rate_derived' ? '（费率估算）' : ''}` },
  { key: 'order', label: '订单标识', render: (f) => f.order_id_source === 'legacy_reference'
    ? `${f.order_id}（历史交易引用）` : f.order_id },
  { key: 'trade', label: '交易所成交 ID', render: (f) => f.trade_id },
]

const pageButton = 'rounded bg-panel-2 px-2.5 py-1 text-text hover:bg-line'

export function BasisCoverage({ evidence }: { evidence: BasisFillCoverage }) {
  const gaps = evidence.hedge.lighter_fill_gaps
  return (
    <div className="px-4 py-2 text-xs text-muted">
      <p>全会话成交覆盖</p>
      {(['primary', 'hedge'] as const).map((leg) => {
        const detail = evidence[leg]
        return (
          <div key={leg}>
            <p>
              {leg === 'primary' ? '主腿' : '对冲腿'} · {detail.coverage === 'partial'
                ? `已记录 ${detail.observed_count} 笔，覆盖不完整` : '逐笔来源尚未接入'}
            </p>
            {Boolean(detail.conflicted_count) && (
              <p className="text-warn">{detail.conflicted_count} 笔成交证据冲突，已从明细和小计排除</p>
            )}
            {detail.history_recheck_pending ? (
              <p className="text-warn">历史成交记录待重核，USD 小计暂不可用</p>
            ) : (
              <>
                {detail.observed_notional_usd_exact != null && (
                  <p>已记录成交额 {detail.observed_notional_usd_exact} USD（{detail.usd_count} 笔）</p>
                )}
                {detail.observed_fees_usd_exact != null && (
                  <p>已确认手续费 {detail.observed_fees_usd_exact} USD（{detail.usd_fee_count} 笔）</p>
                )}
              </>
            )}
          </div>
        )
      })}
      {gaps === null ? (
        <p>停机时 Lighter 成交核验队列统计未知</p>
      ) : gaps && (
        <p className={Object.values(gaps).some((count) => count > 0) ? 'text-warn' : undefined}>
          停机时 Lighter 成交核验队列 · 待核验订单 {gaps.pending_orders} 笔
          {' '}· 已过期订单 {gaps.expired_orders} 笔 · 订单冲突 {gaps.conflicting_orders} 笔
          {' '}· 入队溢出 {gaps.queue_overflow_attempts} 次
        </p>
      )}
    </div>
  )
}

export function BasisFills({ session, coverage }: { session: string; coverage: BasisFillCoverage }) {
  const [cursors, setCursors] = useState<number[]>([])
  const beforeOffset = cursors.at(-1)
  const { data, error } = useBasisFills(session, beforeOffset)
  const page = error ? undefined : data
  const next = page?.nextBeforeOffset
  const evidence = page?.coverage ?? coverage
  const pending = evidence.primary.history_recheck_pending || evidence.hedge.history_recheck_pending
  return (
    <Card
      title={pending ? '历史重核中的逐笔成交' : '已核验的逐笔成交'}
      right={
        <nav aria-label="成交翻页" className="flex flex-wrap items-center gap-2 text-xs">
          <span aria-live="polite" className="text-muted">
            {beforeOffset == null ? '最新成交' : '历史成交'}
            {page && ` · 本页 ${page.fills.length} 笔`}
          </span>
          {beforeOffset != null && (
            <button type="button" className={pageButton} onClick={() => setCursors([])}>
              返回最新
            </button>
          )}
          {cursors.length > 1 && (
            <button type="button" className={pageButton} onClick={() => setCursors(cursors.slice(0, -1))}>
              上一页
            </button>
          )}
          {next != null && (
            <button type="button" className={pageButton} onClick={() => setCursors([...cursors, next])}>
              更早成交
            </button>
          )}
        </nav>
      }
    >
      <BasisCoverage evidence={evidence} />
      <ErrorNote error={error} />
      {!error && (
        <Table
          key={beforeOffset ?? 'latest'}
          caption={pending ? '待重核的成交明细' : '已核验的成交明细'}
          columns={columns}
          rows={page?.fills ?? []}
          rowKey={(f) => `${f.session_id}:${f.offset}`}
          empty={page ? '尚无可展示的成交记录' : '正在加载成交记录…'}
          maxHeight="max-h-[28rem]"
        />
      )}
    </Card>
  )
}
