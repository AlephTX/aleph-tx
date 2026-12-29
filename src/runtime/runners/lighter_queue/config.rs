use crate::config::{EXCH_LIGHTER, EXCH_LIGHTER_ROBINHOOD};
use crate::strategy::defense_fsm::DefenseFsmConfig;
use crate::strategy::queue_priority_mm::{HedgeMode, QueuePriorityMmConfig};
use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;
use aleph_abi::NUM_EXCHANGES;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

fn default_network() -> String {
    "mainnet".to_owned()
}
fn default_lighter_domain() -> String {
    "robinhood".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_shm_path() -> PathBuf {
    PathBuf::from("/run/aleph-tx-market/aleph-matrix")
}
fn default_poll_interval_ms() -> u64 {
    2
}
fn default_allocated_capital_usd() -> f64 {
    50.0
}
fn default_daily_loss_limit_pct() -> f64 {
    0.06
}
fn default_max_total_im_fraction() -> f64 {
    0.85
}
fn default_max_venue_clock_skew_ms() -> u64 {
    1_500
}
fn default_rest_reconcile_interval_ms() -> u64 {
    5_000
}
fn default_quote_expiry_secs() -> u64 {
    600
}
fn default_max_tx_per_min() -> u32 {
    36
}
fn default_max_price_band_bps() -> f64 {
    100.0
}
fn default_ioc_slippage_bps() -> f64 {
    15.0
}
fn default_journal_path() -> PathBuf {
    PathBuf::from("state/lighter_queue_mm_journal.ndjson")
}
fn default_daily_loss_state_path() -> PathBuf {
    PathBuf::from("state/lighter_queue_mm_daily_loss.json")
}
fn default_nonce_high_water_dir() -> PathBuf {
    PathBuf::from("state/lighter_queue_mm_nonces")
}

/// Per-market configuration for a single Lighter Queue-Priority MM arm.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LighterQueueArmConfig {
    pub symbol: String,
    pub symbol_id: u16,
    pub market_id: i64,
    pub target_exchange_id: u8,
    pub ref_exchange_ids: Vec<u8>,
    pub price_decimals: u8,
    pub size_decimals: u8,
    pub min_base_amount: f64,
    pub min_quote_amount: f64,
    #[serde(default = "default_ioc_slippage_bps")]
    pub ioc_slippage_bps: f64,
    #[serde(default)]
    pub lead_cancel_shield: Option<LeadVenueCancelShieldConfig>,
    pub strategy: QueuePriorityMmConfig,
}

impl LighterQueueArmConfig {
    pub fn tick_size(&self) -> f64 {
        10_f64.powi(-i32::from(self.price_decimals))
    }

    pub fn lot_size(&self) -> f64 {
        10_f64.powi(-i32::from(self.size_decimals))
    }

    pub fn dust_tolerance(&self) -> f64 {
        self.lot_size() * 0.5
    }

