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
  { key: 'fee', label: '交易所手续费', render: (f) => f.fee_amount == null ? '—' : `${f.fee_amount} ${f.fee_asset ?? '单位未知'}` },
  { key: 'order', label: '交易所订单 ID', render: (f) => f.order_id },
  { key: 'trade', label: '交易所成交 ID', render: (f) => f.trade_id },
]

export function BasisFills({ session, coverage }: { session: string; coverage: BasisFillCoverage }) {
  const { data, error } = useBasisFills(session)
  const evidence = data?.coverage ?? coverage
  return <Card title="已核验的逐笔成交">
    <div className="px-4 py-2 text-xs text-muted">
      {(['primary', 'hedge'] as const).map((leg) => (
        <p key={leg}>{leg === 'primary' ? '主腿' : '对冲腿'} · {evidence[leg].coverage === 'partial'
          ? `已记录 ${evidence[leg].observed_count} 笔，覆盖不完整` : '逐笔来源尚未接入'}</p>
      ))}
    </div>
    <ErrorNote error={error} />
    <Table caption="已核验的逐笔成交" columns={columns} rows={data?.fills ?? []}
      rowKey={(f) => `${f.session_id}:${f.offset}`} empty="尚无可展示的成交记录" maxHeight="max-h-[28rem]" />
  </Card>
}
