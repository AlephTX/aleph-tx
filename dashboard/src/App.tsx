import { useEffect, useState, type KeyboardEvent } from 'react'
import {
  classifySession,
  executionSource,
  hasBasisActivity,
  isPortfolio,
  isShadow,
  isTestnet,
  resolveServerNow,
  sessionEfficiency,
  sessionState,
} from './analytics'
import { NowContext, useTicker } from './clock'
import {
  DailyLossGuardCard,
  Headline,
  MarkoutQualityCard,
  Performance,
  BasisActivityCard,
  Risk,
  SessionEfficiencyCard,
} from './components/Kpis'
import { MonitorHealth } from './components/MonitorHealth'
import { Logs } from './components/Logs'
import { BasisCoverage, BasisFills } from './components/BasisFills'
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
import { dateTime, num, signedUsd } from './format'
import { useBookStream } from './hooks/useBookStream'
import {
  liveUnitsOf,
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
  const tick = useTicker()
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

  useEffect(() => {
    // Direct links and history navigation can select a tab outside a narrow viewport.
    const tab = document.getElementById(`tab-${activeTab}`)
    const list = tab?.parentElement
    if (!tab || !list || list.scrollWidth <= list.clientWidth) return
    const bounds = list.getBoundingClientRect()
    const selected = tab.getBoundingClientRect()
    if (selected.left < bounds.left) list.scrollLeft += selected.left - bounds.left
    if (selected.right > bounds.right) list.scrollLeft += selected.right - bounds.right
  }, [activeTab])

  const status = useStatus()
  const sessions = useSessions(100)
  const summary = useSummary(selectedSessionId)
  // Compare local receipt ages (`updatedAt`, SSE `receivedAtMs`) against browser wall time,
  // and compare VPS telemetry epochs (`last_ms`, `ts_ms`, `started_ms`) against the projected
  // VPS server clock so browser-vs-VPS clock skew never falsely marks live sessions unconfirmed.
  const browserNow = Math.max(tick, status.dataUpdatedAt, sessions.dataUpdatedAt, summary.dataUpdatedAt)
  const statusCheckedMs = status.data?.checked_at ? Date.parse(status.data.checked_at) : Number.NaN
  const serverNow = resolveServerNow(browserNow, [
    { serverMs: statusCheckedMs, updatedAt: status.dataUpdatedAt, error: status.error },
    { serverMs: summary.data?.checked_ms, updatedAt: summary.dataUpdatedAt, error: summary.error },
    { serverMs: sessions.data?.checked_ms, updatedAt: sessions.dataUpdatedAt, error: sessions.error },
  ])
  const current = summary.error ? undefined : summary.data
  const session = current?.session ?? null
  const effectiveSessionId = session?.session_id
  const source = session ? executionSource(session) : undefined
  const shadow = source === 'shadow'
  const testnet = isTestnet(session?.network)
  const separateHost = shadow || (session?.network != null && session.network.trim().toLowerCase() !== 'mainnet')
  const activity = hasBasisActivity(session?.exchange)
  const sessionMeta = classifySession(session)
  const hedged = sessionMeta.kind === 'hedged'
  const executionActive = activeTab === 'execution'
  const inventoryActive = executionActive && source === 'orders'
  const sessionBook = source === 'orders' && !separateHost
  const bookStreamEnabled = activeTab === 'infra' || (executionActive && sessionBook)
  const running = session && sessionState(session, serverNow) === 'active'
  const showOrders = bookStreamEnabled && sessionBook && Boolean(running)
  const openOrders = useOrders('open', 200, effectiveSessionId, showOrders)
  const ladderProps = {
    orders: showOrders && !openOrders.error ? openOrders.data?.orders : undefined,
    sessionVenue: sessionBook ? session?.exchange : undefined,
    sessionSymbol: sessionBook ? session?.symbol : undefined,
  }
  const bookStream = useBookStream(bookStreamEnabled, status, browserNow)
  const freshStatus = !status.error && browserNow - status.dataUpdatedAt <= 15_000 ? status.data : undefined
  const { markets: liveMarkets, depth: liveDepth } = bookStream
  const fills = useFills(200, effectiveSessionId, inventoryActive)
  const hedgeFills = useHedgeFills(
    200,
    effectiveSessionId,
    executionActive && (source === 'hedge_fills' || (source === 'orders' && hedged)),
  )
  const partialCoverage = session?.basis_fill_coverage?.primary.coverage === 'partial' ||
    session?.basis_fill_coverage?.hedge.coverage === 'partial'

  useEffect(() => {
    const headlinePnl = sessionEfficiency(session)?.markedCombinedPnl
    const pnl = headlinePnl != null ? ` ${signedUsd(headlinePnl)}` : ''
    document.title = `AlephTX${testnet ? ' 测试网' : ''}${shadow ? ' 影子观测' : ''}${pnl} · Trading Console`
  }, [session, shadow, testnet])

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

  return (
    <NowContext value={serverNow}>
      <div className="min-h-full">
        <StatusBar
          status={status.data}
          error={status.error}
          updatedAt={status.dataUpdatedAt}
          localNow={browserNow}
          sessionStarted={session?.started_ms ?? null}
          sessionUnconfirmed={!running}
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

          <div className="card flex flex-wrap items-center justify-between gap-3 px-4 py-2.5 text-xs">
            <div className="flex flex-wrap items-center gap-2.5">
              <Badge tone={selectedSessionId ? 'warn' : running ? 'ok' : 'idle'} dot={!selectedSessionId && !!running}>
                {selectedSessionId ? '已固定会话视图' : '跟随最新交易会话'}
              </Badge>
              {session && (
                <>
                  {testnet && <Badge tone="warn">测试网</Badge>}
                  <Badge tone={sessionMeta.tone}>{sessionMeta.label}</Badge>
                  <span className="num wrap-anywhere text-text">
                    {session.exchange} {session.symbol}
                    {!shadow && !activity && session.account != null && ` · 账户 #${session.account}`}
                    {hedged ? ' · 含对冲腿' : ''}
                  </span>
                  <span className="num text-muted">启动于 {dateTime(session.started_ms)}</span>
                </>
              )}
            </div>
            <div className="flex min-w-0 max-w-full flex-wrap items-center gap-2">
              <label htmlFor="session-selector" className="text-muted">
                会话切换：
              </label>
              <select
                id="session-selector"
                value={selectedSessionId ?? ''}
                onChange={(e) => setSelectedSessionId(e.target.value || undefined)}
                className="num min-w-0 max-w-full rounded border border-line bg-bg px-2 py-1 text-xs text-text outline-none focus:border-accent"
              >
                <option value="">最新交易会话（主网优先，排除影子观测）</option>
                {selectedSessionId && !sessions.data?.sessions.some((s) => s.session_id === selectedSessionId) && (
                  <option value={selectedSessionId}>已固定 · {selectedSessionId}</option>
                )}
                {(sessions.data?.sessions ?? []).map((s) => (
                  <option key={s.session_id} value={s.session_id}>
                    {dateTime(s.started_ms)} · {s.exchange} {s.symbol}
                    {isTestnet(s.network) && ' [测试网]'}
                    {!isShadow(s.exchange) && !hasBasisActivity(s.exchange) && s.account != null && ` #${s.account}`}
                    {' '}({classifySession(s).shortLabel}) {signedUsd(sessionEfficiency(s)?.markedCombinedPnl)}
                  </option>
                ))}
              </select>
              {selectedSessionId && (
                <button
                  type="button"
                  onClick={() => setSelectedSessionId(undefined)}
                  className="rounded bg-accent/15 px-2.5 py-1 font-medium text-accent ring-1 ring-inset ring-accent/30 hover:bg-accent/25"
                >
                  返回自动跟随
                </button>
              )}
            </div>
          </div>

          <Headline summary={current} />
          {shadow ? (
            <p className="px-1 text-xs text-muted">影子会话仅模拟本地下单与撤单，报价和订单计数用于观测策略行为。</p>
          ) : session && (
            <p className="px-1 text-xs text-muted">
              {source === 'hedge_fills'
                ? '主腿成交账本缺失，组合盈亏与总成交额未知。执行页仅列出已记录的对冲成交。'
                : source === 'pair_basis_cycles'
                  ? '周期成交盈亏与成交额来自结构化 pair_basis_cycle 记录（双腿估算现金口径，不含未平仓浮动盈亏与资金费）。'
                  : source === 'snapshots' || (source === 'basis_fills' && !partialCoverage)
                    ? '仅有账户或策略快照，交易盈亏与成交额未知。'
                    : source === 'basis_fills'
                      ? '两腿成交账本覆盖不完整，交易盈亏与总成交额未知。执行页可查看逐笔证据。'
                      : '交易盈亏按会话内的成交、手续费和返佣计算，尚未计入资金费。浮动盈亏使用最近的有效标记价。'}
            </p>
          )}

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

          <div
            role="tabpanel"
            aria-labelledby="tab-overview"
            hidden={activeTab !== 'overview'}
          >
            {!session ? (
              <p className="px-1 text-sm text-muted">
                {summary.isLoading ? '加载会话中…' : '暂无可用交易会话。'}
                {sessions.data?.sessions.some((s) => isShadow(s.exchange)) && '可通过会话切换查看影子观测。'}
              </p>
            ) : shadow ? (
              <Card title="模拟运行快照">
                <div className="num flex flex-wrap gap-4 px-4 py-3 text-xs text-muted">
                  <span>记录时间 {dateTime(current?.snapshot?.ts_ms)}</span>
                  <span>参考价采样 {dateTime(current?.snapshot?.mark_sampled_ms)}</span>
                  <span>模拟失败批次 {num(current?.snapshot?.orders_rejected, 0)}</span>
                  <span>遥测丢弃 {num(current?.snapshot?.dropped, 0)}</span>
                </div>
              </Card>
            ) : (
              <div className="space-y-3 pt-1">
                <div className={source === 'orders' || source === 'pair_basis_cycles' ? 'grid gap-3 lg:grid-cols-3' : 'grid gap-3 lg:grid-cols-2'}>
                  <DailyLossGuardCard summary={current} />
                  {source === 'orders' ? (
                    <>
                      <MarkoutQualityCard summary={current} />
                      <SessionEfficiencyCard summary={current} />
                    </>
                  ) : source === 'pair_basis_cycles' ? (
                    <>
                      <BasisActivityCard summary={current} />
                      <SessionEfficiencyCard summary={current} />
                    </>
                  ) : session.basis_fill_coverage ? (
                    <Card title="双腿成交核验">
                      <BasisCoverage evidence={session.basis_fill_coverage} />
                    </Card>
                  ) : activity || source === 'hedge_fills' ? (
                    <BasisActivityCard summary={current} />
                  ) : (
                    <Card title="双腿观测">
                      <p className="px-4 py-3 text-sm text-muted">仅有账户快照，无法核验逐笔成交。</p>
                    </Card>
                  )}
                </div>
                {session.equity_attribution && (
                  <EquityAttribution attribution={session.equity_attribution} />
                )}
                <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                  <div className="xl:col-span-2">
                    <PnlChart
                      active={activeTab === 'overview'}
                      sessionId={selectedSessionId}
                      exchange={session.exchange}
                      network={session.network}
                    />
                  </div>
                  <Performance summary={current} sessionId={selectedSessionId} />
                </div>
                <div className={separateHost ? '' : 'grid grid-cols-1 gap-3 xl:grid-cols-3'}>
                  {!separateHost && (
                    <div className="xl:col-span-2">
                      <Markets markets={liveMarkets} streamMode={bookStream.mode} />
                    </div>
                  )}
                  <Risk summary={current} />
                </div>
              </div>
            )}
          </div>

          <div
            role="tabpanel"
            aria-labelledby="tab-execution"
            hidden={activeTab !== 'execution'}
          >
            {!session ? (
              <Card title="委托与双腿成交">
                <p className="px-4 py-3 text-sm text-muted">{summary.isLoading ? '加载会话中…' : '暂无可用会话'}</p>
              </Card>
            ) : shadow ? (
              <Card title="影子观测">
                <p className="px-4 py-3 text-sm text-muted">模拟订单仅在本地处理，无交易所委托或成交明细。</p>
              </Card>
            ) : source === 'basis_fills' && session.basis_fill_coverage ? (
              !partialCoverage ? (
                <Card title="双腿成交核验">
                  <BasisCoverage evidence={session.basis_fill_coverage} />
                </Card>
              ) : executionActive && (
                <BasisFills key={session.session_id} session={session.session_id} coverage={session.basis_fill_coverage} />
              )
            ) : source === 'hedge_fills' ? (
              <HedgeFills fills={hedgeFills.data?.fills} error={hedgeFills.error}
                hedgeAccount={session.hedge_account} portfolio={isPortfolio(session.exchange)} />
            ) : source !== 'orders' ? (
              activity ? <BasisActivityCard summary={current} /> : (
                <Card title="委托与双腿成交">
                  <p className="px-4 py-3 text-sm text-muted">该会话仅上报账户观测，委托与双腿成交明细尚未接入。</p>
                </Card>
              )
            ) : (
              <div className="space-y-3 pt-1">
                <div className={sessionBook ? 'grid grid-cols-1 gap-3 xl:grid-cols-3' : ''}>
                  <div className="xl:col-span-2">
                    <OrdersPanel sessionId={effectiveSessionId} active={inventoryActive} />
                  </div>
                  {sessionBook && (
                    <OrderBookLadder
                      depth={liveDepth}
                      markets={liveMarkets}
                      {...ladderProps}
                      streamMode={bookStream.mode}
                    />
                  )}
                </div>
                <div className={hedged ? 'grid gap-3 xl:grid-cols-2' : ''}>
                  <RecentFills fills={fills.data?.fills} error={fills.error} />
                  {hedged && (
                    <HedgeFills
                      fills={hedgeFills.data?.fills}
                      error={hedgeFills.error}
                      hedgeAccount={session.hedge_account}
                    />
                  )}
                </div>
              </div>
            )}
          </div>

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

          <div
            role="tabpanel"
            aria-labelledby="tab-infra"
            hidden={activeTab !== 'infra'}
          >
            <div className="space-y-3 pt-1">
              {separateHost && (
                <p className="px-1 text-sm text-muted">监控主机的实时行情与账户独立于所选会话。</p>
              )}
              <MonitorHealth active={activeTab === 'infra'} ingest={freshStatus?.ingest_health} />
              <HostHealth
                clock={freshStatus?.clock}
                cpuStat={freshStatus?.cpu_stat}
                disk={freshStatus?.disk}
                flywheel={freshStatus?.flywheel}
              />
              <div className="grid grid-cols-1 gap-3 xl:grid-cols-3">
                <div className="xl:col-span-2">
                  <Markets markets={liveMarkets} streamMode={bookStream.mode} />
                </div>
                <OrderBookLadder
                  depth={liveDepth}
                  markets={liveMarkets}
                  {...ladderProps}
                  streamMode={bookStream.mode}
                />
              </div>
              <Accounts accounts={freshStatus?.accounts} />
              <Logs active={activeTab === 'infra'} liveUnits={liveUnitsOf(status.data)} />
            </div>
          </div>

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
