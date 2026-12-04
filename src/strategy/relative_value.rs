//! Same-underlying linear perp strategies over synchronized, normalized L2 data.
//! The planner emits bounded IOC intents for research. No transport runs here.

mod paper;
pub use paper::{
    ExitReason, IncentiveTurnoverReport, MakerFirstConfig, MakerFirstEvent, MakerFirstPreflight,
    MakerFirstReport, PaperEntryDiagnostics, PaperIocGate, PaperLegExecution, PaperMarketCosts,
    PaperReport, PaperScenario, PaperTrade, PaperWindow, TerminalDrainReport, run_maker_first,
    run_paper, run_paper_frames, run_paper_frames_with_window,
};

use crate::{
    hedging::{HedgePlan, HedgeSide, LegSpec, common_quantity_step, floor_step},
    strategy::cross_venue::PlannerConfig,
    venues::VenueRegistry,
};
use anyhow::{Context, Result, ensure};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};

const BPS: Decimal = Decimal::from_parts(10_000, 0, 0, false, 0);
const MAX_VALUE: Decimal = Decimal::from_parts(1_000_000_000, 0, 0, false, 0);
const DAY_MS: u64 = 86_400_000;
pub(crate) const EQUITY_MINUTE_MS: u64 = 60_000;
const MAX_LEVELS: usize = 20;
const MAX_FUNDING_POINTS: usize = 1024;
const MIN_PRICE: Decimal = Decimal::from_parts(1, 0, 0, false, 12);
const MAX_MULTIPLIER: Decimal = Decimal::from_parts(1_000_000, 0, 0, false, 0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetClass {
    Crypto,
    Equity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    FundingCarry,
    BasisReversion,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PaperMode {
    #[default]
    PairHedge,
    /// Bound round-trip costs for profit-seeking or incentive turnover.
    Turnover {
        #[serde(with = "rust_decimal::serde::str")]
        max_turnover_quote: Decimal,
        #[serde(with = "rust_decimal::serde::str")]
        max_fees_quote: Decimal,
        /// Stop adding risk after a flat, completed cycle breaches this loss.
        #[serde(
            default,
            with = "rust_decimal::serde::str_option",
            skip_serializing_if = "Option::is_none"
        )]
        max_realized_loss_quote: Option<Decimal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        incentive: Option<IncentiveTurnover>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncentiveTurnover {
    /// Index in `legs` of the reviewed, unissued-token venue.
    pub eligible_leg: usize,
    pub eligible_from_ms: u64,
    pub eligible_until_ms: u64,
    /// Maximum cash cost per eligible venue turnover, including the hedge.
    #[serde(with = "rust_decimal::serde::str")]
    pub max_cost_bps: Decimal,
}

impl IncentiveTurnover {
    fn active_at(self, now_ms: u64) -> bool {
        (self.eligible_from_ms..self.eligible_until_ms).contains(&now_ms)
    }

    fn within_cost(self, net: Decimal, eligible_turnover: Decimal) -> bool {
        net * BPS >= -self.max_cost_bps * eligible_turnover
    }
}

impl PaperMode {
    fn is_pair_hedge(&self) -> bool {
        matches!(self, Self::PairHedge)
    }

    fn remaining_budget(
        self,
        used_turnover: Decimal,
        used_fees: Decimal,
        cash: Decimal,
    ) -> Option<TurnoverBudget> {
        let Self::Turnover {
            max_turnover_quote,
            max_fees_quote,
            max_realized_loss_quote,
            incentive,
        } = self
        else {
            return None;
        };
        Some(TurnoverBudget {
            turnover: (max_turnover_quote - used_turnover).max(Decimal::ZERO),
            fees: (max_fees_quote - used_fees).max(Decimal::ZERO),
            loss: incentive
                .and(max_realized_loss_quote)
                .map(|limit| (limit + cash).max(Decimal::ZERO)),
        })
    }

    fn realized_loss_exhausted(self, net_cash: Decimal) -> bool {
        matches!(self, Self::Turnover { max_realized_loss_quote: Some(limit), .. } if net_cash <= -limit)
    }

    fn incentive(self) -> Option<IncentiveTurnover> {
        match self {
            Self::Turnover { incentive, .. } => incentive,
            Self::PairHedge => None,
        }
    }
}

#[derive(Clone, Copy)]
struct TurnoverBudget {
    turnover: Decimal,
    fees: Decimal,
    loss: Option<Decimal>,
}

impl TurnoverBudget {
    fn cap(self, size: Decimal, economics: &Economics, net: Decimal) -> Decimal {
        let turnover = economics.turnover_per_base();
        let mut cap = size;
        if turnover * size > self.turnover {
            cap = cap.min(self.turnover / turnover);
        }
        if economics.fees * size > self.fees {
            cap = cap.min(self.fees / economics.fees);
        }
        if let Some(loss) = self.loss
            && -net * size > loss
        {
            cap = cap.min(loss / -net);
        }
        cap
    }
}

#[derive(Default)]
struct EntryOptions<'a> {
    turnover_budget: Option<TurnoverBudget>,
    best_edge_bps: Option<&'a mut Option<Decimal>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairConfig {
    pub asset_class: AssetClass,
    pub strategy: Strategy,
    #[serde(default, skip_serializing_if = "PaperMode::is_pair_hedge")]
    pub mode: PaperMode,
    pub legs: [MarketTerms; 2],
    #[serde(default)]
    pub planner: PlannerConfig,
    #[serde(default)]
    pub basis: BasisConfig,
    #[serde(default)]
    pub allow_shared_risk_domain: bool,
    /// Time allowed for both legs to fill. Also reserved for the close.
    pub execution_window_ms: u64,
    pub oracle_max_age_ms: u64,
    /// Explicit paper research policy for completed underlying equity bars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equity_minute_reference_max_age_ms: Option<u64>,
    pub max_oracle_deviation_bps: f64,
    pub equity_close_buffer_ms: u64,
    /// Max distance from the touch, including the protective limit buffer.
    pub max_depth_impact_bps: f64,
    pub limit_buffer_bps: f64,
    /// Charge on gross notional for the full planned hold plus unwind time.
    #[serde(default)]
    pub capital_charge_bps_per_day: f64,
    /// For funding carry, consider exiting after each reachable settlement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optimize_funding_horizon: bool,
    /// Optional conservative policy for variable funding carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_carry_policy: Option<FundingCarryPolicy>,
    /// Simulate a protected close of a confirmed single-leg residual after
    /// all orders in the failed pair execution have become terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recover_single_leg: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingCarryPolicy {
    /// Haircut favorable cash flows as the forecast-to-settlement time grows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_half_life_ms: Option<u64>,
    /// Entry floor on modeled net return per day of gross two-leg notional.
    #[serde(
        default,
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_net_return_bps_per_day: Option<Decimal>,
}

impl FundingCarryPolicy {
    fn credit_factor(self, observed_at_ms: u64, payment_at_ms: u64) -> Decimal {
        self.credit_half_life_ms.map_or(Decimal::ONE, |half_life| {
            let horizon = (payment_at_ms - observed_at_ms) as f64;
            // Round down at one part per billion. Tiny forecasts may contribute zero.
            let ppb = ((-horizon / half_life as f64).exp2() * 1e9).floor() as i64;
            Decimal::new(ppb, 9)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketTerms {
    pub venue: String,
    pub market: String,
    /// Canonical asset identity including the share class for equities.
    pub underlying_id: String,
    /// Reviewed cashflow and adjustment convention, including corporate actions.
    pub payoff_id: String,
    pub quote: String,
    pub settlement: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub base_per_contract: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub tick: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub lot: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_contracts: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_notional: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub taker_fee_bps: Decimal,
    pub funding: FundingSchedule,
}

impl MarketTerms {
    fn base_step(&self) -> Decimal {
        self.lot * self.base_per_contract
    }

    fn min_base(&self, limit: Decimal) -> Decimal {
        let step = self.base_step();
        // Align both exchange minimums to the native size lattice.
        let minimum = (self.min_contracts * self.base_per_contract).max(self.min_notional / limit);
        let remainder = minimum % step;
        if remainder == Decimal::ZERO {
            minimum
        } else {
            minimum - remainder + step
        }
    }
}

/// A verified fixed UTC cadence. Equity markets with irregular intraday
/// funding schedules require a separate adapter/calendar before use here.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingSchedule {
    pub interval_ms: u64,
    pub offset_ms: u64,
}

impl FundingSchedule {
    /// Number of payments in (start, end], and the first one if present.
    fn window(self, start: u64, end: u64) -> Option<(u64, u64)> {
        let remainder = start % self.interval_ms;
        let delay = if remainder < self.offset_ms {
            self.offset_ms - remainder
        } else {
            self.interval_ms - (remainder - self.offset_ms)
        };
        let first = start.checked_add(delay)?;
        if first > end {
            return Some((first, 0));
        }
        Some((first, 1 + (end - first) / self.interval_ms))
    }

    pub(crate) fn matches(self, time: u64) -> bool {
        time % self.interval_ms == self.offset_ms
    }

    pub(crate) fn near_payment(self, time: u64, guard_ms: u64) -> bool {
        let distance = (time % self.interval_ms).abs_diff(self.offset_ms);
        guard_ms > 0 && distance.min(self.interval_ms - distance) <= guard_ms
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisConfig {
    pub min_samples: u32,
    pub min_sample_ms: u64,
    pub max_sample_gap_ms: u64,
    pub half_life_ms: u64,
    pub volatility_floor_bps: f64,
    pub stress_sigma: f64,
    pub entry_z: f64,
    pub exit_z: f64,
    pub stop_z: f64,
    /// Fraction of the distance to the trailing mean credited on entry.
    pub reversion_fraction: f64,
    /// Minimum cycle profit at protective close limits for a voluntary exit.
    #[serde(
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_exit_profit_bps: Option<Decimal>,
}

impl Default for BasisConfig {
    fn default() -> Self {
        Self {
            min_samples: 32,
            min_sample_ms: 1_000,
            max_sample_gap_ms: 60_000,
            half_life_ms: 120_000,
            volatility_floor_bps: 1.0,
            stress_sigma: 1.0,
            entry_z: 2.5,
            exit_z: 0.5,
            stop_z: 5.0,
            reversion_fraction: 0.5,
            min_exit_profit_bps: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OracleMode {
    LiveExternal,
    Internal,
    LastClose,
    EquityMinuteClose,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oracle {
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    pub timestamp_ms: u64,
    pub mode: OracleMode,
}

impl Oracle {
    pub(crate) const MISSING_CAPTURE: Self = Self {
        price: Decimal::ZERO,
        timestamp_ms: 0,
        mode: OracleMode::LastClose,
    };

    pub(crate) fn is_missing_capture(self) -> bool {
        self.timestamp_ms == 0 && self.price == Decimal::ZERO && self.mode == OracleMode::LastClose
    }

    pub(crate) fn is_observed_internal_or_close(self) -> bool {
        !self.is_missing_capture()
            && matches!(self.mode, OracleMode::Internal | OracleMode::LastClose)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EquitySession {
    pub observed_at_ms: u64,
    pub opens_at_ms: u64,
    pub closes_at_ms: u64,
    /// Verified coverage of the corporate action calendar and contract terms.
    pub clear_until_ms: u64,
    pub halted: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Level {
    #[serde(with = "rust_decimal::serde::str")]
    pub price: Decimal,
    /// Displayed size in venue-native contract units.
    #[serde(with = "rust_decimal::serde::str")]
    pub contracts: Decimal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceBounds {
    #[serde(with = "rust_decimal::serde::str")]
    pub lower: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub upper: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Book {
    pub market: String,
    pub timestamp_ms: u64,
    pub tradable: bool,
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
    pub bounds: Option<PriceBounds>,
    #[serde(with = "rust_decimal::serde::str")]
    pub available_notional: Decimal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingPoint {
    pub at_ms: u64,
    /// Fractional per-payment rate. Positive means longs pay.
    #[serde(with = "rust_decimal::serde::str")]
    pub rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub uncertainty_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    /// Funding notional price. This is the mark on venues that settle on mark.
    pub oracle_price: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingForecast {
    pub observed_at_ms: u64,
    pub payments: Vec<FundingPoint>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingSettlement {
    pub at_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    /// Verified price actually used to value the position for this payment.
    pub oracle_price: Decimal,
}

impl FundingSettlement {
    pub(crate) fn valid(&self, schedule: FundingSchedule) -> bool {
        self.at_ms > 0
            && schedule.matches(self.at_ms)
            && self.rate.abs() <= Decimal::ONE
            && price(self.oracle_price)
    }
}

/// Cash per long base unit bounded by observed venue ledger entries and an
/// explicit cash reporting tolerance. The short cashflow has opposite sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WitnessedSettlement {
    pub at_ms: u64,
    pub exchange_time_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub rate: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub long_cash_low_per_base: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub long_cash_high_per_base: Decimal,
}

impl WitnessedSettlement {
    pub(crate) fn valid(&self, schedule: FundingSchedule, guard_ms: u64) -> bool {
        guard_ms > 0
            && self.at_ms > 0
            && schedule.matches(self.at_ms)
            && (self.at_ms..=self.at_ms.saturating_add(guard_ms)).contains(&self.exchange_time_ms)
            && self.valid_cash_bounds()
    }

    pub(crate) fn valid_cash_bounds(&self) -> bool {
        let (low, high) = (self.long_cash_low_per_base, self.long_cash_high_per_base);
        self.rate.abs() <= Decimal::ONE
            && low <= high
            && bounded(low.abs())
            && bounded(high.abs())
            && match self.rate.cmp(&Decimal::ZERO) {
                std::cmp::Ordering::Greater => high <= Decimal::ZERO && low < Decimal::ZERO,
                std::cmp::Ordering::Less => low >= Decimal::ZERO && high > Decimal::ZERO,
                std::cmp::Ordering::Equal => low.is_zero() && high.is_zero(),
            }
    }

    pub(crate) fn cash_bounds(&self, position: Decimal) -> (Decimal, Decimal) {
        let a = position * self.long_cash_low_per_base;
        let b = position * self.long_cash_high_per_base;
        (a.min(b), a.max(b))
    }
}

pub(crate) fn validate_funding_guard(guard_ms: u64, legs: &[MarketTerms; 2]) -> Result<()> {
    ensure!(
        guard_ms <= 60_000
            && legs
                .iter()
                .all(|leg| guard_ms <= leg.funding.interval_ms / 4),
        "funding guard exceeds the allowable settlement window"
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketFrame {
    pub book: Book,
    pub oracle: Oracle,
    pub forecast: Option<FundingForecast>,
    #[serde(default)]
    pub settled: Vec<FundingSettlement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub witnessed_settlements: Vec<WitnessedSettlement>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    /// Local availability time. Source observations must be at or before it.
    pub now_ms: u64,
    pub reference: Oracle,
    pub equity_session: Option<EquitySession>,
    pub legs: [MarketFrame; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum Rejection {
    #[error("book is malformed, stale, or unsynchronized")]
    Book,
    #[error("equity session is closed, halted, or too short for the hold and unwind")]
    Session,
    #[error("oracle is invalid, non-external, or diverges from the common reference")]
    Oracle,
    #[error("an external oracle is temporarily unavailable or stale")]
    OracleStale,
    #[error("paired sample did not advance")]
    SampleCadence,
    #[error("basis estimator has insufficient prior observations")]
    Warmup,
    #[error("basis is outside the entry band")]
    BasisBand,
    #[error("missing, stale, or inconsistent per-payment funding forecast")]
    Funding,
    #[error("no shared lot fits the depth and risk budget")]
    Capacity,
    #[error("conservative net edge is below threshold")]
    Edge,
    #[error("modeled funding return is below the daily gross notional floor")]
    FundingReturnBelowFloor,
    #[error("no common lot fits the remaining turnover, fee and loss budget")]
    TurnoverBudget,
    #[error("completed turnover cycles exhausted the realized loss budget")]
    TurnoverLossLimit,
    #[error("modeled or realized cost exceeds the eligible-turnover limit")]
    TurnoverCost,
    #[error("cycle falls outside the reviewed incentive eligibility period")]
    TurnoverEligibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryGate {
    Session,
    BookMissing,
    BookStale,
    BookClock,
    BookInvalid,
    QuoteSkew,
    ReferenceStale,
    ReferenceInvalid,
    VenueOracleStale,
    VenueOracleInvalid,
    VenueOracleDeviation,
    BookReferenceDeviation,
    SampleCadence,
    Warmup,
    BasisBelowEntry,
    BasisBeyondStop,
    EntryWindow,
    FundingNoCredit,
    FundingForecast,
    Capacity,
    NetEdge,
    FundingReturnBelowFloor,
    LatencyWindow,
    FundingGuard,
    TurnoverBudget,
    TurnoverLossLimit,
    TurnoverCost,
    TurnoverEligibility,
}

impl EntryGate {
    fn rejection(self) -> Rejection {
        match self {
            Self::Session => Rejection::Session,
            Self::BookMissing
            | Self::BookStale
            | Self::BookClock
            | Self::BookInvalid
            | Self::QuoteSkew
            | Self::EntryWindow
            | Self::LatencyWindow => Rejection::Book,
            Self::ReferenceStale | Self::VenueOracleStale => Rejection::OracleStale,
            Self::ReferenceInvalid
            | Self::VenueOracleInvalid
            | Self::VenueOracleDeviation
            | Self::BookReferenceDeviation => Rejection::Oracle,
            Self::SampleCadence => Rejection::SampleCadence,
            Self::Warmup => Rejection::Warmup,
            Self::BasisBelowEntry | Self::BasisBeyondStop => Rejection::BasisBand,
            Self::FundingForecast | Self::FundingGuard => Rejection::Funding,
            Self::Capacity => Rejection::Capacity,
            Self::TurnoverBudget => Rejection::TurnoverBudget,
            Self::TurnoverLossLimit => Rejection::TurnoverLossLimit,
            Self::TurnoverCost => Rejection::TurnoverCost,
            Self::TurnoverEligibility => Rejection::TurnoverEligibility,
            Self::FundingReturnBelowFloor => Rejection::FundingReturnBelowFloor,
            Self::FundingNoCredit | Self::NetEdge => Rejection::Edge,
        }
    }

    fn on_leg(self, leg: usize) -> BlockedEntry {
        BlockedEntry {
            gate: self,
            leg: Some(leg),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct BlockedEntry {
    gate: EntryGate,
    leg: Option<usize>,
}

impl From<EntryGate> for BlockedEntry {
    fn from(gate: EntryGate) -> Self {
        Self { gate, leg: None }
    }
}

type EntryDecision<T> = std::result::Result<T, BlockedEntry>;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct BasisSignal {
    pub observed_bps: f64,
    pub mean_bps: f64,
    pub sigma_bps: f64,
    pub z: f64,
    pub prior_samples: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub strategy: Strategy,
    pub buy_leg: usize,
    pub basis: BasisSignal,
    /// Conservative change in the entry basis, in settlement units.
    #[serde(with = "rust_decimal::serde::str")]
    pub modeled_convergence: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub entry_cost: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub exit_cost: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub basis_reserve: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub funding_lower_bound: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub capital_charge: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_edge: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub net_edge_bps: Decimal,
    /// Modeled return on gross two-leg notional per planned day, including unwind.
    #[serde(
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub funding_return_bps_per_day: Option<Decimal>,
    /// Turnover and fees at the four modeled IOC limits.
    #[serde(with = "rust_decimal::serde::str")]
    pub modeled_turnover_quote: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub modeled_fees_quote: Decimal,
    #[serde(
        with = "rust_decimal::serde::str_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub modeled_eligible_turnover_quote: Option<Decimal>,
    pub hold_until_ms: u64,
    pub unwind_until_ms: u64,
    pub hedge: HedgePlan,
}

impl Plan {
    fn funding_rank(&self) -> (Decimal, Decimal) {
        (
            self.funding_return_bps_per_day.unwrap_or(self.net_edge),
            self.net_edge,
        )
    }
}

type Decision<T> = std::result::Result<T, Rejection>;

fn dec(value: f64) -> Result<Decimal> {
    // Config values use their decimal spelling instead of binary rounding.
    value
        .to_string()
        .parse()
        .context("invalid decimal configuration")
}

fn finite_between(value: f64, low: f64, high: f64) -> bool {
    (low..=high).contains(&value)
}

fn bounded(value: Decimal) -> bool {
    (Decimal::ZERO..=MAX_VALUE).contains(&value)
}

fn price(value: Decimal) -> bool {
    (MIN_PRICE..=MAX_VALUE).contains(&value)
}

fn fresh(timestamp: u64, now: u64, age: u64) -> bool {
    timestamp > 0 && now.checked_sub(timestamp).is_some_and(|delta| delta <= age)
}

fn invalid_oracle_mode(oracle: Oracle) -> Rejection {
    if oracle.timestamp_ms == 0 && oracle.price.is_zero() {
        Rejection::OracleStale
    } else {
        Rejection::Oracle
    }
}

fn oracle_deadline_ms(oracle: Oracle, now: u64, earliest: u64, max_age: u64) -> Decision<u64> {
    if !price(oracle.price) || oracle.timestamp_ms == 0 || oracle.timestamp_ms > now {
        return Err(invalid_oracle_mode(oracle));
    }
    let expiry = oracle.timestamp_ms.saturating_add(max_age);
    if oracle.timestamp_ms < earliest || now > expiry {
        return Err(Rejection::OracleStale);
    }
    Ok(expiry)
}

impl PairConfig {
    pub(crate) fn usable_reference(
        &self,
        reference: Oracle,
        session: Option<EquitySession>,
        now: u64,
    ) -> bool {
        self.reference_deadline_ms(reference, session, now).is_ok()
    }

    fn reference_deadline_ms(
        &self,
        reference: Oracle,
        session: Option<EquitySession>,
        now: u64,
    ) -> Decision<u64> {
        let (max_age, earliest) = match reference.mode {
            OracleMode::LiveExternal => (
                self.oracle_max_age_ms,
                session.map_or(0, |session| session.opens_at_ms),
            ),
            OracleMode::EquityMinuteClose => {
                let (Some(age), Some(session)) = (self.equity_minute_reference_max_age_ms, session)
                else {
                    return Err(Rejection::Oracle);
                };
                if !reference.timestamp_ms.is_multiple_of(EQUITY_MINUTE_MS) {
                    return Err(Rejection::Oracle);
                }
                (age, session.opens_at_ms.saturating_add(EQUITY_MINUTE_MS))
            }
            _ => return Err(invalid_oracle_mode(reference)),
        };
        oracle_deadline_ms(reference, now, earliest, max_age)
    }

    fn validate(&self, registry: &VenueRegistry) -> Result<()> {
        self.validate_markets(registry, false)
    }

    /// Book-only compilation preserves each settlement asset. It cannot
    /// authorize cross-currency execution or construct a RelativeValue engine.
    pub(crate) fn validate_independent_books(&self, registry: &VenueRegistry) -> Result<()> {
        self.validate_markets(registry, true)
    }

    fn validate_markets(&self, registry: &VenueRegistry, independent_books: bool) -> Result<()> {
        self.planner.validate()?;
        if let Some(policy) = self.funding_carry_policy {
            ensure!(
                self.strategy == Strategy::FundingCarry
                    && (policy.credit_half_life_ms.is_some()
                        || policy.min_net_return_bps_per_day.is_some())
                    && policy
                        .credit_half_life_ms
                        .is_none_or(|value| (1..=30 * DAY_MS).contains(&value))
                    && policy
                        .min_net_return_bps_per_day
                        .is_none_or(|value| (Decimal::ZERO..=BPS).contains(&value)),
                "invalid funding carry policy"
            );
        }
        if let PaperMode::Turnover {
            max_turnover_quote,
            max_fees_quote,
            max_realized_loss_quote,
            incentive,
        } = self.mode
        {
            ensure!(
                max_turnover_quote > Decimal::ZERO
                    && bounded(max_turnover_quote)
                    && bounded(max_fees_quote)
                    && max_realized_loss_quote
                        .is_none_or(|loss| loss > Decimal::ZERO && bounded(loss)),
                "invalid turnover, fee, or realized loss budget"
            );
            if let Some(policy) = incentive {
                ensure!(
                    self.strategy == Strategy::BasisReversion
                        && max_realized_loss_quote.is_some()
                        && policy.eligible_from_ms > 0
                        && policy.eligible_until_ms > policy.eligible_from_ms
                        && (Decimal::ZERO..=BPS).contains(&policy.max_cost_bps)
                        && self.legs.get(policy.eligible_leg).is_some_and(|leg| {
                            !matches!(leg.venue.as_str(), "lighter" | "hyperliquid")
                        }),
                    "incentive turnover requires a reviewed incentive venue, eligibility period and loss budget"
                );
            }
        }
        ensure!(
            self.planner.max_base_quantity <= 1e9
                && self.planner.max_leg_notional_usd <= 1e9
                && self.planner.max_unhedged_notional_usd <= 1e9
                && self.planner.exit_basis_reserve_bps <= 10_000.0
                && self.planner.min_net_edge_bps <= 10_000.0,
            "relative-value risk limits out of range"
        );
        ensure!(
            (1..=DAY_MS).contains(&self.execution_window_ms)
                && self.execution_window_ms < self.planner.funding_horizon_ms
                && (1..=DAY_MS).contains(&self.oracle_max_age_ms)
                && self.equity_minute_reference_max_age_ms.is_none_or(|age| {
                    self.asset_class == AssetClass::Equity
                        && (1..=3 * EQUITY_MINUTE_MS).contains(&age)
                })
                && self.equity_close_buffer_ms <= DAY_MS
                && (self.asset_class == AssetClass::Crypto || self.equity_close_buffer_ms > 0)
                && finite_between(self.max_oracle_deviation_bps, 0.01, 1_000.0)
                && finite_between(self.limit_buffer_bps, 0.0, self.max_depth_impact_bps)
                && finite_between(self.max_depth_impact_bps, 0.01, 1_000.0)
                && finite_between(self.capital_charge_bps_per_day, 0.0, 10_000.0),
            "invalid oracle, execution or cost policy"
        );
        let basis = &self.basis;
        ensure!(
            (3..=100_000).contains(&basis.min_samples)
                && basis.min_sample_ms > 0
                && basis.max_sample_gap_ms >= basis.min_sample_ms
                && basis.max_sample_gap_ms <= DAY_MS
                && (1..=30 * DAY_MS).contains(&basis.half_life_ms)
                && finite_between(basis.volatility_floor_bps, 0.01, 1_000.0)
                && finite_between(basis.stress_sigma, 0.0, 20.0)
                && finite_between(basis.exit_z, 0.0, 10.0)
                && finite_between(basis.entry_z, 0.01, 10.0)
                && finite_between(basis.stop_z, 0.01, 20.0)
                && basis.exit_z < basis.entry_z
                && basis.entry_z < basis.stop_z
                && finite_between(basis.reversion_fraction, 0.01, 1.0)
                && basis
                    .min_exit_profit_bps
                    .is_none_or(|floor| (Decimal::ZERO..=BPS).contains(&floor)),
            "invalid basis estimator policy"
        );
        for leg in &self.legs {
            let venue = registry.get(&leg.venue)?;
            ensure!(
                venue.has_order_book(),
                "{} has no limit order book for paper execution",
                leg.venue
            );
            if let Some(dex) = &venue.hyperliquid_dex {
                let valid_market = if dex.is_empty() {
                    !leg.market.contains(':')
                } else {
                    leg.market.split_once(':').is_some_and(|(prefix, symbol)| {
                        prefix == dex && !symbol.is_empty() && !symbol.contains(':')
                    })
                };
                ensure!(valid_market, "market does not belong to {}", leg.venue);
            }
            ensure!(
                [&leg.market, &leg.underlying_id, &leg.payoff_id, &leg.quote]
                    .iter()
                    .all(|s| !s.trim().is_empty())
                    && leg.quote == leg.settlement
                    && price(leg.tick)
                    && price(leg.lot)
                    && (MIN_PRICE..=MAX_MULTIPLIER).contains(&leg.base_per_contract)
                    && bounded(leg.min_contracts)
                    && bounded(leg.min_notional)
                    && (Decimal::ZERO..=Decimal::from(1_000)).contains(&leg.taker_fee_bps)
                    && leg.base_step() >= MIN_PRICE
                    && (1..=DAY_MS).contains(&leg.funding.interval_ms)
                    && leg.funding.offset_ms < leg.funding.interval_ms,
                "invalid or unsupported linear contract economics for {}",
                leg.venue
            );
        }
        let [a, b] = &self.legs;
        let (venue_a, venue_b) = (registry.get(&a.venue)?, registry.get(&b.venue)?);
        ensure!(
            a.underlying_id == b.underlying_id
                && a.payoff_id == b.payoff_id
                && (independent_books || a.settlement == b.settlement),
            "different underlying, payoff or settlement conventions"
        );
        ensure!(
            venue_a.liquidity_domain != venue_b.liquidity_domain,
            "legs share a matching book"
        );
        ensure!(
            self.allow_shared_risk_domain || venue_a.risk_domain != venue_b.risk_domain,
            "legs share an infrastructure risk domain"
        );
        Ok(())
    }
}

impl Book {
    fn valid_depth(&self, terms: &MarketTerms) -> bool {
        self.market == terms.market
            && self.tradable
            && bounded(self.available_notional)
            && self
                .bounds
                .is_none_or(|b| price(b.lower) && price(b.upper) && b.lower < b.upper)
            && [&self.bids, &self.asks]
                .into_iter()
                .enumerate()
                .all(|(i, levels)| {
                    (1..=MAX_LEVELS).contains(&levels.len())
                        && levels.iter().all(|l| {
                            price(l.price)
                                && l.price % terms.tick == Decimal::ZERO
                                && bounded(l.contracts)
                                && l.contracts > Decimal::ZERO
                        })
                        && levels.windows(2).all(|w| {
                            if i == 0 {
                                w[0].price > w[1].price
                            } else {
                                w[0].price < w[1].price
                            }
                        })
                })
            && self.bids[0].price < self.asks[0].price
    }

    fn side(&self, side: HedgeSide) -> &[Level] {
        match side {
            HedgeSide::Buy => &self.asks,
            HedgeSide::Sell => &self.bids,
        }
    }

    fn mid(&self) -> Decimal {
        (self.bids[0].price + self.asks[0].price) / Decimal::TWO
    }

    fn in_bounds(&self, limit: Decimal) -> bool {
        price(limit)
            && self
                .bounds
                .is_none_or(|b| b.lower <= limit && limit <= b.upper)
    }
}

#[derive(Debug, Default)]
struct BasisModel {
    samples: u32,
    last_ms: u64,
    last_books: [u64; 2],
    session_open: Option<u64>,
    mean: f64,
    variance: f64,
}

impl BasisModel {
    fn update(
        &mut self,
        config: &BasisConfig,
        now: u64,
        books: [u64; 2],
        session_open: Option<u64>,
        basis: f64,
    ) -> Decision<BasisSignal> {
        let elapsed = now - self.last_ms;
        if elapsed > config.max_sample_gap_ms || session_open != self.session_open {
            *self = Self::default();
        }
        if self.samples > 0
            && (elapsed < config.min_sample_ms
                || books[0] <= self.last_books[0]
                || books[1] <= self.last_books[1])
        {
            return Err(Rejection::SampleCadence);
        }
        let sigma = self.variance.sqrt().max(config.volatility_floor_bps);
        let innovation = basis - self.mean;
        // Score against the past, then update. Winsorize tail innovations once
        // warmed up to keep a single dislocation from resetting the baseline.
        let ready = self.samples >= config.min_samples;
        let signal = BasisSignal {
            observed_bps: basis,
            mean_bps: self.mean,
            sigma_bps: sigma,
            z: innovation / sigma,
            prior_samples: self.samples,
        };
        if self.samples == 0 {
            self.mean = basis;
        } else {
            let alpha =
                -(-std::f64::consts::LN_2 * elapsed as f64 / config.half_life_ms as f64).exp_m1();
            let delta = if ready {
                innovation.clamp(-6.0 * sigma, 6.0 * sigma)
            } else {
                innovation
            };
            self.mean += alpha * delta;
            self.variance = (1.0 - alpha) * (self.variance + alpha * delta * delta);
        }
        self.samples = self.samples.saturating_add(1);
        self.last_ms = now;
        self.last_books = books;
        self.session_open = session_open;
        if ready {
            Ok(signal)
        } else {
            Err(Rejection::Warmup)
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DepthBand {
    base: Decimal,
    limit: Decimal,
}

#[derive(Debug)]
struct Depth {
    levels: [DepthBand; MAX_LEVELS],
    len: usize,
}

impl Depth {
    fn build(book: &Book, terms: &MarketTerms, side: HedgeSide, rules: Rules) -> Self {
        let buying = side == HedgeSide::Buy;
        let levels = book.side(side);
        let touch = levels[0].price;
        let max_impact = touch * rules.max_impact;
        let factor = Decimal::ONE
            + if buying {
                rules.limit_buffer
            } else {
                -rules.limit_buffer
            };
        let mut base = Decimal::ZERO;
        let mut depth = Self {
            levels: [DepthBand::default(); MAX_LEVELS],
            len: 0,
        };
        for level in levels {
            let padded = level.price * factor;
            let remainder = padded % terms.tick;
            let aligned = padded - remainder;
            let limit = if buying && remainder != Decimal::ZERO {
                aligned + terms.tick
            } else {
                aligned
            };
            if (limit - touch).abs() > max_impact || !book.in_bounds(limit) {
                break;
            }
            base += level.contracts * terms.base_per_contract * rules.participation;
            depth.levels[depth.len] = DepthBand { base, limit };
            depth.len += 1;
        }
        depth
    }

    fn bands(&self) -> &[DepthBand] {
        &self.levels[..self.len]
    }

    fn last(&self) -> Decision<DepthBand> {
        self.bands().last().copied().ok_or(Rejection::Capacity)
    }

    fn limit(&self, base: Decimal) -> Decision<Decimal> {
        self.bands()
            .iter()
            .find(|level| level.base >= base)
            .map(|level| level.limit)
            .ok_or(Rejection::Capacity)
    }
}

#[derive(Debug, Clone, Copy)]
struct Rules {
    participation: Decimal,
    max_impact: Decimal,
    limit_buffer: Decimal,
    max_base: Decimal,
    max_single_leg: Decimal,
    min_edge: Decimal,
    capital_charge: Decimal,
}

impl Rules {
    fn new(config: &PairConfig) -> Result<Self> {
        let planner = &config.planner;
        Ok(Self {
            participation: dec(planner.depth_fraction)?,
            max_impact: dec(config.max_depth_impact_bps)? / BPS,
            limit_buffer: dec(config.limit_buffer_bps)? / BPS,
            max_base: dec(planner.max_base_quantity)?,
            max_single_leg: dec(planner
                .max_leg_notional_usd
                .min(planner.max_unhedged_notional_usd))?,
            min_edge: dec(planner.min_net_edge_bps)?,
            capital_charge: dec(config.capital_charge_bps_per_day)? / BPS,
        })
    }
}

pub struct RelativeValue {
    config: PairConfig,
    rules: Rules,
    step: Decimal,
    basis: BasisModel,
    last_frame_ms: u64,
    last_book_ms: [u64; 2],
}

impl RelativeValue {
    pub fn new(config: PairConfig, registry: &VenueRegistry) -> Result<Self> {
        config.validate(registry)?;
        let rules = Rules::new(&config)?;
        let step = common_quantity_step(config.legs[0].base_step(), config.legs[1].base_step())?;
        Ok(Self {
            config,
            rules,
            step,
            basis: BasisModel::default(),
            last_frame_ms: 0,
            last_book_ms: [0; 2],
        })
    }

    fn book_times(&self, frame: &Frame) -> [u64; 2] {
        frame.legs.each_ref().map(|leg| leg.book.timestamp_ms)
    }

    fn usable_books(&self, frame: &Frame) -> bool {
        self.check_quote_skew(self.book_times(frame)).is_ok()
            && (0..2).all(|i| self.usable_book(frame, i))
    }

    fn usable_book(&self, frame: &Frame, i: usize) -> bool {
        self.check_book(frame, i).is_ok()
    }

    fn check_book(&self, frame: &Frame, i: usize) -> EntryDecision<()> {
        let book = &frame.legs[i].book;
        let gate = if book.timestamp_ms == 0 {
            EntryGate::BookMissing
        } else if book.timestamp_ms < self.last_book_ms[i] || book.timestamp_ms > frame.now_ms {
            EntryGate::BookClock
        } else if frame.now_ms - book.timestamp_ms > self.config.planner.max_quote_age_ms {
            EntryGate::BookStale
        } else if !book.valid_depth(&self.config.legs[i]) {
            EntryGate::BookInvalid
        } else {
            return Ok(());
        };
        Err(gate.on_leg(i))
    }

    fn check_quote_skew(&self, times: [u64; 2]) -> EntryDecision<()> {
        if times[0].abs_diff(times[1]) > self.config.planner.max_quote_skew_ms {
            return Err(EntryGate::QuoteSkew.into());
        }
        Ok(())
    }

    fn session_end(&self, frame: &Frame) -> Decision<u64> {
        match (self.config.asset_class, frame.equity_session) {
            (AssetClass::Crypto, None) => Ok(u64::MAX),
            (AssetClass::Equity, Some(session))
                if session.observed_at_ms > 0
                    && session.observed_at_ms <= frame.now_ms
                    && session.opens_at_ms > 0
                    && session.opens_at_ms <= frame.now_ms
                    && !session.halted =>
            {
                let end = session.closes_at_ms.min(session.clear_until_ms);
                if frame.now_ms < end {
                    Ok(end)
                } else {
                    Err(Rejection::Session)
                }
            }
            _ => Err(Rejection::Session),
        }
    }

    fn cutoff(&self, frame: &Frame) -> Decision<u64> {
        let cutoff = self
            .session_end(frame)?
            .saturating_sub(self.config.equity_close_buffer_ms);
        if frame.now_ms < cutoff {
            Ok(cutoff)
        } else {
            Err(Rejection::Session)
        }
    }

    fn basis_bps(&self, frame: &Frame) -> EntryDecision<f64> {
        self.config
            .reference_deadline_ms(frame.reference, frame.equity_session, frame.now_ms)
            .map_err(|reason| match reason {
                Rejection::OracleStale => EntryGate::ReferenceStale,
                _ => EntryGate::ReferenceInvalid,
            })?;
        let earliest = frame
            .equity_session
            .map_or(0, |session| session.opens_at_ms);
        for (i, leg) in frame.legs.iter().enumerate() {
            let validity = if leg.oracle.mode == OracleMode::LiveExternal {
                oracle_deadline_ms(
                    leg.oracle,
                    frame.now_ms,
                    earliest,
                    self.config.oracle_max_age_ms,
                )
            } else {
                Err(invalid_oracle_mode(leg.oracle))
            };
            validity.map_err(|reason| match reason {
                Rejection::OracleStale => EntryGate::VenueOracleStale.on_leg(i),
                _ => EntryGate::VenueOracleInvalid.on_leg(i),
            })?;
            if !self.within_reference(leg.oracle.price, frame.reference.price) {
                return Err(EntryGate::VenueOracleDeviation.on_leg(i));
            }
        }
        // Reject incoherent books instead of training the model on dislocations
        // caused by unit, contract or oracle mismatches.
        for (i, leg) in frame.legs.iter().enumerate() {
            if !self.within_reference(leg.book.mid(), frame.reference.price) {
                return Err(EntryGate::BookReferenceDeviation.on_leg(i));
            }
        }
        ((frame.legs[1].book.mid() - frame.legs[0].book.mid()) / frame.reference.price * BPS)
            .to_f64()
            .ok_or_else(|| EntryGate::ReferenceInvalid.into())
    }

    fn within_reference(&self, observed: Decimal, reference: Decimal) -> bool {
        ((observed - reference).abs() / reference * BPS)
            .to_f64()
            .is_some_and(|bps| bps <= self.config.max_oracle_deviation_bps)
    }

    /// Ingest a synchronized observation and possibly plan the next entry.
    /// Feed every frame in availability order, including frames during holds,
    /// so the next trade's baseline is fit on observations available then.
    pub fn observe(&mut self, frame: &Frame) -> Result<Decision<Plan>> {
        let options = EntryOptions {
            turnover_budget: self.config.mode.remaining_budget(
                Decimal::ZERO,
                Decimal::ZERO,
                Decimal::ZERO,
            ),
            ..Default::default()
        };
        Ok(self
            .sample(frame)?
            .and_then(|(signal, cutoff)| self.plan(frame, signal, cutoff, 0, options))
            .map_err(|blocked| blocked.gate.rejection()))
    }

    fn sample(&mut self, frame: &Frame) -> Result<EntryDecision<(BasisSignal, u64)>> {
        ensure!(
            frame.now_ms > self.last_frame_ms,
            "non-increasing replay availability time"
        );
        let times = self.book_times(frame);
        let regressed = times
            .iter()
            .enumerate()
            .any(|(i, time)| *time > 0 && *time < self.last_book_ms[i]);
        // Track each venue even if the other venue is stale. The simulator can
        // fill one leg independently and must never accept a regressed book.
        let books = [0, 1].map(|i| self.check_book(frame, i));
        for (i, book) in books.iter().enumerate() {
            if book.is_ok() {
                self.last_book_ms[i] = times[i];
            }
        }
        self.last_frame_ms = frame.now_ms;
        let result = self.observe_inner(frame, times, books);
        // Short gaps in valid books or external updates do not train the model.
        // The next usable sample enforces the configured maximum gap.
        if regressed
            || result.is_err_and(|blocked| {
                matches!(
                    blocked.gate.rejection(),
                    Rejection::Session | Rejection::Oracle
                )
            })
        {
            self.basis = BasisModel::default();
        }
        Ok(result)
    }

    fn observe_inner(
        &mut self,
        frame: &Frame,
        times: [u64; 2],
        books: [EntryDecision<()>; 2],
    ) -> EntryDecision<(BasisSignal, u64)> {
        let cutoff = self.cutoff(frame).map_err(|_| EntryGate::Session)?;
        books[0]?;
        books[1]?;
        self.check_quote_skew(times)?;
        let basis = self.basis_bps(frame)?;
        let signal = self
            .basis
            .update(
                &self.config.basis,
                frame.now_ms,
                times,
                frame.equity_session.map(|s| s.opens_at_ms),
                basis,
            )
            .map_err(|reason| match reason {
                Rejection::Warmup => EntryGate::Warmup,
                _ => EntryGate::SampleCadence,
            })?;
        Ok((signal, cutoff))
    }

    fn plan(
        &self,
        frame: &Frame,
        signal: BasisSignal,
        cutoff: u64,
        funding_guard_ms: u64,
        mut options: EntryOptions<'_>,
    ) -> EntryDecision<Plan> {
        let now = frame.now_ms;
        let mut horizon = self.config.planner.funding_horizon_ms;
        if self.config.mode.incentive().is_some() {
            // An incentive cycle unwinds as soon as it is paired. Reserve
            // one more execution window before the hard close trigger.
            horizon = horizon.min(self.config.execution_window_ms.saturating_mul(2));
        }
        let max_hold = now.checked_add(horizon).ok_or(EntryGate::Session)?;
        if let Some(policy) = self.config.mode.incentive()
            && (!policy.active_at(now)
                || max_hold.saturating_add(self.config.execution_window_ms)
                    > policy.eligible_until_ms)
        {
            return Err(EntryGate::TurnoverEligibility.into());
        }
        let mut depth = None;
        if self.config.strategy != Strategy::FundingCarry || !self.config.optimize_funding_horizon {
            return self.plan_for_hold(frame, signal, max_hold, cutoff, &mut depth, &mut options);
        }
        let max_hold = max_hold.min(
            cutoff
                .checked_sub(self.config.execution_window_ms)
                .filter(|latest| *latest > now)
                .ok_or(EntryGate::Session)?,
        );
        // The carry bound credits payments strictly before the hold deadline.
        // Leave the full execution window after the settlement guard.
        let after_payment = funding_guard_ms.saturating_add(1);
        let Some(last_payment) = max_hold
            .checked_sub(after_payment)
            .filter(|last| *last > now)
        else {
            return Err(EntryGate::FundingNoCredit.into());
        };
        let mut holds = Vec::new();
        for (i, leg) in self.config.legs.iter().enumerate() {
            let (first, count) = leg
                .funding
                .window(now, last_payment)
                .ok_or(EntryGate::FundingForecast.on_leg(i))?;
            holds.extend(
                (0..count.min(MAX_FUNDING_POINTS as u64))
                    .map(|index| first + index * leg.funding.interval_ms + after_payment),
            );
        }
        holds.sort_unstable();
        holds.dedup();
        let mut best: Option<Plan> = None;
        let mut rejection: Option<BlockedEntry> = None;
        for hold in holds {
            match self.plan_for_hold(frame, signal, hold, cutoff, &mut depth, &mut options) {
                Ok(plan)
                    if best
                        .as_ref()
                        .is_none_or(|previous| plan.funding_rank() > previous.funding_rank()) =>
                {
                    best = Some(plan);
                }
                Ok(_) => {}
                Err(blocked) => {
                    if rejection.is_none_or(|previous| previous.gate < blocked.gate) {
                        rejection = Some(blocked);
                    }
                    // Later unwinds would require the same missing evidence.
                    if blocked.gate == EntryGate::FundingForecast {
                        break;
                    }
                }
            }
        }
        best.ok_or_else(|| rejection.unwrap_or_else(|| EntryGate::FundingNoCredit.into()))
    }

    fn plan_for_hold(
        &self,
        frame: &Frame,
        signal: BasisSignal,
        hold_until: u64,
        cutoff: u64,
        depth: &mut Option<[[Depth; 2]; 2]>,
        options: &mut EntryOptions<'_>,
    ) -> EntryDecision<Plan> {
        let now = frame.now_ms;
        let unwind_until = hold_until
            .checked_add(self.config.execution_window_ms)
            .ok_or(EntryGate::Session)?;
        if unwind_until > cutoff {
            return Err(EntryGate::Session.into());
        }
        let inputs_expire = frame.legs.iter().fold(
            self.config
                .reference_deadline_ms(frame.reference, frame.equity_session, now)
                .map_err(|reason| match reason {
                    Rejection::OracleStale => EntryGate::ReferenceStale,
                    _ => EntryGate::ReferenceInvalid,
                })?,
            |time, leg| {
                time.min(
                    leg.book
                        .timestamp_ms
                        .saturating_add(self.config.planner.max_quote_age_ms),
                )
                .min(
                    leg.oracle
                        .timestamp_ms
                        .saturating_add(self.config.oracle_max_age_ms),
                )
            },
        );
        let mut entry_until = now
            .saturating_add(self.config.execution_window_ms)
            .min(inputs_expire);
        // The planned hold must start after the last permitted entry fill.
        if entry_until <= now || entry_until >= hold_until {
            return Err(EntryGate::EntryWindow.into());
        }
        for (i, leg) in frame.legs.iter().enumerate() {
            let (_, count) = self.config.legs[i]
                .funding
                .window(now, unwind_until)
                .ok_or(EntryGate::FundingForecast)?;
            if count > 0 {
                let forecast = leg
                    .forecast
                    .as_ref()
                    .ok_or(EntryGate::FundingForecast.on_leg(i))?;
                entry_until = entry_until.min(
                    forecast
                        .observed_at_ms
                        .saturating_add(self.config.planner.max_funding_age_ms),
                );
            }
        }
        if entry_until <= now {
            return Err(EntryGate::FundingForecast.into());
        }
        let bps = &self.config.basis;
        if signal.z.abs() >= bps.stop_z {
            return Err(EntryGate::BasisBeyondStop.into());
        }
        let incentive = self.config.mode.incentive();
        let mean_reversion = match self.config.strategy {
            Strategy::FundingCarry => Decimal::ZERO,
            Strategy::BasisReversion if incentive.is_some() => Decimal::ZERO,
            Strategy::BasisReversion if signal.z.abs() >= bps.entry_z => {
                dec((signal.observed_bps - signal.mean_bps).abs() * bps.reversion_fraction)
                    .map_err(|_| EntryGate::NetEdge)?
                    / BPS
                    * frame.reference.price
            }
            Strategy::BasisReversion => return Err(EntryGate::BasisBelowEntry.into()),
        };
        let reserve = dec(self
            .config
            .planner
            .exit_basis_reserve_bps
            .max(signal.sigma_bps * bps.stress_sigma))
        .map_err(|_| EntryGate::NetEdge)?
            / BPS
            * frame.reference.price;
        let depth = depth.get_or_insert_with(|| {
            [0, 1].map(|i| {
                [HedgeSide::Buy, HedgeSide::Sell].map(|side| {
                    Depth::build(&frame.legs[i].book, &self.config.legs[i], side, self.rules)
                })
            })
        });
        let mut best: Option<Plan> = None;
        let mut rejected = if self.config.strategy == Strategy::FundingCarry {
            EntryGate::FundingNoCredit
        } else {
            EntryGate::Capacity
        };
        let rank = |plan: &Plan| match plan.modeled_eligible_turnover_quote {
            Some(turnover) => (plan.net_edge / turnover, turnover),
            None => plan.funding_rank(),
        };
        for buy_leg in 0..2 {
            if self.config.strategy == Strategy::BasisReversion
                && incentive.is_none()
                && (buy_leg == 0) != (signal.z > 0.0)
            {
                continue;
            }
            let window = [entry_until, hold_until, unwind_until];
            let funding = self
                .funding_bound(frame, buy_leg, window)
                .map_err(|_| EntryGate::FundingForecast)?;
            if self.config.strategy == Strategy::FundingCarry && funding <= Decimal::ZERO {
                continue;
            }
            let score = Score {
                signal,
                buy_leg,
                funding,
                mean_reversion,
                reserve,
                window,
            };
            match self.size_plan(frame, depth, score, options) {
                Ok(plan)
                    if best
                        .as_ref()
                        .is_none_or(|current| rank(&plan) > rank(current)) =>
                {
                    best = Some(plan);
                }
                Ok(_) => {}
                Err(reason) => {
                    let gate = match reason {
                        Rejection::Edge => EntryGate::NetEdge,
                        Rejection::FundingReturnBelowFloor => EntryGate::FundingReturnBelowFloor,
                        Rejection::TurnoverBudget => EntryGate::TurnoverBudget,
                        Rejection::TurnoverCost => EntryGate::TurnoverCost,
                        _ => EntryGate::Capacity,
                    };
                    rejected = rejected.max(gate);
                }
            }
        }
        best.ok_or_else(|| rejected.into())
    }

    fn funding_bound(&self, frame: &Frame, buy_leg: usize, window: [u64; 3]) -> Decision<Decimal> {
        let [entry_until, hold_until, unwind_until] = window;
        let now = frame.now_ms;
        let mut bound = Decimal::ZERO;
        for i in 0..2 {
            let schedule = self.config.legs[i].funding;
            let (first, count) = schedule
                .window(now, unwind_until)
                .ok_or(Rejection::Funding)?;
            if count == 0 {
                continue;
            }
            let forecast = frame.legs[i].forecast.as_ref().ok_or(Rejection::Funding)?;
            if !fresh(
                forecast.observed_at_ms,
                now,
                self.config.planner.max_funding_age_ms,
            ) || forecast.payments.len() > MAX_FUNDING_POINTS
                || forecast
                    .payments
                    .windows(2)
                    .any(|w| w[0].at_ms >= w[1].at_ms)
                || count > MAX_FUNDING_POINTS as u64
            {
                return Err(Rejection::Funding);
            }
            let mut points = forecast.payments.iter().filter(|p| p.at_ms > now);
            for index in 0..count {
                let time = first + index * schedule.interval_ms;
                let point = points.next().ok_or(Rejection::Funding)?;
                if point.at_ms != time
                    || point.rate.abs() > Decimal::ONE
                    || !(Decimal::ZERO..=BPS).contains(&point.uncertainty_bps)
                    || !price(point.oracle_price)
                    || !self.within_reference(point.oracle_price, frame.reference.price)
                {
                    return Err(Rejection::Funding);
                }
                let signed_rate = if i == buy_leg {
                    -point.rate
                } else {
                    point.rate
                };
                let lower = (signed_rate - point.uncertainty_bps / BPS) * point.oracle_price;
                // Avoid credit near entry/exit, or when basis reversion may exit
                // early. Always reserve plausible debits while a leg may be open.
                let credit = self.config.strategy == Strategy::FundingCarry
                    && time > entry_until
                    && time < hold_until;
                bound += if credit && lower > Decimal::ZERO {
                    lower
                        * self
                            .config
                            .funding_carry_policy
                            .map_or(Decimal::ONE, |policy| {
                                policy.credit_factor(forecast.observed_at_ms, time)
                            })
                } else {
                    lower.min(Decimal::ZERO)
                };
            }
        }
        Ok(bound)
    }

    fn size_plan(
        &self,
        frame: &Frame,
        depth: &[[Depth; 2]; 2],
        score: Score,
        options: &mut EntryOptions<'_>,
    ) -> Decision<Plan> {
        let mut cap = self.rules.max_base;
        for curve in depth.iter().flatten() {
            cap = cap.min(curve.last()?.base);
        }
        let cap = floor_step(cap, self.step).map_err(|_| Rejection::Capacity)?;
        if cap <= Decimal::ZERO {
            return Err(Rejection::Capacity);
        }

        // Using each marginal limit for the full order bounds taker cost
        // conservatively. Per-base economics are constant between level
        // boundaries, so the rightmost common lot in each band suffices.
        let candidates = std::iter::once(cap).chain(
            depth
                .iter()
                .flatten()
                .flat_map(|curve| curve.bands().iter().map(|b| b.base))
                .filter(|size| *size < cap),
        );
        let mut best: Option<((Decimal, Decimal), Decimal, Economics)> = None;
        let mut sized = false;
        let mut budget_blocked = false;
        let mut funding_return_blocked = false;
        let mids = frame.legs.each_ref().map(|leg| leg.book.mid());
        let days = Decimal::from(score.window[2] - frame.now_ms) / Decimal::from(DAY_MS);
        let budget = frame
            .legs
            .each_ref()
            .map(|leg| leg.book.available_notional.min(self.rules.max_single_leg));
        let risk_price = |i: usize, e: &Economics| {
            e.entry_limits[i]
                .max(e.exit_limits[i])
                .max(frame.reference.price)
                .max(frame.legs[i].oracle.price)
        };
        let fits = |qty: Decimal, econ: &Economics| {
            (0..2).all(|i| {
                qty * risk_price(i, econ) <= budget[i]
                    && qty >= self.config.legs[i].min_base(econ.entry_limits[i])
                    && qty >= self.config.legs[i].min_base(econ.exit_limits[i])
            })
        };
        let net_bps = |net| net / frame.reference.price * BPS;
        let incentive = self.config.mode.incentive();
        let acceptable = |net, economics: &Economics| match incentive {
            Some(policy) => policy.within_cost(net, economics.leg_turnover(policy.eligible_leg)),
            None => net > Decimal::ZERO && net_bps(net) >= self.rules.min_edge,
        };
        let daily_return = |net: Decimal, econ: &Economics| {
            self.config.funding_carry_policy.map(|_| {
                // Reserve both legs at their risk prices. This gross proxy
                // avoids treating venue margin or net delta as free capital.
                let gross_per_base = risk_price(0, econ) + risk_price(1, econ);
                net * BPS / (gross_per_base * days)
            })
        };
        let daily_floor = self
            .config
            .funding_carry_policy
            .and_then(|p| p.min_net_return_bps_per_day);
        let below_daily_floor = |net, econ: &Economics| {
            daily_floor
                .zip(daily_return(net, econ))
                .is_some_and(|(min, actual)| actual < min)
        };
        for candidate in candidates {
            let mut qty = floor_step(candidate, self.step).map_err(|_| Rejection::Capacity)?;
            if qty <= Decimal::ZERO {
                continue;
            }
            let mut econ = self.economics(depth, score, qty, mids, days)?;
            // Size at the risk prices of this band, so unrelated deep levels
            // cannot consume the notional budget of a smaller executable lot.
            let affordable = (0..2).fold(qty, |q, i| q.min(budget[i] / risk_price(i, &econ)));
            if affordable < qty {
                qty = floor_step(affordable, self.step).map_err(|_| Rejection::Capacity)?;
                if qty <= Decimal::ZERO {
                    continue;
                }
                econ = self.economics(depth, score, qty, mids, days)?;
            }
            if !fits(qty, &econ) {
                continue;
            }
            sized = true;
            let mut net = econ.net(score);
            if let Some(best) = options.best_edge_bps.as_deref_mut() {
                let edge = net_bps(net);
                *best = Some(best.map_or(edge, |previous| previous.max(edge)));
            }
            if !acceptable(net, &econ) {
                continue;
            }
            if below_daily_floor(net, &econ) {
                funding_return_blocked = true;
                continue;
            }
            if let Some(limit) = options.turnover_budget {
                let affordable = limit.cap(qty, &econ, net);
                if affordable < qty {
                    qty = floor_step(affordable, self.step).map_err(|_| Rejection::Capacity)?;
                    if qty <= Decimal::ZERO {
                        budget_blocked = true;
                        continue;
                    }
                    econ = self.economics(depth, score, qty, mids, days)?;
                    net = econ.net(score);
                    // Repricing can cross a depth band. Check its exact costs
                    // again; the smaller band's boundary is also enumerated.
                    if !fits(qty, &econ) || limit.cap(qty, &econ, net) < qty {
                        budget_blocked = true;
                        continue;
                    }
                    if !acceptable(net, &econ) {
                        continue;
                    }
                    if below_daily_floor(net, &econ) {
                        funding_return_blocked = true;
                        continue;
                    }
                }
            }
            let rank = match incentive {
                Some(policy) => {
                    let eligible = econ.leg_turnover(policy.eligible_leg);
                    (net / eligible, eligible * qty)
                }
                None => (net * qty, Decimal::ZERO),
            };
            if best.as_ref().is_none_or(|(previous, ..)| rank > *previous) {
                best = Some((rank, qty, econ));
            }
        }
        let (_, qty, econ) = best.ok_or(if budget_blocked {
            Rejection::TurnoverBudget
        } else if funding_return_blocked {
            Rejection::FundingReturnBelowFloor
        } else if sized && incentive.is_some() {
            Rejection::TurnoverCost
        } else if sized {
            Rejection::Edge
        } else {
            Rejection::Capacity
        })?;
        let sides = sides(score.buy_leg);
        let hedge = self
            .hedge_plan(
                sides,
                econ.entry_limits,
                qty,
                score.window[0],
                format!("rv-entry-{}", frame.now_ms),
                depth,
            )
            .map_err(|_| Rejection::Capacity)?;
        let net = econ.net(score);
        Ok(Plan {
            strategy: self.config.strategy,
            buy_leg: score.buy_leg,
            basis: score.signal,
            modeled_convergence: score.mean_reversion * qty,
            entry_cost: econ.entry * qty,
            exit_cost: econ.exit * qty,
            basis_reserve: score.reserve * qty,
            funding_lower_bound: score.funding * qty,
            capital_charge: econ.capital * qty,
            net_edge: net * qty,
            net_edge_bps: net / frame.reference.price * BPS,
            funding_return_bps_per_day: daily_return(net, &econ),
            modeled_turnover_quote: econ.turnover_per_base() * qty,
            modeled_fees_quote: econ.fees * qty,
            modeled_eligible_turnover_quote: incentive
                .map(|policy| econ.leg_turnover(policy.eligible_leg) * qty),
            hold_until_ms: score.window[1],
            unwind_until_ms: score.window[2],
            hedge,
        })
    }

    fn economics(
        &self,
        depth: &[[Depth; 2]; 2],
        score: Score,
        qty: Decimal,
        mid: [Decimal; 2],
        days: Decimal,
    ) -> Decision<Economics> {
        let mut econ = Economics::default();
        for i in 0..2 {
            let is_buy = i == score.buy_leg;
            let entry_limit = depth[i][usize::from(!is_buy)].limit(qty)?;
            let exit_limit = depth[i][usize::from(is_buy)].limit(qty)?;
            let fee = self.config.legs[i].taker_fee_bps / BPS;
            let sign = if is_buy { Decimal::ONE } else { -Decimal::ONE };
            econ.entry_limits[i] = entry_limit;
            econ.exit_limits[i] = exit_limit;
            let entry_fee = entry_limit * fee;
            let exit_fee = exit_limit * fee;
            econ.entry += sign * (entry_limit - mid[i]) + entry_fee;
            econ.exit += sign * (mid[i] - exit_limit) + exit_fee;
            econ.fees += entry_fee + exit_fee;
            econ.capital += entry_limit.max(exit_limit) * self.rules.capital_charge * days;
        }
        Ok(econ)
    }

    fn hedge_plan(
        &self,
        sides: [HedgeSide; 2],
        limits: [Decimal; 2],
        qty: Decimal,
        deadline: u64,
        execution_id: String,
        depth: &[[Depth; 2]; 2],
    ) -> Result<HedgePlan> {
        let specs = [0, 1].map(|i| {
            let leg = &self.config.legs[i];
            LegSpec {
                venue: leg.venue.clone(),
                side: sides[i],
                quantity_step: leg.base_step(),
                min_base: leg.min_base(limits[i]).max(leg.base_step()),
                limit_price: limits[i],
                max_base: qty,
                max_notional: qty * limits[i],
            }
        });
        let cap = |i: usize| {
            depth[i][usize::from(sides[i] == HedgeSide::Sell)]
                .last()
                .map(|band| band.base)
        };
        // Lead with the thinner book, leaving the larger displayed capacity as
        // the hedge. The whole requested size fits the single-leg risk budget.
        let primary = usize::from(cap(1)? < cap(0)?);
        let [a, b] = specs;
        let (primary, hedge) = if primary == 0 { (a, b) } else { (b, a) };
        let plan = HedgePlan {
            execution_id,
            instrument: self.config.legs[0].underlying_id.clone(),
            primary,
            hedge,
            target_base: qty,
            max_unhedged_base: qty,
            deadline_ms: deadline,
            max_order_attempts: 8,
        };
        plan.validate()?;
        Ok(plan)
    }
}

#[derive(Debug, Clone, Copy)]
struct Score {
    signal: BasisSignal,
    buy_leg: usize,
    funding: Decimal,
    mean_reversion: Decimal,
    reserve: Decimal,
    window: [u64; 3],
}

#[derive(Debug, Default)]
struct Economics {
    entry_limits: [Decimal; 2],
    exit_limits: [Decimal; 2],
    entry: Decimal,
    exit: Decimal,
    fees: Decimal,
    capital: Decimal,
}

impl Economics {
    fn turnover_per_base(&self) -> Decimal {
        self.entry_limits.iter().chain(&self.exit_limits).sum()
    }

    fn leg_turnover(&self, leg: usize) -> Decimal {
        self.entry_limits[leg] + self.exit_limits[leg]
    }

    fn net(&self, score: Score) -> Decimal {
        score.mean_reversion + score.funding - self.entry - self.exit - score.reserve - self.capital
    }
}

fn sides(buy_leg: usize) -> [HedgeSide; 2] {
    if buy_leg == 0 {
        [HedgeSide::Buy, HedgeSide::Sell]
    } else {
        [HedgeSide::Sell, HedgeSide::Buy]
    }
}

/// Parameters for dual-pointer marginal cross-book depth pricing (`ARB-IMP-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MarginalCrossParams {
    /// Buy-side fee in bps (positive = fee, negative = maker rebate).
    #[serde(with = "rust_decimal::serde::str")]
    pub buy_fee_bps: Decimal,
    /// Sell-side fee in bps (positive = fee, negative = maker rebate).
    #[serde(with = "rust_decimal::serde::str")]
    pub sell_fee_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_net_edge_bps: Decimal,
    /// Fraction of raw crossable base depth to target (`(0, 1]`).
    #[serde(with = "rust_decimal::serde::str")]
    pub take_fraction: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub max_base: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub min_base: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub step_base: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub buy_tick: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub sell_tick: Decimal,
}

/// Bounded cross-book quote derived from marginal level-by-level matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MarginalCrossQuote {
    #[serde(with = "rust_decimal::serde::str")]
    pub base_quantity: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub raw_crossable_base: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub buy_limit_price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub sell_limit_price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub buy_vwap: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub sell_vwap: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub marginal_net_edge_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub vwap_net_edge_bps: Decimal,
    pub buy_levels_used: usize,
    pub sell_levels_used: usize,
}

fn validate_marginal_book_side(
    levels: &[Level],
    base_per_contract: Decimal,
    ascending: bool,
    side_name: &str,
) -> Result<()> {
    for level in levels {
        ensure!(
            level.price > Decimal::ZERO,
            "{side_name} level price must be positive"
        );
        ensure!(
            level.contracts > Decimal::ZERO,
            "{side_name} level contracts must be positive"
        );
        level
            .contracts
            .checked_mul(base_per_contract)
            .with_context(|| format!("{side_name} level base size overflow"))?;
    }
    for window in levels.windows(2) {
        let monotonic = if ascending {
            window[0].price < window[1].price
        } else {
            window[0].price > window[1].price
        };
        ensure!(
            monotonic,
            "{side_name} book prices must be strictly monotonic"
        );
    }
    Ok(())
}

fn validate_marginal_inputs(
    buy_asks: &[Level],
    sell_bids: &[Level],
    buy_base_per_contract: Decimal,
    sell_base_per_contract: Decimal,
    params: &MarginalCrossParams,
) -> Result<()> {
    ensure!(
        params.take_fraction > Decimal::ZERO && params.take_fraction <= Decimal::ONE,
        "take_fraction must be in (0, 1]"
    );
    ensure!(params.max_base > Decimal::ZERO, "max_base must be positive");
    ensure!(
        params.min_base >= Decimal::ZERO && params.min_base <= params.max_base,
        "min_base must be in [0, max_base]"
    );
    ensure!(
        params.step_base > Decimal::ZERO,
        "step_base must be positive"
    );
    ensure!(params.buy_tick > Decimal::ZERO, "buy_tick must be positive");
    ensure!(
        params.sell_tick > Decimal::ZERO,
        "sell_tick must be positive"
    );
    ensure!(
        buy_base_per_contract > Decimal::ZERO,
        "buy_base_per_contract must be positive"
    );
    ensure!(
        sell_base_per_contract > Decimal::ZERO,
        "sell_base_per_contract must be positive"
    );
    ensure!(
        params.buy_fee_bps > -BPS,
        "buy_fee_bps rebate cannot imply non-positive effective buy price"
    );
    validate_marginal_book_side(buy_asks, buy_base_per_contract, true, "buy_asks")?;
    validate_marginal_book_side(sell_bids, sell_base_per_contract, false, "sell_bids")?;
    Ok(())
}

fn floor_to_step(value: Decimal, step: Decimal) -> Result<Decimal> {
    ensure!(
        value >= Decimal::ZERO && step > Decimal::ZERO,
        "floor_to_step requires non-negative value and positive step"
    );
    let mut steps = value
        .checked_div(step)
        .context("step division overflow")?
        .trunc();
    // `value / step` rounds to 28 digits, so `trunc()` can overshoot by 1 step
    // when the exact ratio lies just below an integer.
    loop {
        match steps.checked_mul(step) {
            Some(aligned) if aligned <= value => {
                if aligned.checked_add(step).is_some_and(|next| next <= value) {
                    steps = steps
                        .checked_add(Decimal::ONE)
                        .context("step count overflow")?;
                    continue;
                }
                return Ok(aligned);
            }
            Some(_) | None => {
                steps = steps
                    .checked_sub(Decimal::ONE)
                    .context("step count underflow")?;
            }
        }
    }
}

fn round_price_down_to_tick(price: Decimal, tick: Decimal) -> Result<Decimal> {
    floor_to_step(price, tick)
}

fn round_price_up_to_tick(price: Decimal, tick: Decimal) -> Result<Decimal> {
    let down = round_price_down_to_tick(price, tick)?;
    if down == price {
        Ok(down)
    } else {
        down.checked_add(tick)
            .context("price tick rounding overflow")
    }
}

fn marginal_edge_bps(
    buy_px: Decimal,
    sell_px: Decimal,
    params: &MarginalCrossParams,
) -> Result<Decimal> {
    let buy_factor = Decimal::ONE
        .checked_add(
            params
                .buy_fee_bps
                .checked_div(BPS)
                .context("buy fee scaling overflow")?,
        )
        .context("buy fee factor overflow")?;
    let sell_factor = Decimal::ONE
        .checked_sub(
            params
                .sell_fee_bps
                .checked_div(BPS)
                .context("sell fee scaling overflow")?,
        )
        .context("sell fee factor overflow")?;
    let eff_buy = buy_px
        .checked_mul(buy_factor)
        .context("effective buy price overflow")?;
    ensure!(
        eff_buy > Decimal::ZERO,
        "effective buy price must be positive"
    );
    let eff_sell = sell_px
        .checked_mul(sell_factor)
        .context("effective sell price overflow")?;
    eff_sell
        .checked_sub(eff_buy)
        .context("net edge difference overflow")?
        .checked_div(eff_buy)
        .context("net edge division overflow")?
        .checked_mul(BPS)
        .context("net edge bps scaling overflow")
}

fn sweep_vwap_and_limit(
    levels: &[Level],
    base_per_contract: Decimal,
    target_base: Decimal,
) -> Result<(Decimal, Decimal, usize)> {
    ensure!(
        target_base > Decimal::ZERO,
        "sweep target_base must be positive"
    );
    let mut remaining = target_base;
    let mut notional = Decimal::ZERO;
    let mut worst_price = Decimal::ZERO;
    let mut levels_used = 0usize;

    for level in levels {
        let level_base = level
            .contracts
            .checked_mul(base_per_contract)
            .context("level base size overflow")?;
        let take = remaining.min(level_base);
        if take > Decimal::ZERO {
            let level_notional = take
                .checked_mul(level.price)
                .context("level notional overflow")?;
            notional = notional
                .checked_add(level_notional)
                .context("cumulative sweep notional overflow")?;
            worst_price = level.price;
            levels_used += 1;
            remaining -= take;
            if remaining == Decimal::ZERO {
                break;
            }
        }
    }

    ensure!(
        remaining == Decimal::ZERO,
        "insufficient book depth for target base quantity"
    );
    let vwap = if levels_used == 1 {
        worst_price
    } else {
        notional
            .checked_div(target_base)
            .context("vwap division overflow")?
    };
    Ok((vwap, worst_price, levels_used))
}

/// Computes the crossable base quantity, VWAPs, net edge, and tick-rounded
/// limit prices across two opposite-side L2 books using a two-pointer
/// marginal level sweep.
pub fn crossable_marginal_depth(
    buy_asks: &[Level],
    sell_bids: &[Level],
    buy_base_per_contract: Decimal,
    sell_base_per_contract: Decimal,
    params: &MarginalCrossParams,
) -> Result<Option<MarginalCrossQuote>> {
    validate_marginal_inputs(
        buy_asks,
        sell_bids,
        buy_base_per_contract,
        sell_base_per_contract,
        params,
    )?;
    if buy_asks.is_empty() || sell_bids.is_empty() {
        return Ok(None);
    }

    let mut i = 0usize;
    let mut j = 0usize;
    let mut rem_buy = buy_asks[0]
        .contracts
        .checked_mul(buy_base_per_contract)
        .context("buy level base size overflow")?;
    let mut rem_sell = sell_bids[0]
        .contracts
        .checked_mul(sell_base_per_contract)
        .context("sell level base size overflow")?;
    let mut raw_crossable_base = Decimal::ZERO;

    loop {
        let edge_bps = marginal_edge_bps(buy_asks[i].price, sell_bids[j].price, params)?;
        if edge_bps < params.min_net_edge_bps {
            break;
        }
        let slice = rem_buy.min(rem_sell);
        raw_crossable_base = raw_crossable_base
            .checked_add(slice)
            .context("raw crossable base overflow")?;
        rem_buy -= slice;
        rem_sell -= slice;

        if rem_buy == Decimal::ZERO {
            i += 1;
            if i == buy_asks.len() {
                break;
            }
            rem_buy = buy_asks[i]
                .contracts
                .checked_mul(buy_base_per_contract)
                .context("buy level base size overflow")?;
        }
        if rem_sell == Decimal::ZERO {
            j += 1;
            if j == sell_bids.len() {
                break;
            }
            rem_sell = sell_bids[j]
                .contracts
                .checked_mul(sell_base_per_contract)
                .context("sell level base size overflow")?;
        }
    }

    if raw_crossable_base <= Decimal::ZERO {
        return Ok(None);
    }

    let desired = raw_crossable_base
        .checked_mul(params.take_fraction)
        .context("take fraction scaling overflow")?
        .min(params.max_base);
    let base_quantity = floor_to_step(desired, params.step_base)?;
    if base_quantity <= Decimal::ZERO || base_quantity < params.min_base {
        return Ok(None);
    }

    let (buy_vwap, worst_buy_px, buy_levels_used) =
        sweep_vwap_and_limit(buy_asks, buy_base_per_contract, base_quantity)?;
    let (sell_vwap, worst_sell_px, sell_levels_used) =
        sweep_vwap_and_limit(sell_bids, sell_base_per_contract, base_quantity)?;

    let buy_limit_price = round_price_up_to_tick(worst_buy_px, params.buy_tick)?;
    let sell_limit_price = round_price_down_to_tick(worst_sell_px, params.sell_tick)?;

    // Because both sides consume the exact same cumulative `base_quantity`, the
    // marginal slice at `base_quantity` pairs `worst_buy_px` with `worst_sell_px`.
    let marginal_net_edge_bps = marginal_edge_bps(worst_buy_px, worst_sell_px, params)?;
    let vwap_net_edge_bps = marginal_edge_bps(buy_vwap, sell_vwap, params)?;

    Ok(Some(MarginalCrossQuote {
        base_quantity,
        raw_crossable_base,
        buy_limit_price,
        sell_limit_price,
        buy_vwap,
        sell_vwap,
        marginal_net_edge_bps,
        vwap_net_edge_bps,
        buy_levels_used,
        sell_levels_used,
    }))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod marginal_cross_tests {
    use super::*;

    fn dec_str(value: &str) -> Decimal {
        value.parse().unwrap()
    }

    fn lvl(price: &str, contracts: &str) -> Level {
        Level {
            price: dec_str(price),
            contracts: dec_str(contracts),
        }
    }

    fn base_params() -> MarginalCrossParams {
        MarginalCrossParams {
            buy_fee_bps: dec_str("2"),
            sell_fee_bps: dec_str("3"),
            min_net_edge_bps: dec_str("10"),
            take_fraction: dec_str("1"),
            max_base: dec_str("10"),
            min_base: dec_str("0.1"),
            step_base: dec_str("0.1"),
            buy_tick: dec_str("0.05"),
            sell_tick: dec_str("0.05"),
        }
    }

    #[test]
    fn marginal_cross_sweeps_asymmetric_thin_l1_and_cuts_off_unprofitable_l3() {
        let buy_asks = [lvl("100.00", "1"), lvl("100.10", "8"), lvl("100.50", "10")];
        let sell_bids = [
            lvl("100.40", "0.5"),
            lvl("100.30", "1.0"),
            lvl("100.05", "5.0"),
        ];
        let params = base_params();
        let quote =
            crossable_marginal_depth(&buy_asks, &sell_bids, dec_str("0.5"), dec_str("2"), &params)
                .unwrap()
                .expect("crossable depth must exist");

        assert_eq!(quote.raw_crossable_base, dec_str("3.0"));
        assert_eq!(quote.base_quantity, dec_str("3.0"));
        assert_eq!(quote.buy_levels_used, 2);
        assert_eq!(quote.sell_levels_used, 2);
        assert_eq!(quote.buy_limit_price, dec_str("100.10"));
        assert_eq!(quote.sell_limit_price, dec_str("100.30"));

        let expected_buy_vwap = dec_str("300.25") / dec_str("3");
        let expected_sell_vwap = dec_str("301.00") / dec_str("3");
        assert_eq!(quote.buy_vwap, expected_buy_vwap);
        assert_eq!(quote.sell_vwap, expected_sell_vwap);

        let buy_factor = dec_str("1.0002");
        let sell_factor = dec_str("0.9997");
        let expected_marginal_eff_buy = dec_str("100.10") * buy_factor;
        let expected_marginal_eff_sell = dec_str("100.30") * sell_factor;
        let expected_marginal_edge = (expected_marginal_eff_sell - expected_marginal_eff_buy)
            / expected_marginal_eff_buy
            * BPS;
        assert_eq!(quote.marginal_net_edge_bps, expected_marginal_edge);

        let expected_vwap_eff_buy = expected_buy_vwap * buy_factor;
        let expected_vwap_eff_sell = expected_sell_vwap * sell_factor;
        let expected_vwap_edge =
            (expected_vwap_eff_sell - expected_vwap_eff_buy) / expected_vwap_eff_buy * BPS;
        assert_eq!(quote.vwap_net_edge_bps, expected_vwap_edge);
        assert!(quote.marginal_net_edge_bps >= params.min_net_edge_bps);
        assert!(quote.vwap_net_edge_bps > quote.marginal_net_edge_bps);
    }

    #[test]
    fn take_fraction_step_floor_and_directional_tick_rounding() {
        let buy_asks = [lvl("100.003", "1"), lvl("100.044", "3")];
        let sell_bids = [lvl("100.498", "2"), lvl("100.303", "2")];
        let params = MarginalCrossParams {
            buy_fee_bps: Decimal::ZERO,
            sell_fee_bps: Decimal::ZERO,
            min_net_edge_bps: dec_str("10"),
            take_fraction: dec_str("0.6"),
            max_base: dec_str("10"),
            min_base: dec_str("0.5"),
            step_base: dec_str("0.5"),
            buy_tick: dec_str("0.01"),
            sell_tick: dec_str("0.01"),
        };

        let quote =
            crossable_marginal_depth(&buy_asks, &sell_bids, Decimal::ONE, Decimal::ONE, &params)
                .unwrap()
                .expect("expected partial take quote");

        assert_eq!(quote.raw_crossable_base, dec_str("4"));
        assert_eq!(quote.base_quantity, dec_str("2.0"));
        assert_eq!(quote.buy_levels_used, 2);
        assert_eq!(quote.sell_levels_used, 1);
        assert_eq!(quote.buy_vwap, dec_str("100.0235"));
        assert_eq!(quote.sell_vwap, dec_str("100.498"));
        assert_eq!(quote.buy_limit_price, dec_str("100.05"));
        assert_eq!(quote.sell_limit_price, dec_str("100.49"));

        let expected_marginal_edge =
            (dec_str("100.498") - dec_str("100.044")) / dec_str("100.044") * BPS;
        assert_eq!(quote.marginal_net_edge_bps, expected_marginal_edge);

        // Max base capping still floors to `step_base`.
        let capped = MarginalCrossParams {
            take_fraction: dec_str("1"),
            max_base: dec_str("1.75"),
            ..params
        };
        let capped_quote =
            crossable_marginal_depth(&buy_asks, &sell_bids, Decimal::ONE, Decimal::ONE, &capped)
                .unwrap()
                .expect("expected capped quote");
        assert_eq!(capped_quote.base_quantity, dec_str("1.5"));

        // Guard against 28-digit division rounding up when ratio sits just below an integer.
        assert_eq!(
            round_price_down_to_tick(dec_str("0.8999999999999999999999999999"), dec_str("0.3"))
                .unwrap(),
            dec_str("0.6")
        );
        assert_eq!(
            round_price_up_to_tick(dec_str("0.8999999999999999999999999999"), dec_str("0.3"))
                .unwrap(),
            dec_str("0.9")
        );
        assert_eq!(
            round_price_up_to_tick(dec_str("0.9"), dec_str("0.3")).unwrap(),
            dec_str("0.9")
        );
    }

    #[test]
    fn negative_fee_maker_rebate_creates_positive_net_edge() {
        let buy_asks = [lvl("100.00", "2")];
        let sell_bids = [lvl("100.00", "2")];
        let rebate_params = MarginalCrossParams {
            buy_fee_bps: dec_str("-2"),
            sell_fee_bps: dec_str("-3"),
            min_net_edge_bps: dec_str("4"),
            take_fraction: Decimal::ONE,
            max_base: dec_str("10"),
            min_base: dec_str("0.1"),
            step_base: dec_str("0.1"),
            buy_tick: dec_str("0.01"),
            sell_tick: dec_str("0.01"),
        };

        let quote = crossable_marginal_depth(
            &buy_asks,
            &sell_bids,
            Decimal::ONE,
            Decimal::ONE,
            &rebate_params,
        )
        .unwrap()
        .expect("rebate should make zero-spread profitable");

        assert_eq!(quote.base_quantity, dec_str("2.0"));
        assert_eq!(quote.buy_vwap, dec_str("100.00"));
        assert_eq!(quote.sell_vwap, dec_str("100.00"));
        let expected_edge = (dec_str("100.03") - dec_str("99.98")) / dec_str("99.98") * BPS;
        assert_eq!(quote.marginal_net_edge_bps, expected_edge);
        assert_eq!(quote.vwap_net_edge_bps, expected_edge);

        let fee_params = MarginalCrossParams {
            buy_fee_bps: dec_str("2"),
            sell_fee_bps: dec_str("3"),
            ..rebate_params
        };
        assert_eq!(
            crossable_marginal_depth(
                &buy_asks,
                &sell_bids,
                Decimal::ONE,
                Decimal::ONE,
                &fee_params,
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn min_base_cutoff_and_empty_or_unprofitable_books_return_none() {
        let buy_asks = [lvl("100.00", "0.05")];
        let sell_bids = [lvl("101.00", "0.50")];
        let params = base_params();
        assert_eq!(
            crossable_marginal_depth(&buy_asks, &sell_bids, Decimal::ONE, Decimal::ONE, &params)
                .unwrap(),
            None
        );

        let sub_step = MarginalCrossParams {
            min_base: Decimal::ZERO,
            take_fraction: dec_str("0.5"),
            step_base: dec_str("0.1"),
            ..params
        };
        assert_eq!(
            crossable_marginal_depth(
                &[lvl("100.00", "0.15")],
                &sell_bids,
                Decimal::ONE,
                Decimal::ONE,
                &sub_step,
            )
            .unwrap(),
            None
        );

        assert_eq!(
            crossable_marginal_depth(&[], &sell_bids, Decimal::ONE, Decimal::ONE, &params).unwrap(),
            None
        );
        assert_eq!(
            crossable_marginal_depth(&buy_asks, &[], Decimal::ONE, Decimal::ONE, &params).unwrap(),
            None
        );
    }

    #[test]
    fn fail_closed_rejects_invalid_books_and_params() {
        let valid_asks = [lvl("100.00", "1"), lvl("100.10", "1")];
        let valid_bids = [lvl("100.50", "1"), lvl("100.40", "1")];
        let valid_params = base_params();

        // Unsorted / duplicate asks
        assert!(
            crossable_marginal_depth(
                &[lvl("100.10", "1"), lvl("100.00", "1")],
                &valid_bids,
                Decimal::ONE,
                Decimal::ONE,
                &valid_params,
            )
            .is_err()
        );
        assert!(
            crossable_marginal_depth(
                &[lvl("100.00", "1"), lvl("100.00", "2")],
                &valid_bids,
                Decimal::ONE,
                Decimal::ONE,
                &valid_params,
            )
            .is_err()
        );

        // Unsorted / duplicate bids
        assert!(
            crossable_marginal_depth(
                &valid_asks,
                &[lvl("100.40", "1"), lvl("100.50", "1")],
                Decimal::ONE,
                Decimal::ONE,
                &valid_params,
            )
            .is_err()
        );
        assert!(
            crossable_marginal_depth(
                &valid_asks,
                &[lvl("100.50", "1"), lvl("100.50", "2")],
                Decimal::ONE,
                Decimal::ONE,
                &valid_params,
            )
            .is_err()
        );

        // Zero / negative prices & contracts
        for bad_level in [
            lvl("0", "1"),
            lvl("-1", "1"),
            lvl("100", "0"),
            lvl("100", "-1"),
        ] {
            assert!(
                crossable_marginal_depth(
                    &[bad_level],
                    &valid_bids,
                    Decimal::ONE,
                    Decimal::ONE,
                    &valid_params,
                )
                .is_err()
            );
            assert!(
                crossable_marginal_depth(
                    &valid_asks,
                    &[bad_level],
                    Decimal::ONE,
                    Decimal::ONE,
                    &valid_params,
                )
                .is_err()
            );
        }

        // Invalid contract multipliers
        for bad_mult in [Decimal::ZERO, dec_str("-1")] {
            assert!(
                crossable_marginal_depth(
                    &valid_asks,
                    &valid_bids,
                    bad_mult,
                    Decimal::ONE,
                    &valid_params,
                )
                .is_err()
            );
            assert!(
                crossable_marginal_depth(
                    &valid_asks,
                    &valid_bids,
                    Decimal::ONE,
                    bad_mult,
                    &valid_params,
                )
                .is_err()
            );
        }

        // Invalid params
        let bad_param_cases = [
            MarginalCrossParams {
                take_fraction: Decimal::ZERO,
                ..valid_params
            },
            MarginalCrossParams {
                take_fraction: dec_str("-0.1"),
                ..valid_params
            },
            MarginalCrossParams {
                take_fraction: dec_str("1.01"),
                ..valid_params
            },
            MarginalCrossParams {
                max_base: Decimal::ZERO,
                ..valid_params
            },
            MarginalCrossParams {
                min_base: dec_str("-0.1"),
                ..valid_params
            },
            MarginalCrossParams {
                min_base: dec_str("10.1"),
                ..valid_params
            },
            MarginalCrossParams {
                step_base: Decimal::ZERO,
                ..valid_params
            },
            MarginalCrossParams {
                buy_tick: Decimal::ZERO,
                ..valid_params
            },
            MarginalCrossParams {
                sell_tick: dec_str("-0.01"),
                ..valid_params
            },
            MarginalCrossParams {
                buy_fee_bps: dec_str("-10000"),
                ..valid_params
            },
        ];
        for bad in bad_param_cases {
            assert!(
                crossable_marginal_depth(
                    &valid_asks,
                    &valid_bids,
                    Decimal::ONE,
                    Decimal::ONE,
                    &bad
                )
                .is_err()
            );
            assert!(crossable_marginal_depth(&[], &[], Decimal::ONE, Decimal::ONE, &bad).is_err());
        }
    }

    #[test]
    fn marginal_cross_serde_preserves_exact_decimals_and_denies_unknown_fields() {
        let params = base_params();
        let json = serde_json::to_string(&params).unwrap();
        let decoded: MarginalCrossParams = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, params);

        let unknown = format!("{},\"extra\":\"1\"}}", json.trim_end_matches('}'));
        assert!(serde_json::from_str::<MarginalCrossParams>(&unknown).is_err());

        let quote = crossable_marginal_depth(
            &[lvl("100.00", "1")],
            &[lvl("100.30", "1")],
            Decimal::ONE,
            Decimal::ONE,
            &params,
        )
        .unwrap()
        .unwrap();
        let quote_json = serde_json::to_string(&quote).unwrap();
        let quote_value: serde_json::Value = serde_json::from_str(&quote_json).unwrap();
        assert_eq!(
            quote_value["base_quantity"]
                .as_str()
                .and_then(|s| s.parse::<Decimal>().ok()),
            Some(quote.base_quantity)
        );
        assert_eq!(
            quote_value["buy_limit_price"]
                .as_str()
                .and_then(|s| s.parse::<Decimal>().ok()),
            Some(quote.buy_limit_price)
        );
        assert_eq!(quote_value["buy_levels_used"].as_u64(), Some(1));
    }
}
