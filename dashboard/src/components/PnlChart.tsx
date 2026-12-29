import { useEffect, useMemo, useRef, useState } from 'react'
import {
  AreaSeries,
  ColorType,
  CrosshairMode,
  HistogramSeries,
  LineSeries,
  createChart,
  type IChartApi,
  type ISeriesApi,
  type UTCTimestamp,
} from 'lightweight-charts'
import { compactUsd, num, signedUsd } from '../format'
import { usePnl, type Bucket } from '../queries'
import { primaryVenueLabel } from '../analytics'
import { useNow } from '../clock'
import { Card, Empty, ErrorNote } from './ui'

const RANGES: { label: string; bucket: Bucket; span: number }[] = [
  { label: '6H', bucket: '1m', span: 6 * 3_600_000 },
  { label: '1D', bucket: '5m', span: 86_400_000 },
  { label: '7D', bucket: '1h', span: 7 * 86_400_000 },
  { label: '30D', bucket: '1d', span: 30 * 86_400_000 },
  { label: '全部', bucket: '1d', span: 0 },
]

const css = (name: string) => getComputedStyle(document.documentElement).getPropertyValue(name).trim()
const ts = (ms: number) => Math.floor(ms / 1000) as UTCTimestamp

export function PnlChart({
  active = true,
  sessionId,
  exchange,
  network,
}: {
  active?: boolean
  sessionId?: string
  exchange?: string | null
  network?: string | null
}) {
  const [range, setRange] = useState(1)
  const [showEquity, setShowEquity] = useState(true)
  const [showVolume, setShowVolume] = useState(false)
  const r = RANGES[range] ?? RANGES[1]!
  // Refresh the rolling window once a minute on the console's shared clock.
  const minute = Math.floor(useNow() / 60_000) * 60_000
  const since = r.span > 0 ? Math.max(0, minute - r.span) : 0
  const scope = network?.trim().toLowerCase() ?? 'mainnet'
  const { data: series, error } = usePnl(r.bucket, since, sessionId, active, scope)
  // The default network may switch between summary and series requests.
  const changedNetwork = series?.network != null && series.network !== scope
  const data = changedNetwork ? undefined : series
  const venue = primaryVenueLabel(sessionId, exchange)
  const host = useRef<HTMLDivElement>(null)
  const chart = useRef<IChartApi | null>(null)
  const pnl = useRef<ISeriesApi<'Area'> | null>(null)
  const equity = useRef<ISeriesApi<'Line'> | null>(null)
  const volume = useRef<ISeriesApi<'Histogram'> | null>(null)

  useEffect(() => {
    const el = host.current
    if (!el) return
    const c = createChart(el, {
      autoSize: true,
      layout: {
        background: { type: ColorType.Solid, color: 'transparent' },
        textColor: css('--color-muted') || '#7d8a9c',
        fontFamily: css('--font-mono'),
        fontSize: 11,
        attributionLogo: false,
      },
      grid: { vertLines: { color: '#1d253166' }, horzLines: { color: '#1d253166' } },
      crosshair: { mode: CrosshairMode.Normal },
      rightPriceScale: { borderColor: '#1d2531' },
      leftPriceScale: { visible: true, borderColor: '#1d2531' },
      timeScale: { borderColor: '#1d2531', timeVisible: true, secondsVisible: false },
      localization: { locale: 'zh-CN' },
    })
    pnl.current = c.addSeries(AreaSeries, {
      lineColor: '#5aa9ff',
      topColor: '#5aa9ff40',
      bottomColor: '#5aa9ff00',
      lineWidth: 2,
      priceScaleId: 'right',
      title: '累计净盈亏',
      priceFormat: { type: 'price', precision: 2, minMove: 0.01 },
    })
    equity.current = c.addSeries(LineSeries, {
      color: '#f5b84a',
      lineWidth: 1,
      lineStyle: 2,
      priceScaleId: 'left',
      title: '权益',
      priceFormat: { type: 'price', precision: 2, minMove: 0.01 },
    })
    volume.current = c.addSeries(HistogramSeries, {
      color: '#2ed3a040',
      priceScaleId: 'vol',
      title: '成交量',
      priceFormat: { type: 'volume' },
      visible: false,
    })
    c.priceScale('vol').applyOptions({
      scaleMargins: { top: 0.78, bottom: 0 },
    })
    chart.current = c
    return () => {
      c.remove()
      chart.current = null
    }
  }, [])

  useEffect(() => {
    if (!pnl.current || !equity.current || !volume.current) return
    const rows = data?.pnl ?? []
    // Unknown PnL is not plotted: the buckets stay, the curve does not.
    pnl.current.setData(
      rows.flatMap((p) => (p.cumulative === null ? [] : [{ time: ts(p.t), value: p.cumulative }])),
    )
    const equityRows = sessionId || data?.equity_session_id ? data?.equity ?? [] : []
    equity.current.setData(equityRows.map((p) => ({ time: ts(p.t), value: p.equity })))
    volume.current.setData(
      rows.map((p) => ({
        time: ts(p.t),
        value: p.volume,
        color: p.net === null ? '#7d8a9c40' : p.net >= 0 ? '#2ed3a045' : '#f0596b45',
      })),
    )
    chart.current?.timeScale().fitContent()
  }, [data, sessionId])

  useEffect(() => {
    equity.current?.applyOptions({ visible: showEquity })
    chart.current?.applyOptions({ leftPriceScale: { visible: showEquity, borderColor: '#1d2531' } })
  }, [showEquity])

  useEffect(() => {
    volume.current?.applyOptions({ visible: showVolume })
  }, [showVolume])

  const windowStats = useMemo(() => {
    const rows = data?.pnl ?? []
    if (rows.length === 0) return null
    let vol = 0
    let fills = 0
    let netDelta: number | null = 0
    for (const row of rows) {
      vol += row.volume
      fills += row.fills
      if (row.net === null) netDelta = null
      else if (netDelta !== null) netDelta += row.net
    }
    return { vol, fills, netDelta }
  }, [data])

  const empty = data && data.pnl.length === 0 && data.equity.length === 0
  const incompleteWindow = data?.window_ledger_missing ?? data?.pnl.some((p) => p.net === null)
  return (
    <Card
      title={sessionId ? `${venue} 累计净盈亏 / 权益（当前固定会话）` : '全场所累计净盈亏 / 最新会话权益'}
      right={
        <div className="flex flex-wrap items-center gap-2">
          <div className="flex rounded-md bg-bg p-0.5 text-xs">
            <button
              type="button"
              onClick={() => setShowEquity((v) => !v)}
              className={`rounded px-2 py-0.5 ${showEquity ? 'bg-panel-2 text-warn' : 'text-muted hover:text-text'}`}
            >
              权益线
            </button>
            <button
              type="button"
              onClick={() => setShowVolume((v) => !v)}
              className={`rounded px-2 py-0.5 ${showVolume ? 'bg-panel-2 text-up' : 'text-muted hover:text-text'}`}
            >
              分桶量
            </button>
          </div>
          <div className="flex rounded-md bg-bg p-0.5 text-xs">
            {RANGES.map((x, i) => (
              <button
                key={x.label}
                type="button"
                onClick={() => setRange(i)}
                className={`rounded px-2 py-0.5 ${i === range ? 'bg-panel-2 text-text' : 'text-muted hover:text-text'}`}
              >
                {x.label}
              </button>
            ))}
          </div>
        </div>
      }
    >
      <ErrorNote error={error} />
      {changedNetwork && <p className="px-4 pt-2 text-xs text-warn">会话网络已变化，等待数据刷新。</p>}
      {(data?.cumulative_ledger_missing ?? data?.pnl.some((p) => p.cumulative === null)) && (
        <p className="px-4 pt-2 text-xs text-warn">{sessionId ? venue + ' ' : '部分会话'}主账本缺失，累计净盈亏不可用</p>
      )}
      <div className="relative h-80">
        <div ref={host} className="absolute inset-0" />
        {empty && (
          <div className="absolute inset-0 grid place-items-center">
            <Empty>{incompleteWindow ? '该时段成交账本不完整，暂无可绘制的观测' : '该时间范围内暂无成交或快照'}</Empty>
          </div>
        )}
      </div>
      {windowStats && (
        <div className="num flex flex-wrap items-center gap-x-5 gap-y-1 border-t border-line px-4 py-2 text-xs text-muted">
          <span>
            区间已实现变动：
            <span
              className={
                windowStats.netDelta === null
                  ? 'text-muted'
                  : windowStats.netDelta >= 0
                    ? 'text-up'
                    : 'text-down'
              }
            >
              {' '}
              {signedUsd(windowStats.netDelta)}
            </span>
          </span>
          <span>
            区间 {venue} {incompleteWindow ? '已记录成交额' : '成交额'}：{compactUsd(windowStats.vol)}
          </span>
          <span>区间{incompleteWindow ? '已记录成交笔数' : '成交笔数'}：{num(windowStats.fills, 0)}</span>
        </div>
      )}
    </Card>
  )
}
