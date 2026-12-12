import { useMemo } from 'react'
import { DASH, num } from '../format'
import type { CoverageResp, CoverageRow } from '../types'
import { Card, Empty, ErrorNote } from './ui'

export interface CoverageHeatmapProps {
  data: CoverageResp | undefined
  isLoading?: boolean
  error?: unknown
}

const FORBIDDEN_HOLD_OUT_RE = /w(?:indow)?[-_]?4[1-6]|hold[-_]?out|sealed|vault/i

const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' })

type CellStatus = 'healthy' | 'degraded' | 'missing'

function isValidNonEmptyString(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0
}

function isForbiddenRow(row: unknown): boolean {
  if (!row || typeof row !== 'object') return true
  const rec = row as Record<string, unknown>
  if (
    !isValidNonEmptyString(rec.window) ||
    !isValidNonEmptyString(rec.venue) ||
    !isValidNonEmptyString(rec.stream)
  ) {
    return true
  }
  return (
    FORBIDDEN_HOLD_OUT_RE.test(rec.window) ||
    FORBIDDEN_HOLD_OUT_RE.test(rec.venue) ||
    FORBIDDEN_HOLD_OUT_RE.test(rec.stream)
  )
}

function effectiveStatus(row: CoverageRow): CellStatus {
  if (!Number.isFinite(row.coverage_pct)) return 'missing'
  if (row.status === 'missing' || row.coverage_pct < 95) return 'missing'
  if (row.status === 'degraded' || row.coverage_pct < 99) return 'degraded'
  return 'healthy'
}

const CELL_TONE: Record<CellStatus, string> = {
  healthy: 'border-emerald-500/35 bg-emerald-500/15 text-emerald-300',
  degraded: 'border-amber-500/35 bg-amber-500/15 text-amber-300',
  missing: 'border-rose-500/35 bg-rose-500/15 text-rose-300',
}

function formatGap(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return DASH
  if (ms < 1000) return `${Math.round(ms)}ms`
  return `${(ms / 1000).toFixed(1)}s`
}

