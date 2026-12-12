import { useMemo, useState, type ChangeEvent } from 'react'
import sampleBundle from '../fixtures/research_tearsheets_sample.json'
import { bps, compactUsd, DASH, num, pct, signedUsd, toneClass, usd } from '../format'
import { useCoverage } from '../queries'
import {
  filterByTrack,
  parseResearchJsonText,
  parseResearchPayload,
  summarizeTrackIsolation,
  verdictTone,
  type BreakerAttackEntry,
  type CostSweepRow,
  type NormalizedResearchRun,
} from '../research'
import { CoverageHeatmap } from './CoverageHeatmap'
import { Badge, Card, Empty, Signed, Table, type Column } from './ui'

const INITIAL_RUNS = parseResearchPayload(sampleBundle)

function fmtOptNum(v: number | null, digits = 2): string {
  return v === null ? DASH : num(v, digits)
}

function fmtOptSignedUsd(v: number | null, digits = 2): string {
  return v === null ? DASH : signedUsd(v, digits)
}

function fmtOptBps(v: number | null, digits = 2): string {
  return v === null ? DASH : bps(v, digits)
}

function CurveSvg({
  values,
  labels,
  title,
  unit,
  invertGood,
}: {
  values: readonly number[]
  labels: readonly string[]
  title: string
  unit: 'usd' | 'pct'
  invertGood?: boolean
}) {
  if (values.length === 0) {
    return (
      <div className="rounded border border-dashed border-line/80 px-3 py-6 text-center text-xs text-muted">
        当前 JSON 未包含窗口序列数据（仅支持摘要/Breaker 视图）
      </div>
    )
  }

  const w = 520
  const h = 156
  const padL = 52
  const padR = 14
  const padT = 16
  const padB = 26
  const innerW = w - padL - padR
  const innerH = h - padT - padB

  const rawMin = Math.min(...values, 0)
  const rawMax = Math.max(...values, 0)
  const span = rawMax - rawMin || 1
  const yFor = (val: number) => padT + ((rawMax - val) / span) * innerH
  const xFor = (idx: number) =>
    values.length === 1 ? padL + innerW / 2 : padL + (idx / (values.length - 1)) * innerW

  const points = values.map((v, i) => `${xFor(i).toFixed(1)},${yFor(v).toFixed(1)}`).join(' ')
  const zeroY = yFor(0)
  const lastVal = values[values.length - 1] ?? 0
  const strokeColor = invertGood
    ? lastVal < -0.5
      ? '#f85149'
      : '#d29922'
    : lastVal >= 0
      ? '#3fb950'
      : '#f85149'

  const fmtTick = (v: number) => (unit === 'usd' ? signedUsd(v, 2) : `${num(v, 2)}%`)

  return (
    <figure className="space-y-1">
      <figcaption className="flex items-center justify-between text-[11px] text-muted">
        <span>{title}</span>
        <span className="num text-text">
          最新：{unit === 'usd' ? signedUsd(lastVal, 2) : `${num(lastVal, 2)}%`}
        </span>
      </figcaption>
      <svg
        viewBox={`0 0 ${w} ${h}`}
        role="img"
        aria-label={`${title}，共 ${values.length} 个连续窗口`}
        className="h-40 w-full overflow-visible rounded border border-line/70 bg-bg/60"
      >
        <title>{title}</title>
        <line
          x1={padL}
          y1={zeroY}
          x2={w - padR}
          y2={zeroY}
          stroke="currentColor"
          strokeOpacity={0.25}
          strokeDasharray="3 3"
        />
        <text
          x={padL - 6}
          y={padT + 4}
          textAnchor="end"
          className="fill-muted text-[10px]"
        >
          {fmtTick(rawMax)}
        </text>
        <text
          x={padL - 6}
          y={h - padB}
          textAnchor="end"
          className="fill-muted text-[10px]"
        >
          {fmtTick(rawMin)}
        </text>
        {values.length > 1 && (
          <polyline
            fill="none"
            stroke={strokeColor}
            strokeWidth={2}
            strokeLinejoin="round"
            strokeLinecap="round"
            points={points}
          />
        )}
        {values.map((v, i) => (
          <g key={`${labels[i] ?? i}`}>
            <circle cx={xFor(i)} cy={yFor(v)} r={3.5} fill={strokeColor}>
              <title>{`${labels[i] ?? `W${i + 1}`}: ${fmtTick(v)}`}</title>
            </circle>
            <text
              x={xFor(i)}
              y={h - 8}
              textAnchor="middle"
              className="fill-muted text-[10px]"
            >
              {labels[i] ?? `W${i + 1}`}
            </text>
          </g>
        ))}
      </svg>
    </figure>
  )
}

