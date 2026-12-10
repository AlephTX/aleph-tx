import { useMutation, useQueryClient } from '@tanstack/react-query'
import { useEffect, useMemo, useRef, useState } from 'react'
import { api } from '../api'
import { unconfirmedStopUnits, useStopConfirmation } from '../queries'
import type { LiveUnit } from '../types'

const TOKEN_KEY = 'aleph-control-token'
const CONFIRM_WORD = 'STOP'

/**
 * Emergency stop for every live strategy unit the server reports in `live_units`.
 * Requires typing a confirmation word and the control token. The token stays in
 * sessionStorage only until one request has carried it.
 */
export function StopButton({ liveActive, units }: { liveActive: boolean; units: LiveUnit[] }) {
  const [open, setOpen] = useState(false)
  const dialog = useRef<HTMLDialogElement>(null)
  const unitNames = useMemo(() => units.map((u) => u.unit).join(' / '), [units])

  useEffect(() => {
    const el = dialog.current
    if (!el) return
    if (open && !el.open) el.showModal()
    if (!open && el.open) el.close()
  }, [open])

  return (
    <>
      <button
        type="button"
        disabled={!liveActive}
        onClick={() => setOpen(true)}
        className="rounded-md bg-down px-3 py-1.5 text-xs font-semibold text-white shadow-sm transition hover:bg-down/85 disabled:cursor-not-allowed disabled:bg-panel-2 disabled:text-muted"
        title={liveActive ? `停止运行中的实盘策略 (${unitNames})` : '实盘策略未运行'}
      >
        ■ 紧急停止
      </button>
      <dialog
        ref={dialog}
        onClose={() => setOpen(false)}
        aria-labelledby="stop-dialog-title"
        aria-describedby="stop-dialog-desc"
        className="m-auto w-[min(28rem,92vw)] rounded-lg border border-down/40 bg-panel p-0 text-text backdrop:bg-black/70"
      >
        {open && <StopForm units={units} onDone={() => setOpen(false)} />}
      </dialog>
    </>
  )
}

function UnitNames({ units }: { units: LiveUnit[] }) {
  return (
    <>
      {units.map((u, i) => (
        <span key={u.unit}>
          {i > 0 && ' / '}
          <code className="num text-text">{u.unit}</code>
        </span>
      ))}
    </>
  )
}

function StopForm({ units: advertisedUnits, onDone }: { units: LiveUnit[]; onDone: () => void }) {
  const [units] = useState(advertisedUnits)
  const qc = useQueryClient()
  const [token, setToken] = useState(() => sessionStorage.getItem(TOKEN_KEY) ?? '')
  const [confirm, setConfirm] = useState('')
  const inFlight = useRef<AbortController | null>(null)
  const stop = useMutation({
    mutationFn: () => {
      inFlight.current?.abort()
      const controller = new AbortController()
      inFlight.current = controller
      return api.stopLive(token.trim(), units.map((u) => u.unit), controller.signal)
    },
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ['status'] })
    },
    onSettled: () => {
      // One-shot token: never keep it after a request has carried it.
      sessionStorage.removeItem(TOKEN_KEY)
      setToken('')
    },
  })
  const ready = confirm === CONFIRM_WORD && token.trim().length > 0 && !stop.isPending
  const coveredUnits = stop.data?.units ?? units
  const targetUnits = coveredUnits.map((u) => u.unit)
  const confirmation = useStopConfirmation(targetUnits, stop.isSuccess ? stop.submittedAt : undefined)
  const unitArgs = useMemo(() => units.map((u) => u.unit).join(' '), [units])

  useEffect(
    () => () => {
      inFlight.current?.abort()
    },
    [],
  )

  if (stop.isSuccess) {
    const data = confirmation.data
    const pending = data ? unconfirmedStopUnits(targetUnits, data) : undefined
    return (
      <div className="space-y-4 p-5">
        <h3 id="stop-dialog-title" className="text-base font-semibold text-up">
          停止指令已发送
        </h3>
        <p id="stop-dialog-desc" className="text-sm text-muted">
          systemd 正在停止运行中的实盘策略（<UnitNames units={coveredUnits} />
          ），策略会执行优雅退出（撤单 + 对冲收尾）。请在服务状态和日志中确认。
        </p>
        <p role="status" className="text-sm text-muted">
          {confirmation.isError
            ? `状态确认失败：${confirmation.error.message}`
            : !pending
              ? '正在确认服务状态…'
              : pending.length > 0
                ? `尚未确认停止：${pending.map((u) => `${u} (${data?.services[u]?.ActiveState ?? '未知'})`).join(' / ')}`
                : '全部单元已停止。'}
        </p>
        <div className="flex justify-end">
          <button type="button" onClick={onDone} className="rounded-md bg-panel-2 px-3 py-1.5 text-sm hover:bg-line">
            关闭
          </button>
        </div>
      </div>
    )
  }

  return (
    <form
      method="dialog"
      className="space-y-4 p-5"
      onSubmit={(e) => {
        e.preventDefault()
        if (ready) stop.mutate()
      }}
    >
      <div>
        <h3 id="stop-dialog-title" className="text-base font-semibold text-down">
          紧急停止实盘策略
        </h3>
        <p id="stop-dialog-desc" className="mt-1 text-sm text-muted">
          将执行 <code className="num text-text">systemctl stop --no-block {unitArgs}</code>
          。服务停止后不会自动重启，需在 VM 上手动启动。
        </p>
      </div>
      <label className="block space-y-1">
        <span className="text-xs text-muted">控制令牌</span>
        <input
          type="password"
          autoComplete="off"
          value={token}
          onChange={(e) => setToken(e.target.value)}
          className="num w-full rounded-md border border-line bg-bg px-3 py-2 text-sm outline-none focus:border-accent"
        />
      </label>
      <label className="block space-y-1">
        <span className="text-xs text-muted">
          输入 <b className="num text-down">{CONFIRM_WORD}</b> 确认
        </span>
        <input
          autoFocus
          value={confirm}
          onChange={(e) => setConfirm(e.target.value)}
          className="num w-full rounded-md border border-line bg-bg px-3 py-2 text-sm outline-none focus:border-down"
        />
      </label>
      {stop.isError && <p className="text-sm text-down">失败：{stop.error.message}</p>}
      <div className="flex justify-end gap-2">
        <button type="button" onClick={onDone} className="rounded-md bg-panel-2 px-3 py-1.5 text-sm hover:bg-line">
          取消
        </button>
        <button
          type="submit"
          disabled={!ready}
          className="rounded-md bg-down px-3 py-1.5 text-sm font-semibold text-white disabled:opacity-40"
        >
          {stop.isPending ? '发送中…' : '确认停止'}
        </button>
      </div>
    </form>
  )
}
