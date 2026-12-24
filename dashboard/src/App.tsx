import { useEffect, useState, type KeyboardEvent } from 'react'
import { classifySession } from './analytics'
import { NowContext, useTicker } from './clock'
import {
  DailyLossGuardCard,
  Headline,
  MarkoutQualityCard,
  Performance,
  Risk,
  SessionEfficiencyCard,
} from './components/Kpis'
import { Logs } from './components/Logs'
import { BasisFills } from './components/BasisFills'
import { EquityAttribution } from './components/EquityAttribution'
import { HostHealth } from './components/HostHealth'
import { OrderBookLadder } from './components/OrderBookLadder'
import { PnlChart } from './components/PnlChart'
import { ResearchPanel } from './components/ResearchPanel'
import { StatusBar } from './components/StatusBar'
import {
  Accounts,
  HedgeFills,
  Markets,
  OrdersPanel,
  RecentFills,
  Sessions,
} from './components/Tables'
import { Badge, Card } from './components/ui'
import { dateTime, signedUsd } from './format'
import { useBookStream } from './hooks/useBookStream'
import {
  useFills,
  useHedgeFills,
  useOrders,
  useSessions,
  useStatus,
  useSummary,
} from './queries'
import {
  WORKSPACE_TABS as TABS,
  buildUrlWithState,
  parseUrlState,
  type WorkspaceTab,
} from './urlState'

function readWindowUrlState(): { tab: WorkspaceTab; session: string | undefined } {
  if (typeof window === 'undefined') return { tab: 'overview', session: undefined }
  return parseUrlState(window.location.search)
}

