export type WorkspaceTab = 'overview' | 'execution' | 'sessions' | 'infra' | 'research'

export const WORKSPACE_TABS: readonly { id: WorkspaceTab; label: string }[] = [
  { id: 'overview', label: '总览与风控护栏' },
  { id: 'execution', label: '委托与双腿成交' },
  { id: 'sessions', label: '会话矩阵与单位成本' },
  { id: 'infra', label: '行情矩阵与系统日志' },
  { id: 'research', label: '研究成绩单与 Breaker' },
]

const VALID_TAB_IDS = new Set<string>(WORKSPACE_TABS.map((t) => t.id))

export function parseUrlState(search: string): { tab: WorkspaceTab; session: string | undefined } {
  const params = new URLSearchParams(search)
  const rawTab = params.get('tab')?.trim() ?? ''
  const tab: WorkspaceTab = VALID_TAB_IDS.has(rawTab) ? (rawTab as WorkspaceTab) : 'overview'
  const rawSession = params.get('session')?.trim()
  return { tab, session: rawSession ? rawSession : undefined }
}

export function buildUrlWithState(
  current: Pick<Location, 'pathname' | 'search' | 'hash'>,
  state: { tab: WorkspaceTab; session: string | undefined },
): string {
  const params = new URLSearchParams(current.search)
  if (state.tab === 'overview') params.delete('tab')
  else params.set('tab', state.tab)
  if (state.session) params.set('session', state.session)
  else params.delete('session')
  const qs = params.toString()
  return `${current.pathname}${qs ? `?${qs}` : ''}${current.hash}`
}
