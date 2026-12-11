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

export function BasisFills({ session, coverage }: { session: string; coverage: BasisFillCoverage }) {
  const { data, error } = useBasisFills(session)
  const evidence = data?.coverage ?? coverage
  return <Card title={evidence.primary.history_recheck_pending || evidence.hedge.history_recheck_pending
    ? '历史重核中的逐笔成交' : '已核验的逐笔成交'}>
    <div className="px-4 py-2 text-xs text-muted">
      {(['primary', 'hedge'] as const).map((leg) => (
        <div key={leg}>
          <p>{leg === 'primary' ? '主腿' : '对冲腿'} · {evidence[leg].coverage === 'partial'
            ? `已记录 ${evidence[leg].observed_count} 笔，覆盖不完整` : '逐笔来源尚未接入'}</p>
          {Boolean(evidence[leg].conflicted_count) && <p className="text-warn">{evidence[leg].conflicted_count} 笔成交证据冲突，已从明细和小计排除</p>}
          {evidence[leg].history_recheck_pending && <p className="text-warn">历史成交记录待重核，USD 小计暂不可用</p>}
          {evidence[leg].observed_notional_usd_exact != null && <p>已记录成交额 {evidence[leg].observed_notional_usd_exact} USD（{evidence[leg].usd_count} 笔）</p>}
          {evidence[leg].observed_fees_usd_exact != null && <p>已确认手续费 {evidence[leg].observed_fees_usd_exact} USD（{evidence[leg].usd_fee_count} 笔）</p>}
        </div>
      ))}
    </div>
    <ErrorNote error={error} />
    <Table caption="已核验的逐笔成交" columns={columns} rows={data?.fills ?? []}
      rowKey={(f) => `${f.session_id}:${f.offset}`} empty="尚无可展示的成交记录" maxHeight="max-h-[28rem]" />
  </Card>
}
