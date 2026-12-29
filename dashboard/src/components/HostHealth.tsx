import { num } from '../format'
import type { ClockStatus, CpuStatStatus, DiskStatus, FlywheelStatus } from '../types'
import { Badge, Card, type BadgeTone } from './ui'

const FLYWHEEL_LANES = ['bulk', 'crypto', 'rwa'] as const

const PHASE_LABELS: Record<string, string> = {
  seal: '封存',
  upload: '上传',
  readback: '整档回读',
}

const DISK_LEVELS = {
  critical: { tone: 'bad', label: '空间告急 · ' },
  warning: { tone: 'warn', label: '空间偏低 · ' },
  ok: { tone: 'ok', label: '' },
} as const

function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return '—'
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(2)} GiB`
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  return `${Math.round(bytes)} B`
}

function formatMs(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds)) return '—'
  const ms = seconds * 1000
  return `${ms >= 0 ? '+' : ''}${ms.toFixed(3)} ms`
}

function MetricRow({
  label,
  value,
  valueClass = '',
}: {
  label: string
  value: string
  valueClass?: string
}) {
  return (
    <div className="flex items-baseline justify-between gap-2 py-0.5 text-xs">
      <span className="text-muted">{label}</span>
      <span className={`num truncate text-text ${valueClass}`}>{value}</span>
    </div>
  )
}

export function HostHealth({
  clock,
  cpuStat,
  disk,
  flywheel,
}: {
  clock?: ClockStatus | null
  cpuStat?: CpuStatStatus | null
  disk?: DiskStatus | null
  flywheel?: FlywheelStatus | null
}) {
  const clockOk = clock?.state === 'ok'
  const clockSynced = clockOk && clock?.synchronized !== false
  const worstBoundMs =
    clock?.worst_case_utc_bound_ms != null && Number.isFinite(clock.worst_case_utc_bound_ms)
      ? clock.worst_case_utc_bound_ms
      : null
  const clockTone: BadgeTone = !clock
    ? 'idle'
    : !clockOk
      ? 'warn'
      : !clockSynced
        ? 'bad'
        : (worstBoundMs ?? 0) >= 50
          ? 'warn'
          : 'ok'

  const cpuOk = cpuStat?.state === 'ok'
  const cpuThrottled = cpuStat?.nr_throttled ?? 0
  const cpuTone: BadgeTone = !cpuStat ? 'idle' : !cpuOk ? 'warn' : cpuThrottled > 0 ? 'warn' : 'ok'

  // The monitor evaluates raw bytes against the correct threshold for this mount.
  const diskOk = disk?.state !== 'unavailable' && Number.isFinite(disk?.free_gib)
  const diskLevel = disk?.severity ? DISK_LEVELS[disk.severity] : undefined
  const diskTone: BadgeTone = disk && !diskOk ? 'warn' : diskLevel?.tone ?? 'idle'
  const usedPct = disk?.used_pct != null && Number.isFinite(disk.used_pct) ? Math.min(100, Math.max(0, disk.used_pct)) : null

  const fwProgress = flywheel?.progress
  const fwQueue = fwProgress?.queue
  const fwQuarantine = fwProgress?.quarantine
  const fwQuarantineUnavailable = fwQuarantine?.unavailable !== false
  const unavailableScopes = new Set([...(fwProgress?.unavailable ?? []), ...(fwQueue?.unavailable ?? [])])
  const fwJournalUnavailable = flywheel?.journal_state !== 'ok'
  const fwBackoffUnavailable = flywheel?.backoff_active == null ||
    (flywheel.backoff_state === 'unavailable' && !flywheel.backoff_expired_by_deadline)
  const fwIncomplete = fwQuarantineUnavailable || fwJournalUnavailable ||
    fwBackoffUnavailable || !fwQueue || unavailableScopes.size > 0
  const fwFailed = (flywheel?.upload_failure_count ?? 0) > 0 ||
    (flywheel?.seal_failure_count ?? 0) > 0 || (fwQueue?.rejected_count ?? 0) > 0
  const fwWarning = flywheel?.backoff_active
    ? 'Drive 退避中'
    : fwFailed
      ? '存在异常'
      : fwIncomplete ? '探针不可用' : null
  const quarantineValue = fwQuarantineUnavailable
    ? '不可用'
    : `${num(fwQuarantine?.file_count, 0)} (${formatBytes(fwQuarantine?.total_bytes)})`

  return (
    <Card title="宿主机健康与采集归档飞轮 (Clock / CPU / Disk / Flywheel)">
      <div className="grid grid-cols-1 gap-3 p-3 md:grid-cols-2 xl:grid-cols-4">
        {/* 1. Chrony Clock */}
        <div className="rounded-md border border-line bg-bg/60 p-3" data-testid="host-health-clock">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-xs font-semibold text-text">时钟同步 (Chrony)</span>
            <Badge tone={clockTone} dot={clockSynced}>
              {!clock ? '未上报' : !clockOk ? '不可用' : clockSynced ? '已同步' : '未同步'}
            </Badge>
          </div>
          {clockOk ? (
            <>
              <MetricRow label="System Offset" value={formatMs(clock.offset_s)} />
              <MetricRow
                label="最坏 UTC 误差界"
                value={worstBoundMs != null ? `${worstBoundMs.toFixed(2)} ms` : '—'}
                valueClass={(worstBoundMs ?? 0) >= 50 ? 'text-warn' : 'text-up'}
              />
              <MetricRow label="Root Delay" value={formatMs(clock.root_delay_s)} />
              <MetricRow label="Root Dispersion" value={formatMs(clock.root_dispersion_s)} />
              <MetricRow label="Leap Status" value={clock.leap_status ?? '—'} />
            </>
          ) : (
            <div className="text-xs text-muted">{clock?.error ? `错误：${clock.error}` : '等待时钟探针数据'}</div>
          )}
        </div>

        {/* 2. Cgroup v2 CPU Stat */}
        <div className="rounded-md border border-line bg-bg/60 p-3" data-testid="host-health-cpu">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-xs font-semibold text-text">CPU 节流 (cgroup v2)</span>
            <Badge tone={cpuTone}>
              {!cpuStat ? '未上报' : !cpuOk ? '不可用' : cpuThrottled > 0 ? '发生节流' : '无节流'}
            </Badge>
          </div>
          {cpuOk ? (
            <>
              <MetricRow
                label="节流次数 (nr_throttled)"
                value={num(cpuStat.nr_throttled, 0)}
                valueClass={cpuThrottled > 0 ? 'text-warn' : 'text-up'}
              />
              <MetricRow
                label="累计节流时长"
                value={cpuStat.throttled_ms != null ? `${num(cpuStat.throttled_ms, 2)} ms` : '—'}
                valueClass={(cpuStat.throttled_ms ?? 0) > 0 ? 'text-warn' : ''}
              />
              <MetricRow label="调度周期 (nr_periods)" value={num(cpuStat.nr_periods, 0)} />
              <MetricRow
                label="累计 CPU 耗时"
                value={
                  cpuStat.usage_usec != null && Number.isFinite(cpuStat.usage_usec)
                    ? `${num(cpuStat.usage_usec / 1_000_000, 2)} s`
                    : '—'
                }
              />
              <MetricRow label="路径" value={cpuStat.path ?? '—'} />
            </>
          ) : (
            <div className="text-xs text-muted">{cpuStat?.error ? `错误：${cpuStat.error}` : '等待 cgroup 探针数据'}</div>
          )}
        </div>

        {/* 3. Raw Disk Status */}
        <div className="rounded-md border border-line bg-bg/60 p-3" data-testid="host-health-disk">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-xs font-semibold text-text">磁盘空间 (Disk)</span>
            <Badge tone={diskTone}>
              {!disk ? '未上报' : !diskOk ? '不可用' : `${diskLevel?.label ?? ''}${num(disk.free_gib, 2)} GiB 可用`}
            </Badge>
          </div>
          {diskOk && disk ? (
            <>
              <MetricRow label="挂载路径" value={disk.path} />
              <MetricRow
                label="剩余 / 总容量"
                value={`${num(disk.free_gib, 2)} / ${num(disk.total_gib, 2)} GiB`}
                valueClass={diskTone === 'bad' ? 'text-down' : diskTone === 'warn' ? 'text-warn' : ''}
              />
              <MetricRow label="已用占比" value={usedPct != null ? `${usedPct.toFixed(1)}%` : '—'} />
              {usedPct != null && (
                <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-panel-2">
                  <div
                    className={`h-full ${
                      diskTone === 'bad' ? 'bg-down' : diskTone === 'warn' ? 'bg-warn' : 'bg-accent'
                    }`}
                    style={{ width: `${usedPct}%` }}
                  />
                </div>
              )}
            </>
          ) : (
            <div className="text-xs text-muted">{disk?.error ? `错误：${disk.error}` : '等待磁盘探针数据'}</div>
          )}
        </div>

        {/* 4. Flywheel Archive & Per-Lane Metrics */}
        <div className="rounded-md border border-line bg-bg/60 p-3" data-testid="host-health-flywheel">
          <div className="mb-2 flex items-center justify-between gap-2">
            <span className="text-xs font-semibold text-text">采集归档飞轮 (Flywheel)</span>
            <Badge tone={!flywheel ? 'idle' : fwWarning ? 'warn' : 'ok'}>
              {!flywheel ? '未上报' : fwWarning ?? '正常'}
            </Badge>
          </div>
          {flywheel ? (
            <div className="space-y-1">
              {fwJournalUnavailable && (
                <p className="text-xs text-warn">
                  暂无最新日志摘要{flywheel.upload_failure_count != null && '，日志计数来自缓存'}
                </p>
              )}
              {fwBackoffUnavailable && <p className="text-xs text-warn">退避记录无法核实</p>}
              <MetricRow
                label="待归档队列 / 隔离区"
                value={`${num(fwQueue?.pending_count, 0)} 份 / ${quarantineValue}`}
                valueClass={fwQuarantineUnavailable ? 'text-warn' : ''}
              />
              <MetricRow
                label="上传失败 / 封存失败 / 队列拒收"
                value={`${num(flywheel.upload_failure_count, 0)} / ${num(flywheel.seal_failure_count, 0)} / ${num(fwQueue?.rejected_count, 0)}`}
                valueClass={fwFailed ? 'text-warn' : ''}
              />
              <MetricRow
                label="Drive 限流 / 延后"
                value={`${num(flywheel.drive_rate_limit_count, 0)} / ${num(flywheel.drive_deferred_count, 0)}`}
              />
              {flywheel.backoff_active && flywheel.retry_not_before_utc && (
                <MetricRow label="退避截止" value={flywheel.retry_not_before_utc} valueClass="text-warn" />
              )}
              <div className="mt-1.5 border-t border-line pt-1.5">
                <div className="mb-1 text-[11px] font-medium text-muted">分通道状态 (Per-Lane)</div>
                <div className="space-y-1">
                  {FLYWHEEL_LANES.map((lane) => {
                    const active = (fwProgress?.active ?? []).filter((a) => a.lane === lane)
                    const rejected = (fwQueue?.rejected ?? []).filter((r) => r.lane === lane)
                    const unavail = !fwQueue || unavailableScopes.has('root') || unavailableScopes.has(lane)
                    const laneTone: BadgeTone =
                      rejected.length > 0 || unavail ? 'warn' : active.length ? 'info' : 'ok'
                    const details = active.map(({ phase, bytes_done, bytes_total }) => {
                      const progress = bytes_done != null && bytes_total
                        ? ` ${Math.round((bytes_done / bytes_total) * 100)}%`
                        : ''
                      return `${PHASE_LABELS[phase] ?? phase}${progress}`
                    })
                    if (rejected.length) {
                      const bytes = rejected.reduce((acc, r) => acc + r.bytes, 0)
                      details.push(`封存失败 ${rejected.length} (${formatBytes(bytes)})`)
                    }
                    if (unavail) details.push('探针不可用')
                    return (
                      <div
                        key={lane}
                        data-testid={`flywheel-lane-${lane}`}
                        className="flex items-center justify-between gap-2 text-[11px]"
                      >
                        <span className="num uppercase text-muted">{lane}</span>
                        <Badge tone={laneTone}>
                          <span className="whitespace-normal text-right">{details.join(' · ') || '空闲'}</span>
                        </Badge>
                      </div>
                    )
                  })}
                </div>
              </div>
            </div>
          ) : (
            <div className="text-xs text-muted">等待飞轮归档状态</div>
          )}
        </div>
      </div>
    </Card>
  )
}