    pub fn validate(&self, lighter_domain: &str) -> Result<()> {
        ensure!(
            !self.symbol.trim().is_empty(),
            "arm symbol must be non-empty"
        );
        ensure!(self.symbol_id > 0, "arm symbol_id must be > 0");
        ensure!(
            crate::exchanges::lighter::valid_market_id(self.market_id),
            "arm market_id {} out of valid Lighter range",
            self.market_id
        );
        let expected_exch = match lighter_domain {
            "robinhood" => EXCH_LIGHTER_ROBINHOOD,
            "core" => EXCH_LIGHTER,
            other => anyhow::bail!("unsupported lighter_domain '{other}'"),
        };
        ensure!(
            self.target_exchange_id == expected_exch,
            "arm '{}' target_exchange_id {} must match lighter_domain '{}' ({expected_exch})",
            self.symbol,
            self.target_exchange_id,
            lighter_domain
        );
        ensure!(
            !self.ref_exchange_ids.is_empty(),
            "arm '{}' must configure at least one ref_exchange_id",
            self.symbol
        );
        let mut seen_refs = HashSet::new();
        for &ref_id in &self.ref_exchange_ids {
            ensure!(
                ref_id > 0 && usize::from(ref_id) < NUM_EXCHANGES,
                "arm '{}' ref_exchange_id {ref_id} out of bounds (1..{NUM_EXCHANGES})",
                self.symbol
            );
            ensure!(
                ref_id != self.target_exchange_id,
                "arm '{}' ref_exchange_id {ref_id} cannot equal target_exchange_id",
                self.symbol
            );
            ensure!(
                seen_refs.insert(ref_id),
                "arm '{}' duplicate ref_exchange_id {ref_id}",
                self.symbol
            );
        }
        ensure!(
            self.price_decimals <= 12 && self.size_decimals <= 12,
            "arm '{}' decimals out of range (price={}, size={})",
            self.symbol,
            self.price_decimals,
            self.size_decimals
        );
        ensure!(
            self.min_base_amount.is_finite() && self.min_base_amount > 0.0,
            "arm '{}' min_base_amount must be finite and > 0",
            self.symbol
        );
        ensure!(
            self.min_quote_amount.is_finite() && self.min_quote_amount > 0.0,
            "arm '{}' min_quote_amount must be finite and > 0",
            self.symbol
        );
        ensure!(
            self.ioc_slippage_bps.is_finite() && (1.0..=100.0).contains(&self.ioc_slippage_bps),
            "arm '{}' ioc_slippage_bps must be in 1..=100",
            self.symbol
        );
        self.strategy
            .validate()
            .map_err(|e| anyhow::anyhow!("arm '{}' strategy invalid: {e}", self.symbol))?;
        ensure!(
            self.strategy.ladder_levels == 1,
            "arm '{}' live runner requires ladder_levels == 1 (got {})",
            self.symbol,
            self.strategy.ladder_levels
        );
        ensure!(
            matches!(self.strategy.hedge_mode, HedgeMode::PassiveInventoryCycle),
            "arm '{}' live single-venue runner requires hedge_mode = passive_inventory_cycle",
            self.symbol
        );
        ensure!(
            (self.strategy.tick_size - self.tick_size()).abs() <= 1e-12,
            "arm '{}' strategy.tick_size ({}) must match price_decimals={} ({})",
            self.symbol,
            self.strategy.tick_size,
            self.price_decimals,
            self.tick_size()
        );
        ensure!(
            (self.strategy.lot_size - self.lot_size()).abs() <= 1e-12,
            "arm '{}' strategy.lot_size ({}) must match size_decimals={} ({})",
            self.symbol,
            self.strategy.lot_size,
            self.size_decimals,
            self.lot_size()
        );
        ensure!(
            self.strategy.quote_notional_usd >= self.min_quote_amount,
            "arm '{}' strategy.quote_notional_usd ({}) below min_quote_amount ({})",
            self.symbol,
            self.strategy.quote_notional_usd,
            self.min_quote_amount
        );
        ensure!(
            self.strategy.max_position_notional_usd >= self.strategy.quote_notional_usd,
            "arm '{}' max_position_notional_usd ({}) below quote_notional_usd ({})",
            self.symbol,
            self.strategy.max_position_notional_usd,
            self.strategy.quote_notional_usd
        );
        if let Some(ref shield) = self.lead_cancel_shield {
            ensure!(
                !shield.require_sweep_surge,
                "arm '{}' lead_cancel_shield.require_sweep_surge is unsupported by lighter_queue_mm (Lighter public trades are target-venue only, never a lead-venue sweep feed)",
                self.symbol
            );
        }
        Ok(())
    }
}

/// Top-level profile for `lighter_queue_mm`.
///
/// Single-market per process avoids sharing one Lighter API key nonce lane across concurrent
/// market clients; multi-market deployments spawn one isolated unit per distinct API key index.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LighterQueueMmConfig {
    #[serde(default = "default_network")]
    pub network: String,
    #[serde(default = "default_lighter_domain")]
    pub lighter_domain: String,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub live_enabled: bool,
    #[serde(default = "default_shm_path")]
    pub shm_path: PathBuf,
    #[serde(default = "default_true")]
    pub use_shm_depth: bool,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_allocated_capital_usd")]
    pub allocated_capital_usd: f64,
    #[serde(default = "default_daily_loss_limit_pct")]
    pub daily_loss_limit_pct: f64,
    #[serde(default = "default_max_total_im_fraction")]
    pub max_total_im_fraction: f64,
    #[serde(default = "default_max_venue_clock_skew_ms")]
    pub max_venue_clock_skew_ms: u64,
    #[serde(default = "default_rest_reconcile_interval_ms")]
    pub rest_reconcile_interval_ms: u64,
    #[serde(default = "default_quote_expiry_secs")]
    pub quote_expiry_secs: u64,
    #[serde(default = "default_true")]
    pub use_lighter_ws: bool,
    /// Optional read-only public Lighter trade stream (`trade/{market_id}`) feeding target-only
    /// TFI EWMA and sweep cooldowns in `QueuePriorityMmEngine` (never lead cancel shields).
    #[serde(default)]
    pub use_public_trade_stream: bool,
    /// Optional explicit `ws://` or `wss://` endpoint override for the public trade stream.
    #[serde(default)]
    pub public_trades_ws_url: Option<String>,
    #[serde(default = "default_max_tx_per_min")]
    pub max_tx_per_min: u32,
    #[serde(default = "default_max_price_band_bps")]
    pub max_price_band_bps: f64,
    #[serde(default)]
    pub shared_quota_dir: Option<PathBuf>,
    #[serde(default = "default_journal_path")]
    pub journal_path: PathBuf,
    #[serde(default = "default_daily_loss_state_path")]
    pub daily_loss_state_path: PathBuf,
    #[serde(default = "default_nonce_high_water_dir")]
    pub nonce_high_water_dir: PathBuf,
    #[serde(default)]
    pub telemetry_path: Option<PathBuf>,
    #[serde(default)]
    pub forbidden_shared_l1_addresses: Vec<String>,
    #[serde(default)]
    pub defense: Option<DefenseFsmConfig>,
    /// Optional allowed UTC/NYSE session buckets; when set, entries are blocked and resting opening
    /// quotes are canceled outside these sessions while reduce-only exits remain active.
    #[serde(default)]
    pub allowed_utc_sessions: Option<Vec<crate::strategy::track_shadow::UtcSession>>,
    /// Explicit calendar mode for `allowed_utc_sessions` (defaults to `NyseActualHours` in live
    /// execution when `allowed_utc_sessions` is configured so EST/EDT and holidays never drift).
    #[serde(default)]
    pub session_calendar_mode: Option<crate::strategy::rwa_calendar::SessionCalendarMode>,
    /// Operational pre-open safety lead (ms) before NYSE `09:30:00 ET` on actual trading days.
    #[serde(default)]
    pub pre_rth_open_cancel_lead_ms: u64,
    /// Optional post-open blackout (ms) starting at NYSE `09:30:00 ET` on actual trading days.
    #[serde(default)]
    pub rth_open_blackout_ms: u64,
    pub arm: LighterQueueArmConfig,
}

