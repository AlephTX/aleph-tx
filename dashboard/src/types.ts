// Aligned with monitor.py and telemetry_store.py responses.

export interface Service {
  ActiveState: string
  SubState?: string
  MainPID?: string
  NRestarts?: string
  Result?: string
}

export interface Market {
  venue: string
  symbol: string
  state: string
  bid?: number
  ask?: number
  mid?: number
  spread_bps?: number
  age_ms?: number
  optional?: boolean
}

export interface Position {
  symbol: string
  size: string
  entry: string | null
  unrealized_pnl: string | null
  liquidation: string | null
}

export interface AccountSnapshot {
  state: 'ready' | 'error' | 'waiting' | 'unconfigured'
  positions?: Position[]
  as_of?: string
  error?: string
  consecutive_errors?: number
}

export interface DiskStatus {
  severity?: 'ok' | 'warning' | 'critical'
  state?: 'ok' | 'unavailable'
  path: string
  free_gib?: number
  free_bytes?: number
  total_gib?: number
  used_pct?: number
  error?: string
}

export interface ClockStatus {
  state: 'ok' | 'unavailable'
  offset_s?: number
  last_offset_s?: number | null
  root_delay_s?: number
  root_dispersion_s?: number
  leap_status?: string
  synchronized?: boolean
  worst_case_utc_bound_s?: number
  worst_case_utc_bound_ms?: number
  error?: string
}

export interface CpuStatStatus {
  state: 'ok' | 'unavailable'
  path?: string
  nr_throttled?: number
  throttled_usec?: number
  throttled_ms?: number
  nr_periods?: number | null
  usage_usec?: number | null
  error?: string
}

export interface FlywheelActiveRecord {
  scope: string
  lane: string
  capture: string
  phase: string
  artifact: string | null
  stage_started_at: number
  last_progress_at: number
  bytes_done: number | null
  bytes_total: number | null
}

export interface FlywheelRejectedArchive {
  lane: string
  capture: string
  bytes: number
  reason: string
}

export interface FlywheelQueue {
  pending_count: number
  oldest: { capture: string; closed_at: number } | null
  rejected_count: number
  rejected_bytes: number
  rejected: FlywheelRejectedArchive[]
  unavailable: string[]
}

export interface FlywheelQuarantine {
  file_count: number
  total_bytes: number
  unavailable: boolean
}

export interface FlywheelProgress {
  active: FlywheelActiveRecord[]
  unavailable: string[]
  queue?: FlywheelQueue
  quarantine?: FlywheelQuarantine
}

export interface FlywheelStatus {
  capture_dir?: string
  backoff_active?: boolean | null
  backoff_state?: string
  backoff_error?: string
  backoff_consecutive?: number
  backoff_expired_by_deadline?: boolean
  retry_not_before_utc?: string
  journal_state?: string
  journal_error?: string
  upload_failure_count?: number
  seal_failure_count?: number
  drive_rate_limit_count?: number
  drive_deferred_count?: number
  available_bytes?: number
  last_error?: {
    capture?: string
    operation?: string
    artifact?: string
    reason?: string
  }
  progress?: FlywheelProgress
}

export interface DepthLevel {
  price: number
  size: number
}

export interface DepthBook {
  venue: string
  symbol: string
  state: 'live' | 'stale' | 'waiting' | 'unavailable' | 'bbo_only'
  age_ms?: number
  mid?: number
  spread_bps?: number
  bids: DepthLevel[]
  asks: DepthLevel[]
  optional?: boolean
}

export interface BookStreamFrame {
  ts_ms: number
  seq: number
  markets: Market[]
  depth: DepthBook[]
}

export interface EquityAttribution {
  equity_change_usd: number
  realized_pnl_usd: number | null
  unrealized_pnl_usd: number | null
  fees_usd: number | null
  funding_usd: number | null
  transfers_usd: number | null
  explained_pnl_usd: number | null
  unexplained_drift_usd: number | null
  drift_flag: 'ok' | 'transfer_or_funding_drift' | 'incomplete'
}

export interface CoverageRow {
  window: string
  venue: string
  stream: string
  coverage_pct: number
  gap_count: number
  max_gap_ms: number
  row_count: number
  status: 'healthy' | 'degraded' | 'missing'
}

export interface CoverageResp {
  scope: 'selection_dev_only'
  sealed_holdout_excluded: boolean
  available?: boolean
  generated_at?: string
  rows: CoverageRow[]
}

export interface LiveUnit {
  unit: string
  label: string
}