export function CoverageHeatmap({ data, isLoading, error }: CoverageHeatmapProps) {
  const { safeRows, blockedCount, scopeValid } = useMemo(() => {
    if (!data) return { safeRows: [] as CoverageRow[], blockedCount: 0, scopeValid: true }
    if (data.scope !== 'selection_dev_only' || data.sealed_holdout_excluded !== true) {
      return {
        safeRows: [] as CoverageRow[],
        blockedCount: Array.isArray(data.rows) ? data.rows.length : 1,
        scopeValid: false,
      }
    }
    const rawRows = Array.isArray(data.rows) ? data.rows : []
    const allowed: CoverageRow[] = []
    let blocked = 0
    for (const row of rawRows) {
      if (isForbiddenRow(row)) {
        blocked += 1
        continue
      }
      allowed.push(row)
    }
    return { safeRows: allowed, blockedCount: blocked, scopeValid: true }
  }, [data])

  const { windows, seriesKeys, cellMap } = useMemo(() => {
    const winSet = new Set<string>()
    const keySet = new Map<string, { venue: string; stream: string }>()
    const map = new Map<string, CoverageRow>()

    for (const row of safeRows) {
      winSet.add(row.window)
      const seriesKey = `${row.venue}::${row.stream}`
      if (!keySet.has(seriesKey)) {
        keySet.set(seriesKey, { venue: row.venue, stream: row.stream })
      }
      map.set(`${seriesKey}::${row.window}`, row)
    }

    const sortedWindows = [...winSet].sort((a, b) => collator.compare(a, b))
    const sortedSeries = [...keySet.entries()]
      .sort(([, a], [, b]) => {
        const venueCmp = collator.compare(a.venue, b.venue)
        return venueCmp !== 0 ? venueCmp : collator.compare(a.stream, b.stream)
      })
      .map(([key, meta]) => ({ key, ...meta }))

    return { windows: sortedWindows, seriesKeys: sortedSeries, cellMap: map }
  }, [safeRows])

  const unavailable = !data || data.available === false || !scopeValid || safeRows.length === 0

  return (
    <Card
      title="湖仓数据覆盖率热力图 (Venue × Window Coverage)"
      right={
        scopeValid ? (
          <div className="flex flex-wrap items-center gap-2">
            <span
              data-testid="coverage-scope-badge"
              className="inline-flex items-center rounded bg-emerald-500/15 px-2 py-0.5 text-[11px] font-semibold tracking-wide text-emerald-300 ring-1 ring-inset ring-emerald-500/35"
            >
              selection_dev ONLY · W41–W43 SEALED
            </span>
            {data?.generated_at && (
              <span className="num text-[11px] text-muted">更新于 {data.generated_at}</span>
            )}
          </div>
        ) : (
          <span
            data-testid="coverage-scope-rejected"
            className="inline-flex items-center rounded bg-rose-500/15 px-2 py-0.5 text-[11px] font-semibold tracking-wide text-rose-300 ring-1 ring-inset ring-rose-500/35"
          >
            SCOPE REJECTED
          </span>
        )
      }
    >
      <ErrorNote error={error} />

      {blockedCount > 0 && (
        <div
          role="alert"
          data-testid="coverage-guard-alert"
          className="border-b border-amber-500/40 bg-amber-500/10 px-4 py-1.5 text-xs text-amber-300"
        >
          安全护栏已过滤 {blockedCount} 条非 selection_dev 范围记录。
        </div>
      )}

      {isLoading && !data ? (
        <Empty>正在加载 selection_dev 数据覆盖率…</Empty>
      ) : unavailable ? (
        <Empty>
          <span data-testid="coverage-empty-state">
            {!scopeValid
              ? '数据覆盖率响应未通过 selection_dev 范围校验，已按安全策略拒绝渲染。'
              : '暂无 selection_dev 数据覆盖率快照（未配置 ALEPH_DEV_COVERAGE_PATH 或尚无窗口数据）。'}
          </span>
        </Empty>
      ) : (
        <div className="space-y-2.5 p-3">
          <div className="flex flex-wrap items-center justify-between gap-2 px-1 text-[11px] text-muted">
            <span>单元格展示：覆盖率 (%) · 缺口数 / 最大缺口时长（悬停查看完整行数与毫秒）</span>
            <div className="flex flex-wrap items-center gap-3">
              <span className="inline-flex items-center gap-1.5">
                <span className="size-2 rounded-xs bg-emerald-400" aria-hidden="true" />
                Healthy (&gt;=99%)
              </span>
              <span className="inline-flex items-center gap-1.5">
                <span className="size-2 rounded-xs bg-amber-400" aria-hidden="true" />
                Degraded (95–99%)
              </span>
              <span className="inline-flex items-center gap-1.5">
                <span className="size-2 rounded-xs bg-rose-400" aria-hidden="true" />
                Missing (&lt;95%)
              </span>
            </div>
          </div>

          <div className="table-scroll">
            <table
              data-testid="coverage-heatmap-table"
              className="w-full min-w-max border-collapse text-xs"
            >
              <caption className="sr-status">selection_dev 交易所与时间窗口数据覆盖率矩阵</caption>
              <thead>
                <tr className="text-[11px] uppercase tracking-wider text-muted">
                  <th
                    scope="col"
                    className="border-b border-line px-3 py-2 text-left font-medium whitespace-nowrap"
                  >
                    交易所 / 数据流
                  </th>
                  {windows.map((win) => (
                    <th
                      key={win}
                      scope="col"
                      className="num border-b border-line px-2.5 py-2 text-center font-medium whitespace-nowrap"
                    >
                      {win}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {seriesKeys.map(({ key, venue, stream }) => (
                  <tr key={key} className="border-b border-line/60 last:border-b-0">
                    <th
                      scope="row"
                      className="px-3 py-2 text-left font-medium whitespace-nowrap text-text"
                    >
                      <span>{venue}</span>
                      <span className="ml-1.5 rounded bg-panel-2 px-1.5 py-0.5 font-mono text-[10px] text-muted">
                        {stream}
                      </span>
                    </th>
                    {windows.map((win) => {
                      const cell = cellMap.get(`${key}::${win}`)
                      if (!cell) {
                        return (
                          <td key={win} className="px-1.5 py-1.5 text-center">
                            <div
                              data-testid={`coverage-cell-${venue}-${stream}-${win}`}
                              data-status="missing"
                              className="num rounded border border-line/50 bg-bg/50 px-2 py-1.5 text-[11px] text-muted"
                              title={`${venue} / ${stream} · ${win}: no data`}
                            >
                              {DASH}
                            </div>
                          </td>
                        )
                      }
                      const st = effectiveStatus(cell)
                      const tooltip = `${venue} / ${stream} · ${win} | coverage: ${num(cell.coverage_pct, 2)}% | gaps: ${cell.gap_count} | max_gap_ms: ${cell.max_gap_ms}ms | rows: ${num(cell.row_count, 0)}`
                      return (
                        <td key={win} className="px-1.5 py-1.5 text-center">
                          <div
                            data-testid={`coverage-cell-${venue}-${stream}-${win}`}
                            data-status={st}
                            title={tooltip}
                            className={`num rounded border px-2 py-1 ${CELL_TONE[st]}`}
                          >
                            <div className="font-semibold">{num(cell.coverage_pct, 1)}%</div>
                            <div className="text-[10px] opacity-80">
                              {cell.gap_count}g · {formatGap(cell.max_gap_ms)}
                            </div>
                          </div>
                        </td>
                      )
                    })}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}
    </Card>
  )
}