export default function App() {
  const now = useTicker()
  const [selectedSessionId, setSelectedSessionId] = useState<string | undefined>(
    () => readWindowUrlState().session,
  )
  const [activeTab, setActiveTab] = useState<WorkspaceTab>(() => readWindowUrlState().tab)

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.history?.replaceState !== 'function') return
    const next = buildUrlWithState(window.location, {
      tab: activeTab,
      session: selectedSessionId,
    })
    const current = `${window.location.pathname}${window.location.search}${window.location.hash}`
    if (next !== current) {
      try {
        window.history.replaceState(null, '', next)
      } catch {
        // Ignore SecurityError in sandboxed or opaque origins.
      }
    }
  }, [activeTab, selectedSessionId])

  useEffect(() => {
    if (typeof window === 'undefined') return
    const onPopState = () => {
      const next = parseUrlState(window.location.search)
      setActiveTab(next.tab)
      setSelectedSessionId(next.session)
    }
    window.addEventListener('popstate', onPopState)
    return () => window.removeEventListener('popstate', onPopState)
  }, [])

  const status = useStatus()
  const sessions = useSessions(100)
  const summary = useSummary(selectedSessionId)
  const session = summary.data?.session ?? null
  const effectiveSessionId = selectedSessionId ?? session?.session_id
  const accountSnapshotsOnly = session?.valuation?.missing.some(
    (code) => code === 'lighter_hedge_fill_ledger' || code === 'lighter_hedge_fill_ledger_incomplete',
  ) === true
  const bookStreamEnabled =
    activeTab === 'infra' || (activeTab === 'execution' && !accountSnapshotsOnly)
  const openOrders = useOrders(
    'open',
    200,
    effectiveSessionId,
    bookStreamEnabled,
  )
  const bookStream = useBookStream(bookStreamEnabled)
  const liveMarkets = bookStream.markets ?? status.data?.markets
  const liveDepth = bookStream.depth ?? status.data?.depth
  const legacyFillsAvailable = Boolean(session && effectiveSessionId === session.session_id &&
    !session.basis_fill_coverage && !accountSnapshotsOnly)

  const fills = useFills(200, effectiveSessionId, legacyFillsAvailable)
  const hedgeFills = useHedgeFills(
    200,
    effectiveSessionId,
    legacyFillsAvailable && (activeTab === 'execution' || Boolean(session?.hedge_account)),
  )

  useEffect(() => {
    const headlinePnl = session?.hedge_account ? session.combined_pnl : session?.total_pnl
    const pnl = session ? ` ${signedUsd(headlinePnl)}` : ''
    document.title = `AlephTX${pnl} · Trading Console`
  }, [session])

  const handleSelectFromMatrix = (nextId: string | undefined) => {
    setSelectedSessionId(nextId)
    if (nextId) setActiveTab('overview')
  }

  const handleTabKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft' && e.key !== 'Home' && e.key !== 'End') {
      return
    }
    e.preventDefault()
    const idx = TABS.findIndex((t) => t.id === activeTab)
    let nextIdx = idx
    if (e.key === 'ArrowRight') nextIdx = (idx + 1) % TABS.length
    else if (e.key === 'ArrowLeft') nextIdx = (idx - 1 + TABS.length) % TABS.length
    else if (e.key === 'Home') nextIdx = 0
    else if (e.key === 'End') nextIdx = TABS.length - 1
    const nextTab = TABS[nextIdx]
    if (nextTab) {
      setActiveTab(nextTab.id)
      document.getElementById(`tab-${nextTab.id}`)?.focus()
    }
  }

  const sessionMeta = classifySession(session)

  return (
    <NowContext value={now}>
      <div className="min-h-full">
        <StatusBar
          status={status.data}
          error={status.error}
          updatedAt={status.dataUpdatedAt}
          sessionStarted={session?.started_ms ?? null}
          sessionStopped={session?.stopped_ms ?? null}
        />
        <main className="mx-auto max-w-[1680px] space-y-3 p-4">
          {status.data?.alerts?.map((alert) => (
            <div
              key={alert.key}
              role="alert"
              className={`card px-4 py-2 text-sm ${
                alert.severity === 'critical'
                  ? 'border-down/40 text-down'
                  : 'border-warn/40 text-warn'
              }`}
            >
              {alert.severity === 'critical' ? '严重' : '警告'}：{alert.message}
            </div>
          ))}
          {summary.error && (
            <div className="card border-down/40 px-4 py-2 text-sm text-down">
              遥测数据不可用：{summary.error.message}
            </div>
          )}

          {/* Session Context & Pinning Bar */}
          <div className="card flex flex-wrap items-center justify-between gap-3 px-4 py-2.5 text-xs">
            <div className="flex flex-wrap items-center gap-2.5">
              <Badge tone={selectedSessionId ? 'warn' : 'ok'} dot={!selectedSessionId}>
                {selectedSessionId ? '已固定会话视图' : '跟随最新实时会话'}
              </Badge>
              {session && (
                <>
                  <Badge tone={sessionMeta.tone}>{sessionMeta.label}</Badge>
                  <span className="num text-text">
                    {session.exchange} {session.symbol} · 账户 #{session.account ?? '—'}
                    {session.hedge_account ? ' · 含对冲腿' : ''}
                  </span>
                  <span className="num text-muted">启动于 {dateTime(session.started_ms)}</span>
                </>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-2">
              <label htmlFor="session-selector" className="text-muted">
                会话切换：
              </label>
              <select
                id="session-selector"
                value={selectedSessionId ?? ''}
                onChange={(e) => setSelectedSessionId(e.target.value || undefined)}
                className="num rounded border border-line bg-bg px-2 py-1 text-xs text-text outline-none focus:border-accent"
              >
                <option value="">最新会话（自动跟随）</option>
                {(sessions.data?.sessions ?? []).map((s) => (
                  <option key={s.session_id} value={s.session_id}>
                    {dateTime(s.started_ms)} · {s.exchange} {s.symbol} #{s.account ?? '—'} (
                    {s.hedge_account ? '双腿对冲' : '单腿'}) {signedUsd(s.net_pnl)}
                  </option>
                ))}
              </select>
              {selectedSessionId && (
                <button
                  type="button"
                  onClick={() => setSelectedSessionId(undefined)}
                  className="rounded bg-accent/15 px-2.5 py-1 font-medium text-accent ring-1 ring-inset ring-accent/30 hover:bg-accent/25"
                >
                  返回实时最新会话
                </button>
              )}
            </div>
          </div>

          <Headline summary={summary.data} />
          <p className="px-1 text-xs text-muted">
            {session?.basis_fill_coverage?.primary.coverage === 'partial' ||
            session?.basis_fill_coverage?.hedge.coverage === 'partial'
              ? '账户观测提供双腿仓位与权益。可核验的逐笔成交见执行页，两腿成交账本覆盖不完整，交易盈亏与总成交额未知。'
              : accountSnapshotsOnly
              ? '双腿仓位与权益来自通过对账校验的账户观测。该会话尚未接入两腿成交账本，交易盈亏与成交额未知。'
              : '交易盈亏按会话内的成交、手续费和返佣计算，尚未计入资金费。浮动盈亏使用最近的有效标记价。'}
          </p>

          {/* Accessible Single-Row Workspace Tablist */}
          <div
            role="tablist"
            aria-label="交易监控工作区"
            onKeyDown={handleTabKeyDown}
            className="workspace-tablist"
          >
            {TABS.map((t) => (
              <button
                key={t.id}
                id={`tab-${t.id}`}
                type="button"
                role="tab"
                aria-selected={activeTab === t.id}
                tabIndex={activeTab === t.id ? 0 : -1}
                onClick={() => setActiveTab(t.id)}
              >
                {t.label}
              </button>
            ))}
          </div>

          {/* Tab Panel 1: Overview & Risk Guards */}
          <div
            role="tabpanel"
            aria-labelledby="tab-overview"
            hidden={activeTab !== 'overview'}
          >
            <div className="space-y-3 pt-1">
              <div className="grid grid-cols-1 gap-3 lg:grid-cols-3">
                <DailyLossGuardCard summary={summary.data} />
                <MarkoutQualityCard summary={summary.data} />
                <SessionEfficiencyCard summary={summary.data} />
              </div>
              {session?.equity_attribution && (
                <EquityAttribution attribution={session.equity_attribution} />
              )}
              <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                <div className="xl:col-span-2">
                  <PnlChart sessionId={selectedSessionId} exchange={session?.exchange} />
                </div>
                <Performance summary={summary.data} sessionId={selectedSessionId} />
              </div>
              <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                <div className="xl:col-span-2">
                  <Markets markets={liveMarkets} streamMode={bookStream.mode} />
                </div>
                <Risk summary={summary.data} />
              </div>
            </div>
          </div>

          {/* Tab Panel 2: Orders & Dual-Leg Fills */}
          <div
            role="tabpanel"
            aria-labelledby="tab-execution"
            hidden={activeTab !== 'execution'}
          >
            {session?.basis_fill_coverage ? (
              activeTab === 'execution' && <BasisFills session={session.session_id} coverage={session.basis_fill_coverage} />
            ) : accountSnapshotsOnly ? (
              <Card title="委托与双腿成交">
                <p className="px-4 py-3 text-sm text-muted">该会话仅上报账户观测，委托与双腿成交明细尚未接入。</p>
              </Card>
            ) : (
              <div className="space-y-3 pt-1">
                <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                  <div className="xl:col-span-2">
                    <OrdersPanel sessionId={effectiveSessionId} active={activeTab === 'execution'} />
                  </div>
                  <OrderBookLadder
                    depth={liveDepth}
                    markets={liveMarkets}
                    orders={openOrders.data?.orders}
                    sessionVenue={session?.exchange}
                    sessionSymbol={session?.symbol}
                    streamMode={bookStream.mode}
                  />
                </div>
                <div className="grid grid-cols-1 gap-3 xl:grid-cols-2">
                  <RecentFills fills={fills.data?.fills} error={fills.error} />
                  <HedgeFills
                    fills={hedgeFills.data?.fills}
                    error={hedgeFills.error}
                    hedgeAccount={session?.hedge_account}
                  />
                </div>
              </div>
            )}
          </div>

          {/* Tab Panel 3: Multi-Session Matrix & Cost Efficiency */}
          <div
            role="tabpanel"
            aria-labelledby="tab-sessions"
            hidden={activeTab !== 'sessions'}
          >
            <div className="space-y-3 pt-1">
              <Sessions
                sessions={sessions.data?.sessions}
                error={sessions.error}
                selectedSessionId={selectedSessionId}
                onSelectSession={handleSelectFromMatrix}
              />
            </div>
          </div>

          {/* Tab Panel 4: SHM Matrix, On-Chain Positions & Service Logs */}
          <div
            role="tabpanel"
            aria-labelledby="tab-infra"
            hidden={activeTab !== 'infra'}
          >
            <div className="space-y-3 pt-1">
              <HostHealth
                clock={status.data?.clock}
                cpuStat={status.data?.cpu_stat}
                disk={status.data?.disk}
                flywheel={status.data?.flywheel}
              />
              <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                <div className="xl:col-span-2">
                  <Markets markets={liveMarkets} streamMode={bookStream.mode} />
                </div>
                <OrderBookLadder
                  depth={liveDepth}
                  markets={liveMarkets}
                  orders={openOrders.data?.orders}
                  sessionVenue={session?.exchange}
                  sessionSymbol={session?.symbol}
                  streamMode={bookStream.mode}
                />
              </div>
              <Accounts accounts={status.data?.accounts} />
              <Logs active={activeTab === 'infra'} defaultOpen />
            </div>
          </div>

          {/* Tab Panel 5: Offline Quant TearSheet & 5-Attack Breaker Workbench */}
          <div
            role="tabpanel"
            aria-labelledby="tab-research"
            hidden={activeTab !== 'research'}
          >
            <ResearchPanel active={activeTab === 'research'} />
          </div>
        </main>
      </div>
    </NowContext>
  )
}