export interface IngestHealth {
  corrupt_lines: number
  truncated_files: number
  unreadable_files?: number
  unreadable_errors?: number
}

export interface WebhookHealth {
  enabled: boolean
  target?: string | null
  state: 'disabled' | 'idle' | 'ok' | 'error'
  last_attempt_ms: number | null
  last_success_ms: number | null
  last_failure_ms: number | null
  consecutive_failures: number
  last_error: string | null
  success_count: number
  failure_count: number
}

export interface AlertsResp {
  alerts: Alert[]
  webhook: boolean
  webhook_health?: WebhookHealth
  heartbeat: {
    enabled: boolean
    interval_sec: number
    state: 'disabled' | 'waiting' | 'ok' | 'error'
    last_ok_ms: number | null
    last_error: string | null
    last_error_ms: number | null
    consecutive_failures: number
    ok_count: number
  }
}

export interface StatusResp {
  host: string
  checked_at: string
  release: { id: string; source_sha256?: string; base_commit?: string } | null
  services: Record<string, Service>
  markets: Market[]
  depth?: DepthBook[]
  accounts: Record<string, AccountSnapshot>
  disk?: DiskStatus | null
  flywheel?: FlywheelStatus | null
  clock?: ClockStatus | null
  cpu_stat?: CpuStatStatus | null
  ingest_health?: IngestHealth
  control_enabled: boolean
  alerts?: Alert[]
  /** Units the emergency stop covers; absent on servers older than the live_units contract. */
  live_units?: LiveUnit[]
}

export interface Alert {
  key: string
  severity: 'critical' | 'warning'
  message: string
  since_ms: number
}

export type HaltState = 'running' | 'risk_flatten_allowed' | 'uncertain_fail_closed'

export interface BasisActivity {
  abs_net_imbalance: number | null
  open_slots?: number | null
  open_notional_usd?: number | null
  signals?: number | null
  executions?: number | null
  orphan_unwinds?: number | null
  estimated_fees_usd?: number | null
  halt_state?: HaltState | null
  unhedged_residual_usd?: number | null
  worst_residual_pair_id?: string | null
  residual_progress_resets?: number | null
  arrival_rtt_ms?: number | null
  step_size_drift_count?: number | null
  step_size_drift_warning?: string | null
}

export interface PairBasisCycleSummary {
  count: number
  closed_round_trips?: number
  open_pairs?: number
  priced_count: number
  incomplete_count: number
  realized_net_cash_usd: number | null
  trade_cash_usd: number | null
  est_fee_usd: number | null
  gross_volume_usd: number | null
  avg_realized_edge_bps: number | null
  avg_net_edge_bps: number | null
  net_bps: number | null
  winning: number | null
  losing: number | null
  orphan_unwind_cycles: number
  recent_orphan_unwinds?: number
  avg_exec_ms: number | null
}

export interface Session {
  session_id: string
  execution_source?: 'orders' | 'hedge_fills' | 'basis_fills' | 'pair_basis_cycles' | 'snapshots' | 'shadow'
  basis_activity?: BasisActivity | null
  pair_basis_cycles?: PairBasisCycleSummary | null
  snapshot_scope?: 'portfolio' | null
  /** More inventory fills observed by the Rust tracker than present in the ledger. */
  inventory_fill_gap?: number
  network: string | null
  exchange: string | null
  symbol: string | null
  market_id: number | null
  account: number | null
  hedge_account: string | null
  started_ms: number | null
  last_ms: number | null
  stopped_ms: number | null
  position: number | null
  avg_cost: number | null
  realized: number | null
  fees: number | null
  volume: number | null
  fills: number | null
  buy_volume: number | null
  sell_volume: number | null
  stream_lost: number | null
  rejected: number | null
  /** null when an open position has no valid mark. */
  unrealized: number | null
  net_pnl: number | null
  /** null when an open position has no valid mark. */
  total_pnl: number | null
  equity_change: number | null
  open_orders: number | null
  hedge_position: number | null
  hedge_avg_cost: number | null
  hedge_realized: number | null
  hedge_fees: number | null
  hedge_volume: number | null
  hedge_fills: number | null
  /** null when an open position has no valid mark. */
  hedge_unrealized: number | null
  hedge_net_pnl: number | null
  /** null when an open position has no valid mark. */
  hedge_total_pnl: number | null
  /** null when an open position has no valid mark. */
  combined_pnl: number | null
  /** Absent on servers older than the cost provenance contract. */
  valuation?: Valuation
  basis_fill_coverage?: BasisFillCoverage
  /** Absent on servers older than the equity attribution contract, or null when equity_change is unavailable. */
  equity_attribution?: EquityAttribution | null
}

