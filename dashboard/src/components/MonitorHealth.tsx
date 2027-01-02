import { dateTime, num } from '../format'
import { useAlerts } from '../queries'
import type { AlertsResp, IngestHealth, WebhookHealth } from '../types'
import { Badge, Card, ErrorNote, type BadgeTone } from './ui'

const heartbeatStates: Record<AlertsResp['heartbeat']['state'], [BadgeTone, string]> = {
  disabled: ['idle', '未启用'],
  waiting: ['idle', '等待首次上报'],
  ok: ['ok', '最近一次成功'],
  error: ['bad', '上报失败'],
}

const webhookStates: Record<WebhookHealth['state'], [BadgeTone, string]> = {
  disabled: ['idle', '未启用'],
  idle: ['idle', '待触发'],
  ok: ['ok', '推送正常'],
  error: ['bad', '推送失败'],
}

export function MonitorHealth({ active, ingest }: { active: boolean; ingest?: IngestHealth }) {
  const { data, error } = useAlerts(active)
  const alerts = error ? undefined : data
  const heartbeat = alerts?.heartbeat
  const webhookHealth = alerts?.webhook_health
  const [tone, label] = heartbeat ? heartbeatStates[heartbeat.state] : ['idle' as const, '状态未知']
  const [whTone, whLabel] = webhookHealth ? webhookStates[webhookHealth.state] : ['idle' as const, '']
  const unreadable = ingest?.unreadable_files ?? 0
  const anomalies = ingest && (ingest.corrupt_lines || ingest.truncated_files || ingest.unreadable_errors)

  return (
    <Card title="遥测采集与告警通知">
      <ErrorNote error={error} />
      <div className="grid gap-4 px-4 py-3 text-xs md:grid-cols-2">
        <div className="space-y-2">
          <div className="flex items-center gap-2">
            <span>遥测读取</span>
            {!ingest ? <Badge tone="idle">状态未知</Badge> : (
              <Badge tone={unreadable ? 'bad' : anomalies ? 'warn' : 'ok'}>
                当前不可读 {num(unreadable, 0)} 个文件
              </Badge>
            )}
          </div>
          {ingest && (
            <p className="num text-muted">
              累计损坏 {num(ingest.corrupt_lines, 0)} 行 · 截断 {num(ingest.truncated_files, 0)} 个文件
              {' '}· 读取失败 {num(ingest.unreadable_errors ?? 0, 0)} 次
            </p>
          )}
        </div>
        <div className="space-y-2">
          <div className="flex flex-wrap items-center gap-2">
            <span>外部心跳</span>
            <Badge tone={tone}>{label}</Badge>
            {alerts && <Badge tone="idle">Webhook {alerts.webhook ? '已配置' : '未配置'}</Badge>}
            {webhookHealth?.enabled && (
              <span data-testid="webhook-health-badge">
                <Badge tone={whTone}>
                  {whLabel}
                  {webhookHealth.state === 'error' && ` (${num(webhookHealth.consecutive_failures, 0)})`}
                </Badge>
              </span>
            )}
          </div>
          {heartbeat?.enabled && (
            <p className="num text-muted">
              间隔 {num(heartbeat.interval_sec, 0)} 秒 · 上次成功 {dateTime(heartbeat.last_ok_ms)}
              {heartbeat.state === 'error' && (
                <span className="text-down">
                  {' '}· 连续失败 {num(heartbeat.consecutive_failures, 0)} 次 · {dateTime(heartbeat.last_error_ms)}
                </span>
              )}
            </p>
          )}
          {webhookHealth?.enabled && (
            <p className="num text-muted" data-testid="webhook-health-detail">
              Webhook 尝试 {dateTime(webhookHealth.last_attempt_ms)} · 成功 {dateTime(webhookHealth.last_success_ms)}
              {webhookHealth.state === 'error' && (
                <span className="text-down">
                  {' '}· 连续失败 {num(webhookHealth.consecutive_failures, 0)} 次
                  {webhookHealth.last_error ? ` (${webhookHealth.last_error})` : ''}
                  {' '}· {dateTime(webhookHealth.last_failure_ms)}
                </span>
              )}
            </p>
          )}
        </div>
      </div>
    </Card>
  )
}