export function ResearchPanel({ active = false }: { active?: boolean } = {}) {
  const coverage = useCoverage(active)
  const [runs, setRuns] = useState<NormalizedResearchRun[]>(INITIAL_RUNS)
  const [sourceLabel, setSourceLabel] = useState('内置合成三赛道样本（Synthetic Sample）')
  const [trackFilter, setTrackFilter] = useState<string>('ALL')
  const [selectedRunId, setSelectedRunId] = useState<string | null>(INITIAL_RUNS[0]?.id ?? null)
  const [pasteOpen, setPasteOpen] = useState(false)
  const [pasteDraft, setPasteDraft] = useState('')
  const [parseError, setParseError] = useState<string | null>(null)
  const [statusNote, setStatusNote] = useState('')

  const trackSummaries = useMemo(() => summarizeTrackIsolation(runs), [runs])
  const filteredRuns = useMemo(() => filterByTrack(runs, trackFilter), [runs, trackFilter])

  const activeRun = useMemo(() => {
    return filteredRuns.find((r) => r.id === selectedRunId) ?? filteredRuns[0] ?? null
  }, [filteredRuns, selectedRunId])

  const handleTrackFilter = (nextTrack: string, label: string) => {
    setTrackFilter(nextTrack)
    const nextList = filterByTrack(runs, nextTrack)
    setSelectedRunId(nextList[0]?.id ?? null)
    setStatusNote(`已切换到 ${label}，共 ${nextList.length} 条研究记录`)
  }

  const handleLoadSample = () => {
    setRuns(INITIAL_RUNS)
    setTrackFilter('ALL')
    setSelectedRunId(INITIAL_RUNS[0]?.id ?? null)
    setSourceLabel('内置合成三赛道样本（Synthetic Sample）')
    setParseError(null)
    setStatusNote(`已恢复内置三赛道合成样本，共 ${INITIAL_RUNS.length} 条记录`)
  }

  const handleApplyRawJson = (rawText: string, originLabel: string) => {
    try {
      const parsed = parseResearchJsonText(rawText)
      setRuns(parsed)
      setTrackFilter('ALL')
      setSelectedRunId(parsed[0]?.id ?? null)
      setSourceLabel(originLabel)
      setParseError(null)
      setPasteOpen(false)
      setStatusNote(`已载入 ${originLabel}，共 ${parsed.length} 条研究记录`)
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err)
      setParseError(msg)
      setStatusNote(`研究 JSON 解析失败：${msg}`)
    }
  }

  const handleFileUpload = async (e: ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0]
    e.target.value = ''
    if (!file) return
    try {
      const text = await file.text()
      handleApplyRawJson(text, `文件：${file.name}`)
    } catch (err) {
      setParseError(err instanceof Error ? err.message : String(err))
    }
  }

  const runColumns: Column<NormalizedResearchRun>[] = [
    {
      key: 'track',
      label: '赛道（严禁交叉补贴）',
      sortValue: (r) => r.trackBadge.label,
      render: (r) => <Badge tone={r.trackBadge.tone}>{r.trackBadge.label}</Badge>,
    },
    {
      key: 'arm',
      label: '策略臂 / 配置',
      sortValue: (r) => r.selectedArm,
      render: (r) => (
        <button
          type="button"
          onClick={() => {
            setSelectedRunId(r.id)
            setStatusNote(`正在查看 ${r.selectedArm} 详情`)
          }}
          className="text-left font-mono text-xs text-accent underline-offset-2 hover:underline"
        >
          {r.selectedArm}
        </button>
      ),
    },
    {
      key: 'windows',
      label: '窗口数',
      align: 'right',
      sortValue: (r) => r.windowCount,
      render: (r) => (r.windowCount === null ? DASH : String(r.windowCount)),
    },
    {
      key: 'pnl',
      label: '净现金 (USD)',
      align: 'right',
      sortValue: (r) => r.risk.totalPnlUsd,
      render: (r) =>
        r.risk.totalPnlUsd === null ? (
          <span className="text-muted">{DASH}</span>
        ) : (
          <Signed value={r.risk.totalPnlUsd}>{signedUsd(r.risk.totalPnlUsd, 2)}</Signed>
        ),
    },
    {
      key: 'sortino',
      label: 'Sortino',
      align: 'right',
      sortValue: (r) => r.risk.sortino,
      render: (r) => fmtOptNum(r.risk.sortino, 2),
    },
    {
      key: 'hac',
      label: 'HAC t',
      align: 'right',
      sortValue: (r) => r.statistics.hacTStat,
      render: (r) => fmtOptNum(r.statistics.hacTStat, 2),
    },
    {
      key: 'ci_low',
      label: 'CI95 下界',
      align: 'right',
      sortValue: (r) => r.statistics.bootstrapCi95Lower,
      render: (r) => fmtOptSignedUsd(r.statistics.bootstrapCi95Lower, 2),
    },
    {
      key: 'dsr_eff',
      label: '有效 DSR',
      align: 'right',
      sortValue: (r) => r.statistics.dsrEffective,
      render: (r) => fmtOptNum(r.statistics.dsrEffective, 2),
    },
    {
      key: 'be_bps',
      label: '盈亏平衡滑点',
      align: 'right',
      sortValue: (r) => r.breakevenExtraBps,
      render: (r) => fmtOptBps(r.breakevenExtraBps, 2),
    },
    {
      key: 'breaker',
      label: 'Breaker 裁决',
      sortValue: (r) => r.breaker.verdict,
      render: (r) => <Badge tone={verdictTone(r.breaker.verdict)}>{r.breaker.verdict}</Badge>,
    },
    {
      key: 'admission',
      label: '准入状态',
      sortValue: (r) => r.recommendedStatus ?? '',
      render: (r) =>
        r.recommendedStatus ? (
          <Badge tone={verdictTone(r.recommendedStatus)}>{r.recommendedStatus}</Badge>
        ) : (
          <span className="text-muted">{DASH}</span>
        ),
    },
  ]

  const costColumns: Column<CostSweepRow>[] = [
    {
      key: 'extra_bps',
      label: '额外成本冲击',
      align: 'right',
      sortValue: (row) => row.extraBps,
      render: (row) => `+${num(row.extraBps, 1)} bps`,
    },
    {
      key: 'net_cash',
      label: '净现金 (USD)',
      align: 'right',
      sortValue: (row) => row.netCashUsd,
      render: (row) =>
        row.netCashUsd === null ? (
          <span className="text-muted">{DASH}</span>
        ) : (
          <Signed value={row.netCashUsd}>{signedUsd(row.netCashUsd, 2)}</Signed>
        ),
    },
    {
      key: 'cost_per_m',
      label: '每百万成交成本',
      align: 'right',
      sortValue: (row) => row.costPerMillionUsd,
      render: (row) =>
        row.costPerMillionUsd === null ? DASH : usd(row.costPerMillionUsd, 1),
    },
  ]

  const breakerColumns: Column<BreakerAttackEntry>[] = [
    {
      key: 'attack',
      label: '攻击编号',
      sortValue: (a) => a.attack,
      render: (a) => <span className="font-mono text-xs text-text">{a.attack}</span>,
    },
    {
      key: 'name',
      label: '压力维度',
      sortValue: (a) => a.name,
      render: (a) => a.name,
    },
    {
      key: 'status',
      label: '状态',
      sortValue: (a) => a.status,
      render: (a) => <Badge tone={verdictTone(a.status)}>{a.status}</Badge>,
    },
    {
      key: 'metrics',
      label: '关键观测指标',
      render: (a) => {
        const pairs = Object.entries(a.metrics)
        if (pairs.length === 0) return <span className="text-muted">{DASH}</span>
        return (
          <span className="font-mono text-xs text-muted">
            {pairs.map(([k, v]) => `${k}=${v === null ? DASH : String(v)}`).join(' · ')}
          </span>
        )
      },
    },
    {
      key: 'counterexamples',
      label: '反例 / 拒绝证据',
      render: (a) =>
        a.counterexamples.length === 0 ? (
          <span className="text-muted">无反例</span>
        ) : (
          <span className="text-xs text-down">{a.counterexamples.join('；')}</span>
        ),
    },
  ]

  return (
    <div className="space-y-3 pt-1">
      <div role="status" className="sr-status">
        {statusNote}
      </div>

      {/* Controls & Strict Schema Loader */}
      <Card
        title="离线 TearSheet 与 5-Attack Breaker 审阅台"
        right={<Badge tone="info">{sourceLabel}</Badge>}
      >
        <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-xs">
          <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label="按赛道筛选">
            <button
              type="button"
              aria-pressed={trackFilter === 'ALL'}
              onClick={() => handleTrackFilter('ALL', '全部赛道')}
              className={`rounded border px-2.5 py-1 transition-colors ${
                trackFilter === 'ALL'
                  ? 'border-accent bg-accent/15 text-text'
                  : 'border-line bg-bg text-muted hover:text-text'
              }`}
            >
              全部赛道 ({runs.length})
            </button>
            {trackSummaries.map((s) => (
              <button
                key={s.trackId}
                type="button"
                aria-pressed={trackFilter === s.trackId}
                onClick={() => handleTrackFilter(s.trackId, s.label)}
                className={`rounded border px-2.5 py-1 transition-colors ${
                  trackFilter === s.trackId
                    ? 'border-accent bg-accent/15 text-text'
                    : 'border-line bg-bg text-muted hover:text-text'
                }`}
              >
                {s.label} ({s.runCount})
              </button>
            ))}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <button
              type="button"
              onClick={handleLoadSample}
              className="rounded border border-line bg-panel-2 px-2.5 py-1 text-text hover:border-accent"
            >
              重置合成样本
            </button>
            <label className="cursor-pointer rounded border border-line bg-panel-2 px-2.5 py-1 text-text hover:border-accent">
              <span>导入 JSON 文件</span>
              <input
                type="file"
                accept=".json,application/json"
                onChange={handleFileUpload}
                className="sr-only"
              />
            </label>
            <button
              type="button"
              aria-expanded={pasteOpen}
              onClick={() => setPasteOpen((prev) => !prev)}
              className="rounded border border-line bg-panel-2 px-2.5 py-1 text-text hover:border-accent"
            >
              {pasteOpen ? '收起粘贴框' : '粘贴 TearSheet JSON'}
            </button>
          </div>
        </div>

        {pasteOpen && (
          <div className="space-y-2 border-t border-line px-4 py-3 text-xs">
            <label htmlFor="research-json-input" className="block text-muted">
              支持 `alephtx_quant_tearsheet_v1`、`alephtx_quant_research_run_v1`、`alephtx_quant_breaker_report_v1` 单对象、数组或{' '}
              <code>{'{ "runs": [...] }'}</code> 包：
            </label>
            <textarea
              id="research-json-input"
              rows={5}
              value={pasteDraft}
              onChange={(ev) => setPasteDraft(ev.target.value)}
              placeholder='{"schema": "alephtx_quant_tearsheet_v1", ...}'
              className="w-full rounded border border-line bg-bg p-2 font-mono text-xs text-text focus:border-accent focus:outline-none"
            />
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => handleApplyRawJson(pasteDraft, '手动粘贴 JSON')}
                className="rounded border border-accent bg-accent/20 px-3 py-1 text-text hover:bg-accent/30"
              >
                解析并渲染
              </button>
              <button
                type="button"
                onClick={() => {
                  setPasteDraft('')
                  setParseError(null)
                }}
                className="rounded border border-line px-3 py-1 text-muted hover:text-text"
              >
                清空
              </button>
            </div>
          </div>
        )}

        {parseError && (
          <div role="alert" className="border-t border-down/40 bg-down/10 px-4 py-2 text-xs text-down">
            解析错误：{parseError}
          </div>
        )}
      </Card>

      {/* selection_dev-Only Lakehouse Data Coverage Matrix (W41-W43 strictly excluded) */}
      <CoverageHeatmap
        data={coverage.data}
        isLoading={coverage.isLoading}
        error={coverage.error}
      />

      {/* Isolated Three-Track Summary Cards (no cross-track PnL or budget pooling) */}
      <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
        {trackSummaries.map((s) => (
          <Card
            key={s.trackId}
            title={s.label}
            right={<Badge tone={verdictTone(s.worstBreakerVerdict)}>{s.worstBreakerVerdict}</Badge>}
          >
            <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 px-4 py-2.5 text-xs">
              <div className="text-muted">独立净现金</div>
              <div
                className={`num text-right font-medium ${
                  s.totalPnlUsd === null ? 'text-muted' : toneClass[s.totalPnlUsd >= 0 ? 'up' : 'down']
                }`}
              >
                {fmtOptSignedUsd(s.totalPnlUsd, 2)}
              </div>
              <div className="text-muted">独立成交名义</div>
              <div className="num text-right text-text">
                {s.totalTradedNotionalUsd === null ? DASH : compactUsd(s.totalTradedNotionalUsd)}
              </div>
              <div className="text-muted">通过 / 熔断 / 拒收或未完</div>
              <div className="num text-right text-text">
                {s.passCount} / {s.failOrKillCount} / {s.rejectedOrIncompleteCount}（共 {s.runCount} 条）
              </div>
              <div className="text-muted">领先策略臂</div>
              <div className="truncate text-right font-mono text-text" title={s.bestArm ?? DASH}>
                {s.bestArm ?? DASH}
              </div>
            </div>
          </Card>
        ))}
      </div>

      {/* Runs Comparison Table */}
      <Card title="多赛道研究成绩单对比">
        <Table
          columns={runColumns}
          rows={filteredRuns}
          rowKey={(r) => r.id}
          highlightedRowKey={activeRun?.id}
          caption="各独立赛道 TearSheet、DSR 与 Breaker 裁决对比表"
          defaultSort={{ key: 'pnl', direction: 'descending' }}
          empty="当前筛选条件下无研究记录"
        />
      </Card>

      {/* Selected Run Deep TearSheet & 5-Attack Breaker Inspection */}
      {!activeRun ? (
        <Empty>请选择或导入一条研究 JSON 记录查看详情</Empty>
      ) : (
        <div className="space-y-3">
          <div className="grid grid-cols-1 gap-3 lg:grid-cols-2">
            <Card
              title={`资金曲线与回撤：${activeRun.selectedArm}`}
              right={<Badge tone={activeRun.trackBadge.tone}>{activeRun.trackBadge.label}</Badge>}
            >
              <div className="space-y-3 p-3">
                <CurveSvg
                  values={activeRun.cumulativeNetCashUsd}
                  labels={activeRun.windowIds}
                  title={activeRun.coverageSufficient10h === true ? "各 10 小时窗口累计净现金 (USD)" : "各观测窗口累计净现金 (USD)"}
                  unit="usd"
                />
                <CurveSvg
                  values={activeRun.underwaterPct}
                  labels={activeRun.windowIds}
                  title="连续窗口水下回撤 (%)"
                  unit="pct"
                  invertGood
                />
              </div>
            </Card>

            <Card
              title="稳健统计量（HAC / Bootstrap / DSR）与成本压力测试"
              right={
                <Badge tone={verdictTone(activeRun.breaker.verdict)}>
                  {activeRun.breaker.verdict}
                </Badge>
              }
            >
              <div className="space-y-3 p-3 text-xs">
                <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 rounded border border-line/70 bg-bg/50 px-3 py-2 sm:grid-cols-3">
                  <div>
                    <div className="text-muted">HAC t / SE</div>
                    <div className="num text-text">
                      {fmtOptNum(activeRun.statistics.hacTStat)} /{' '}
                      {fmtOptNum(activeRun.statistics.hacSe)}
                    </div>
                  </div>
                  <div>
                    <div className="text-muted">Block Bootstrap CI95</div>
                    <div className="num text-text">
                      [{fmtOptSignedUsd(activeRun.statistics.bootstrapCi95Lower)},{' '}
                      {fmtOptSignedUsd(activeRun.statistics.bootstrapCi95Upper)}]
                    </div>
                  </div>
                  <div>
                    <div className="text-muted">DSR (raw / eff)</div>
                    <div className="num text-text">
                      {fmtOptNum(activeRun.statistics.dsrRaw)} /{' '}
                      {fmtOptNum(activeRun.statistics.dsrEffective)}
                    </div>
                  </div>
                  <div>
                    <div className="text-muted">Sortino / Calmar</div>
                    <div className="num text-text">
                      {fmtOptNum(activeRun.risk.sortino)} / {fmtOptNum(activeRun.risk.calmar)}
                    </div>
                  </div>
                  <div>
                    <div className="text-muted">Ulcer / MaxDD</div>
                    <div className="num text-text">
                      {fmtOptNum(activeRun.risk.ulcerIndex)} /{' '}
                      {activeRun.risk.maxDrawdownPct === null
                        ? DASH
                        : pct(activeRun.risk.maxDrawdownPct / 100, 2)}
                    </div>
                  </div>
                  <div>
                    <div className="text-muted">盈亏平衡额外滑点</div>
                    <div className="num text-text">
                      {fmtOptBps(activeRun.breakevenExtraBps, 2)}
                    </div>
                  </div>
                </div>

                <Table
                  columns={costColumns}
                  rows={activeRun.costRows}
                  rowKey={(row) => String(row.extraBps)}
                  caption="额外滑点压力测试矩阵"
                  empty="该摘要格式不包含分档成本冲击表"
                />
              </div>
            </Card>
          </div>

          <Card
            title="5-Attack 对抗式 Breaker 明细与反例追踪"
            right={
              <span className="text-xs text-muted">
                Killed: {activeRun.breaker.killedAttacks.length} · NotEvaluated:{' '}
                {activeRun.breaker.notEvaluatedAttacks.length}
              </span>
            }
          >
            {activeRun.breaker.counterexamples.length > 0 && (
              <div className="border-b border-down/40 bg-down/10 px-4 py-2 text-xs text-down">
                <strong>核心熔断 / 拒绝证据：</strong>
                {activeRun.breaker.counterexamples.join(' ｜ ')}
              </div>
            )}
            <Table
              columns={breakerColumns}
              rows={activeRun.breaker.attacks}
              rowKey={(a) => a.attack}
              caption="五维对抗式 Breaker 攻击结果表"
              empty="该摘要未附带分项攻击记录"
            />
          </Card>
        </div>
      )}
    </div>
  )
}