export interface BasisLegCoverage {
  coverage: 'partial' | 'unavailable'
  observed_count: number
  conflicted_count?: number
  history_recheck_pending?: boolean
  observed_notional_usd_exact?: string | null
  observed_fees_usd_exact?: string | null
  usd_count: number
  observed_notional_usd: number | null
  usd_fee_count: number
  observed_fees_usd: number | null
}

export interface BasisFillCoverage {
  primary: BasisLegCoverage
  hedge: BasisLegCoverage & {
    /** Absent before stop or on older monitors, null for a stop without usable counters. */
    lighter_fill_gaps?: {
      pending_orders: number
      expired_orders: number
      queue_overflow_attempts: number
      conflicting_orders: number
    } | null
  }
}

export interface BasisFill {
  session_id: string
  offset: number
  exchange_ts_ms: number | null
  leg: 'primary' | 'hedge'
  venue: string
  order_id: string
  order_id_source?: 'venue_order_index' | 'legacy_reference'
  trade_id: string
  side: 'buy' | 'sell'
  price: string
  size: string
  notional: string
  quote_asset: string | null
  fee_amount: string | null
  fee_asset: string | null
  fee_usd: string | null
  fee_source?: 'reported' | 'rate_derived' | 'missing' | 'unknown'
}

/** reported: venue-reported · estimated: limit price, configured or declared
 * fee rate, or mark · unknown: legacy record without provenance, or a Lighter
 * fill without a usable fee rate · missing: no mark for an open position ·
 * flat / none: nothing to value. */
export type Quality = 'reported' | 'estimated' | 'unknown' | 'missing' | 'flat' | 'none'

export interface LegValuation {
  realized: Quality
  fees: Quality
  unrealized: Quality
  quality: Quality
}

export interface HedgeValuation extends LegValuation {
  price_sources: { fill: number; limit: number; unknown: number }
  fee_sources: { configured_rate: number; unknown: number }
}

/** How each Lighter fill's fee was derived (see LighterFeeSource). */
export interface LighterValuation extends LegValuation {
  fee_sources?: Record<LighterFeeSource | 'unknown', number>
}

/** rate_derived / explicit_zero: the trade declared a rate for the account's
 * role (an explicit 0 is a known zero) · missing: absent or null, which
 * Lighter also sends for zero, so not a known zero · invalid: not an integer
 * ppm rate · role_unknown: the maker side was guessed. null: older writer. */
export type LighterFeeSource = 'rate_derived' | 'explicit_zero' | 'missing' | 'invalid' | 'role_unknown'

/** Hedge fill price provenance from telemetry_store.py (HEDGE_PRICE_SOURCES). */
export type HedgePriceSource = 'fill' | 'limit'

/** Hedge fill fee provenance from telemetry_store.py (HEDGE_FEE_SOURCES). */
export type HedgeFeeSource = 'configured_rate'

/** observed: feed <= sample <= now holds · historical: same, for the last
 * mark of a stopped session · unknown: a sample or feed time is missing
 * (legacy) · clock_mismatch: the known times break that order, so ages are
 * null · none: no mark. */
export type Freshness = 'observed' | 'historical' | 'unknown' | 'clock_mismatch' | 'none'

/** Epoch ms from three clocks: feed_ms from the feeder's SHM timestamp
 * (mostly venue time), sampled_ms from the strategy host, ages against the
 * monitor host at summary time. Ages are null when a time is missing or the
 * clocks contradict each other; skew that keeps their order is undetectable,
 * so an age is a best estimate, not proof the hosts are synchronized. */
export interface Mark {
  price: number | null
  /** external_median · lighter_{book,depth,touch_micro} · local_{book,depth,touch_micro} · unknown (legacy). */
  source: string | null
  /** When the snapshot record was written; not when the price was observed. */
  snapshot_ms: number | null
  /** When the strategy accepted this price sample. */
  sampled_ms: number | null
  /** Oldest feed timestamp behind the sample (venue time for most venues). */
  feed_ms: number | null
  sample_age_ms: number | null
  feed_age_ms: number | null
  freshness: Freshness
  scope: string
}

export interface Valuation {
  mark: Mark
  lighter: LighterValuation
  hedge: HedgeValuation
  combined_quality: Quality
  missing: string[]
  excluded: string[]
  scope: string
}

