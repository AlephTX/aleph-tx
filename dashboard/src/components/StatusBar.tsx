import { useMemo } from 'react'
import type { ClockStatus, CpuStatStatus, Service, StatusResp } from '../types'
import { ago, duration, num } from '../format'
import { Badge, type BadgeTone } from './ui'
import { StopButton } from './StopButton'
import { useNow } from '../clock'
import { liveUnitsOf } from '../queries'

const LABELS: Record<string, string> = {
  'aleph-tx-feeder': '行情 Feeder',
  'aleph-tx-monitor': '监控',
}

function serviceTone(s: Service): BadgeTone {
  switch (s.ActiveState) {
    case 'active':
      return 'ok'
    case 'failed':
      return 'bad'
    case 'activating':
    case 'deactivating':
    case 'reloading':
      return 'warn'
    default:
      return 'idle'
  }
}

function clockBadge(clock: ClockStatus): { tone: BadgeTone; label: string; title: string } {
  if (clock.state !== 'ok') {
    return {
      tone: 'warn',
      label: '时钟不可用',
      title: `chrony unavailable: ${clock.error ?? 'unknown'}`,
    }
  }
  const offsetMs = clock.offset_s != null && Number.isFinite(clock.offset_s) ? clock.offset_s * 1000 : null
  const boundMs =
    clock.worst_case_utc_bound_ms != null && Number.isFinite(clock.worst_case_utc_bound_ms)
      ? clock.worst_case_utc_bound_ms
      : null
  const offsetStr = offsetMs != null ? `${offsetMs >= 0 ? '+' : ''}${offsetMs.toFixed(2)}ms` : '—'
  const boundStr = boundMs != null ? `${boundMs.toFixed(2)}ms` : '—'
  const synced = clock.synchronized !== false
  const tone: BadgeTone = !synced ? 'bad' : (boundMs ?? 0) >= 50 ? 'warn' : 'ok'
  return {
    tone,
    label: synced ? `时钟 ${offsetStr}` : `时钟未同步 (${offsetStr})`,
    title: `chrony offset=${offsetStr} worst_utc_bound=${boundStr} leap=${clock.leap_status ?? '—'}`,
  }
}

function cpuBadge(cpu: CpuStatStatus): { tone: BadgeTone; label: string; title: string } {
  if (cpu.state !== 'ok') {
    return {
      tone: 'idle',
      label: 'CPU 不可用',
      title: `cgroup cpu.stat unavailable: ${cpu.error ?? 'unknown'}`,
    }
  }
  const throttled = cpu.nr_throttled != null && Number.isFinite(cpu.nr_throttled) ? cpu.nr_throttled : 0
  const ms = cpu.throttled_ms != null && Number.isFinite(cpu.throttled_ms) ? cpu.throttled_ms : null
  const msTitle = ms != null ? ms.toFixed(2) : '—'
  const tone: BadgeTone = throttled > 0 ? 'warn' : 'ok'
  return {
    tone,
    label: throttled > 0 ? `CPU 节流 ${num(throttled, 0)}次 (${num(ms, 1)}ms)` : 'CPU 节流 0',
    title: `cgroup ${cpu.path ?? ''} nr_throttled=${throttled} throttled_ms=${msTitle}`,
  }
}

export function StatusBar({
  status,
  error,
  updatedAt,
  localNow,
  sessionStarted,
  sessionUnconfirmed,
  sessionStopped,
}: {
  status: StatusResp | undefined
  error: unknown
  updatedAt: number
  localNow?: number
  sessionStarted: number | null
  sessionUnconfirmed?: boolean
  sessionStopped: number | null
}) {
  const now = useNow()
  const pollNow = localNow ?? now
  const liveUnits = useMemo(() => liveUnitsOf(status), [status])
  const labels = useMemo(
    () => ({ ...LABELS, ...Object.fromEntries(liveUnits.map((u) => [u.unit, u.label])) }),
    [liveUnits],
  )
  const liveActive = liveUnits.some((u) => {
    const state = status?.services[u.unit]?.ActiveState
    return state !== undefined && state !== 'inactive' && state !== 'failed'
  })
  const stale = updatedAt > 0 && pollNow - updatedAt > 15_000
  const link: { tone: BadgeTone; text: string } = error
    ? { tone: 'bad', text: '连接中断' }
    : !status
      ? { tone: 'idle', text: '连接中' }
      : stale
        ? { tone: 'warn', text: '数据延迟' }
        : { tone: 'ok', text: '已连接' }

  return (
    <header className="sticky top-0 z-30 border-b border-line bg-bg/85 backdrop-blur">
      <div className="mx-auto flex max-w-[1680px] flex-wrap items-center gap-x-5 gap-y-2 px-4 py-2.5">
        <div className="flex items-center gap-2">
          <span className="grid size-7 place-items-center rounded-md bg-accent/15 font-mono text-base font-bold text-accent">
            α
          </span>
          <div className="leading-tight">
            <div className="text-sm font-semibold">AlephTX</div>
            <div className="text-[11px] text-muted">{status?.host ?? '—'}</div>
          </div>
        </div>
        <Badge tone={link.tone} dot>
          {link.text}
        </Badge>
        <div className="flex flex-wrap items-center gap-2">
          {status &&
            Object.entries(status.services).map(([name, s]) => (
              <span key={name} title={`${s.ActiveState}/${s.SubState ?? ''} restarts=${s.NRestarts ?? 0}`}>
                <Badge tone={serviceTone(s)} dot={s.ActiveState === 'active'}>
                  {labels[name] ?? name} · {s.SubState ?? s.ActiveState}
                </Badge>
              </span>
            ))}
        </div>
        <div className="text-xs text-muted">
          {sessionStarted
            ? sessionStopped
              ? `会话已结束 ${ago(sessionStopped, now)}`
              : sessionUnconfirmed ? '会话心跳未确认' : `会话运行 ${duration(now - sessionStarted)}`
            : '暂无会话'}
        </div>
        {(status?.clock || status?.cpu_stat) && (
          <div className="flex flex-wrap items-center gap-2" data-testid="statusbar-host-telemetry">
            {status.clock &&
              (() => {
                const c = clockBadge(status.clock)
                return (
                  <span title={c.title}>
                    <Badge tone={c.tone} dot={status.clock.state === 'ok' && status.clock.synchronized !== false}>
                      <span className="num">{c.label}</span>
                    </Badge>
                  </span>
                )
              })()}
            {status.cpu_stat &&
              (() => {
                const c = cpuBadge(status.cpu_stat)
                return (
                  <span title={c.title}>
                    <Badge tone={c.tone}>
                      <span className="num">{c.label}</span>
                    </Badge>
                  </span>
                )
              })()}
          </div>
        )}
        <div className="ml-auto flex items-center gap-4">
          <div className="hidden text-right text-[11px] leading-tight text-muted sm:block">
            <div className="num">release {status?.release?.id ?? '—'}</div>
            <div>更新 {updatedAt ? ago(updatedAt, pollNow) : '—'}</div>
          </div>
          {status?.control_enabled && <StopButton liveActive={liveActive} units={liveUnits} />}
        </div>
      </div>
    </header>
  )
}