impl LighterQueueMmConfig {
    pub fn validate(&self) -> Result<()> {
        let _ = super::resolve_lighter_domain(&self.network, &self.lighter_domain)?;
        ensure!(
            !self.shm_path.as_os_str().is_empty(),
            "shm_path must be non-empty"
        );
        ensure!(
            (1..=50).contains(&self.poll_interval_ms),
            "poll_interval_ms ({}) must be in 1..=50",
            self.poll_interval_ms
        );
        ensure!(
            self.allocated_capital_usd.is_finite() && self.allocated_capital_usd > 0.0,
            "allocated_capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct <= 0.50,
            "daily_loss_limit_pct ({}) must be in (0.0, 0.50]",
            self.daily_loss_limit_pct
        );
        ensure!(
            self.max_total_im_fraction.is_finite()
                && self.max_total_im_fraction > 0.0
                && self.max_total_im_fraction <= 0.90,
            "max_total_im_fraction ({}) must be in (0.0, 0.90]",
            self.max_total_im_fraction
        );
        ensure!(
            (100..=10_000).contains(&self.max_venue_clock_skew_ms),
            "max_venue_clock_skew_ms must be in 100..=10000"
        );
        ensure!(
            (1_000..=60_000).contains(&self.rest_reconcile_interval_ms),
            "rest_reconcile_interval_ms must be in 1000..=60000"
        );
        ensure!(
            (300..=3_600).contains(&self.quote_expiry_secs),
            "quote_expiry_secs must be in 300..=3600 (Lighter pinned signer minimum is 300s)"
        );
        ensure!(
            (1..=40).contains(&self.max_tx_per_min),
            "max_tx_per_min ({}) must be in 1..=40 (Lighter Standard quota ceiling)",
            self.max_tx_per_min
        );
        ensure!(
            self.max_price_band_bps.is_finite() && (5.0..=500.0).contains(&self.max_price_band_bps),
            "max_price_band_bps ({}) must be in 5..=500",
            self.max_price_band_bps
        );
        if let Some(ref dir) = self.shared_quota_dir {
            ensure!(
                !dir.as_os_str().is_empty() && !dir.to_string_lossy().trim().is_empty(),
                "shared_quota_dir must be non-empty when configured"
            );
        }
        ensure!(
            !self.journal_path.as_os_str().is_empty(),
            "journal_path must be non-empty"
        );
        ensure!(
            !self.daily_loss_state_path.as_os_str().is_empty(),
            "daily_loss_state_path must be non-empty"
        );
        ensure!(
            !self.nonce_high_water_dir.as_os_str().is_empty(),
            "nonce_high_water_dir must be non-empty"
        );
        if let Some(ref defense) = self.defense {
            defense
                .validate()
                .map_err(|e| anyhow::anyhow!("invalid [defense] config: {e}"))?;
        }
        if let Some(ref sessions) = self.allowed_utc_sessions {
            ensure!(
                !sessions.is_empty(),
                "allowed_utc_sessions must be non-empty when configured"
            );
        }
        ensure!(
            self.pre_rth_open_cancel_lead_ms <= 3_600_000,
            "pre_rth_open_cancel_lead_ms ({}) must be <= 3_600_000",
            self.pre_rth_open_cancel_lead_ms
        );
        ensure!(
            self.rth_open_blackout_ms <= 3_600_000,
            "rth_open_blackout_ms ({}) must be <= 3_600_000",
            self.rth_open_blackout_ms
        );
        if let Some(ref url) = self.public_trades_ws_url {
            let _ = crate::exchanges::lighter::ws_codec::LighterWsEndpoint::explicit(url)?;
        }
        self.arm.validate(&self.lighter_domain)?;
        Ok(())
    }

    pub fn require_live_authorized(&self, confirm_live_canary: bool) -> Result<()> {
        ensure!(
            !self.dry_run && self.live_enabled,
            "refusing live execution: profile must set dry_run = false and live_enabled = true"
        );
        ensure!(
            confirm_live_canary,
            "refusing live execution: missing explicit --confirm-live-canary CLI flag"
        );
        ensure!(
            self.use_lighter_ws,
            "refusing live execution: use_lighter_ws must be true for authoritative live fill/order tracking"
        );
        Ok(())
    }
}