export interface Snapshot {
  observed_ms?: number | null
  primary_equity?: number | null
  hedge_equity?: number | null
  paired_equity?: number | null
  paired_primary_equity?: number | null
  paired_hedge_equity?: number | null
  paired_equity_ts_ms?: number | null
  paired_daily_loss_day_start_ms?: number | null
  paired_daily_loss_start_equity?: number | null
  paired_daily_loss_limit_pct?: number | null
  hedge_exchange_position?: number | null
  ts_ms?: number
  equity: number | null
  session_start_equity: number | null
  daily_loss_day_start_ms?: number | null
  daily_loss_start_equity?: number | null
  daily_loss_limit_pct?: number | null
  available_balance: number | null
  margin_usage: number | null
  exchange_position: number | null
  quote_position: number | null
  confirmed_position: number | null
  pending_exposure: number | null
  worst_case_long: number | null
  worst_case_short: number | null
  mid: number | null
  mark_source?: string | null
  mark_sampled_ms?: number | null
  mark_feed_ms?: number | null
  spread_bps: number | null
  adverse_selection: number | null
  trade_cash_flow: number | null
  total_fees: number | null
  fill_count: number | null
  orders_placed: number | null
  orders_rejected: number | null
  active_orders: number | null
  dropped: number | null
  /** Post-fill markout diagnostics; null on legacy snapshots or before warm-up. */
  markout_marked?: number | null
  markout_expired?: number | null
  markout_overwritten?: number | null
  markout_missed?: number | null
  markout_last_delay_ms?: number | null
  markout_ewma_bps?: number | null
  volume_quota_remaining?: number | null
  defense_regime?: string | null
  halt_state?: HaltState | null
  unhedged_residual_usd?: number | null
  worst_residual_pair_id?: string | null
  residual_progress_resets?: number | null
  arrival_rtt_ms?: number | null
  step_size_drift_count?: number | null
  step_size_drift_warning?: string | null
}

export interface Window {
  fills: number | null
  volume: number | null
  realized: number | null
  fees: number | null
  rebates: number | null
  buy_volume: number | null
  sell_volume: number | null
  winning: number | null
  losing: number | null
  net_pnl: number | null
  win_rate: number | null
  net_bps: number | null
}

export interface SummaryResp {
  session: Session | null
  snapshot: Snapshot | null
  windows: { today: Window; '24h': Window; '7d': Window; all: Window }
  checked_ms?: number
}

export interface SessionsResp {
  sessions: Session[]
  checked_ms?: number
}

export interface Fill {
  session_id: string
  offset: number
  ts_ms: number
  exchange_ts_ns: number | null
  client_order_id: number
  side: 'buy' | 'sell'
  price: number
  size: number
  notional: number
  fee: number
  trade_id: number
  /** Null when the inventory tracker reports missing rows in the primary ledger. */
  realized_delta: number | null
  position_after: number | null
  avg_cost_after: number | null
  net_pnl_after: number | null
  /** Absent from older servers; null for older writers. Both are unknown. */
  fee_source?: LighterFeeSource | null
}

export interface HedgeFill {
  session_id: string
  offset: number
  ts_ms: number
  venue: string
  client_order_id: string
  side: 'buy' | 'sell'
  price: number
  /** 'fill' = venue fill report; 'limit' = IOC limit-price fallback; null = legacy unknown. */
  price_source?: HedgePriceSource | null
  size: number
  notional: number
  fee: number
  /** Unavailable for portfolio fills without instrument-level cost basis. */
  realized_delta: number | null
  position_after: number
  /** 'configured_rate' = estimated from configured taker bps; null = legacy unknown. */
  fee_source?: HedgeFeeSource | null
}

export interface Order {
  session_id: string
  client_order_id: number
  order_index: number | null
  side: 'buy' | 'sell' | null
  price: number | null
  size: number | null
  status: string
  filled: number
  fill_notional: number
  fee: number
  created_ms: number
  updated_ms: number
}

export interface PnLBucket {
  t: number
  net: number | null
  volume: number
  fills: number
  cumulative: number | null
}

export interface EquityBucket {
  t: number
  last_ts: number
  equity: number
  position: number | null
  mid: number | null
}

export interface PnLResp {
  bucket: string
  network?: string | null
  equity_session_id?: string | null
  cumulative_ledger_missing?: boolean
  window_ledger_missing?: boolean
  pnl: PnLBucket[]
  equity: EquityBucket[]
}

export interface LogLine {
  ts_us: number
  level: string
  message: string
}

export interface StopResp {
  ok: boolean
  units?: LiveUnit[]
  requested_at: string
}
