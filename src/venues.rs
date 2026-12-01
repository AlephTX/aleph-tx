//! Venue discovery and validation outside the fixed-size SHM matrix.
use crate::strategy::cross_venue::{QuoteKind, VenueSnapshot};
use crate::strategy::tail_risk::{
    StablecoinPegSample, TailRiskAction, TailRiskConfig, VenueMarginSnapshot, evaluate_tail_risk,
};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

/// Versioned snapshot identifier for audited venue latency, fee, and quota semantics.
pub const VENUE_CAPABILITY_SNAPSHOT_VERSION: &str = "2026-12-01.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAssetScope {
    All,
    Crypto,
    Equity,
}

impl CapabilityAssetScope {
    pub fn matches(self, asset_class: &str) -> bool {
        match self {
            Self::All => matches!(asset_class, "crypto" | "equity"),
            Self::Crypto => asset_class == "crypto",
            Self::Equity => asset_class == "equity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchQuotaSemantics {
    /// Each transaction inside a batch consumes action quota independently (`SendTxBatch` != 1 unit).
    PerTransaction,
    /// Standard venue API rate-limit bucket without per-volume tx-unit replenishment.
    RateLimitedApi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupedOrdersSemantics {
    /// `CreateGroupedOrders` is restricted to conditional OTO/OCO/OTOCO structures, NOT independent two-sided quotes.
    ConditionalAttachedOnly,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledCancelSupport {
    /// Documented in upstream SDK, requires per-network/FFI probe before production reliance.
    SdkDocumentedProbeRequired,
    Supported,
    Unsupported,
}

/// Versioned venue execution capability and fee profile (`OPT-01`).
/// Captures deterministic venue-enforced speed-bumps separately from network RTT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VenueExecutionCapability {
    pub snapshot_version: &'static str,
    pub venue_id: &'static str,
    pub liquidity_domain: &'static str,
    pub settlement_currency: &'static str,
    pub tier: &'static str,
    pub asset_scope: CapabilityAssetScope,
    pub maker_post_only_delay_ms: u64,
    pub non_post_only_limit_delay_ms: u64,
    pub cancel_delay_ms: u64,
    pub modify_delay_ms: u64,
    pub taker_delay_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub maker_fee_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub taker_fee_bps: Decimal,
    pub batch_quota_semantics: BatchQuotaSemantics,
    pub grouped_orders_semantics: GroupedOrdersSemantics,
    pub scheduled_cancel_support: ScheduledCancelSupport,
    /// Audited per-minute create-order limit (`None` when governed by lifetime/volume pools).
    pub max_creates_per_min: Option<u32>,
    /// Audited per-minute cancel-order limit (`None` when governed by lifetime/volume pools).
    pub max_cancels_per_min: Option<u32>,
    /// Audited per-minute REST request (or weighted REST) ceiling (`None` when token-bucketed).
    pub max_rest_requests_per_min: Option<u32>,
    /// Conservative per-minute entry order soft ceiling leaving exit/hedge headroom.
    pub soft_entry_cap_per_min: Option<u32>,
    /// Static cooldown (`ms`) enforced after an HTTP `429` / `405` rate-limit response.
    pub rate_limit_cooldown_ms: Option<u64>,
    /// Per-IP token-bucket capacity for read/REST weight (`None` when not token-bucketed).
    pub ip_bucket_capacity: Option<u32>,
    /// Per-IP token-bucket refill rate in weight units per second.
    pub ip_bucket_refill_per_sec: Option<u32>,
    pub primary_source: &'static str,
}

fn dec(s: &'static str) -> Decimal {
    Decimal::from_str(s).expect("valid static capability decimal")
}

// HIP-3 domains deliberately have no generic audited fee row. Per-asset
// deployerFeeScale/growthMode, collateral and account terms are required; the
// native Hyperliquid base fee is not a verified all-in Entropy/TradeXYZ fee.
// See official fee formula and docs/RESEARCH_DATA_SOURCES.md.
pub fn audited_execution_capabilities() -> Vec<VenueExecutionCapability> {
    use BatchQuotaSemantics::{PerTransaction, RateLimitedApi};
    use CapabilityAssetScope::{All, Crypto, Equity};
    use GroupedOrdersSemantics::ConditionalAttachedOnly;
    use ScheduledCancelSupport::{SdkDocumentedProbeRequired, Supported};
    vec![
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter",
            liquidity_domain: "lighter",
            settlement_currency: "USDC",
            tier: "standard",
            asset_scope: All,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 300,
            cancel_delay_ms: 300,
            modify_delay_ms: 300,
            taker_delay_ms: 300,
            maker_fee_bps: dec("0"),
            taker_fee_bps: dec("0"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // Mainnet-audited Lighter Standard limits: 40 L2Create/60s, 40 L2Cancel/60s
            // (PerTransaction), 60 REST/60s; 30/min soft entry cap reserves 25% headroom.
            max_creates_per_min: Some(40),
            max_cancels_per_min: Some(40),
            max_rest_requests_per_min: Some(60),
            soft_entry_cap_per_min: Some(30),
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/reference/account-types",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter",
            liquidity_domain: "lighter",
            settlement_currency: "USDC",
            tier: "plus",
            asset_scope: All,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 300,
            cancel_delay_ms: 300,
            modify_delay_ms: 300,
            taker_delay_ms: 300,
            maker_fee_bps: dec("0.50"),
            taker_fee_bps: dec("0.50"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // 0-stake sendTx baseline (4,000/min); weighted REST bucket (24,000/min).
            max_creates_per_min: Some(4_000),
            max_cancels_per_min: Some(4_000),
            max_rest_requests_per_min: Some(24_000),
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/reference/account-types",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter",
            liquidity_domain: "lighter",
            settlement_currency: "USDC",
            tier: "premium",
            asset_scope: All,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 140,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 140,
            maker_fee_bps: dec("0.4"),
            taker_fee_bps: dec("2.8"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // 0-stake sendTx baseline (4,000/min); weighted REST bucket (24,000/min).
            max_creates_per_min: Some(4_000),
            max_cancels_per_min: Some(4_000),
            max_rest_requests_per_min: Some(24_000),
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/reference/account-types",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter_robinhood",
            liquidity_domain: "lighter:robinhood",
            settlement_currency: "USDG",
            tier: "standard",
            asset_scope: All,
            maker_post_only_delay_ms: 200,
            non_post_only_limit_delay_ms: 300,
            cancel_delay_ms: 200,
            modify_delay_ms: 200,
            taker_delay_ms: 300,
            maker_fee_bps: dec("0"),
            taker_fee_bps: dec("0"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // Mainnet-audited Lighter-RH Standard limits: 40 L2Create/60s, 40 L2Cancel/60s
            // (PerTransaction), 60 REST/60s; 30/min soft entry cap reserves 25% headroom.
            max_creates_per_min: Some(40),
            max_cancels_per_min: Some(40),
            max_rest_requests_per_min: Some(60),
            soft_entry_cap_per_min: Some(30),
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/robinhood-chain/overview",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter_robinhood",
            liquidity_domain: "lighter:robinhood",
            settlement_currency: "USDG",
            tier: "plus",
            asset_scope: All,
            maker_post_only_delay_ms: 200,
            non_post_only_limit_delay_ms: 300,
            cancel_delay_ms: 200,
            modify_delay_ms: 200,
            taker_delay_ms: 300,
            maker_fee_bps: dec("1.50"),
            taker_fee_bps: dec("1.50"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // 0-stake sendTx baseline (4,000/min); weighted REST bucket (24,000/min).
            max_creates_per_min: Some(4_000),
            max_cancels_per_min: Some(4_000),
            max_rest_requests_per_min: Some(24_000),
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/robinhood-chain/overview",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "lighter_robinhood",
            liquidity_domain: "lighter:robinhood",
            settlement_currency: "USDG",
            tier: "premium",
            asset_scope: All,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 200,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            // Base RH Premium (<$1M 14d volume): 1.20/3.50 bps and 200ms taker delay,
            // scaling to 0.84/2.45 bps and 150ms above $500M (never mainnet 0.4/2.8 bps).
            taker_delay_ms: 200,
            maker_fee_bps: dec("1.20"),
            taker_fee_bps: dec("3.50"),
            batch_quota_semantics: PerTransaction,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: SdkDocumentedProbeRequired,
            // 0-stake sendTx baseline (4,000/min); weighted REST bucket (24,000/min).
            max_creates_per_min: Some(4_000),
            max_cancels_per_min: Some(4_000),
            max_rest_requests_per_min: Some(24_000),
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: Some(60_000),
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://docs.lighter.xyz/developers/robinhood-chain/overview",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "arcus",
            liquidity_domain: "arcus",
            settlement_currency: "USDG",
            tier: "level_0",
            asset_scope: Crypto,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 0,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 0,
            maker_fee_bps: dec("1.50"),
            taker_fee_bps: dec("4.50"),
            batch_quota_semantics: RateLimitedApi,
            grouped_orders_semantics: GroupedOrdersSemantics::Unsupported,
            scheduled_cancel_support: Supported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: None,
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: Some(1_500),
            ip_bucket_refill_per_sec: Some(25),
            primary_source: "arcus_v1_feetiers_20261117.json#sha256=0d608aa1",
        },
        // Default Arcus RWA schedule (0.00 / 2.25 bps); markets with hasCustomFeeSchedule=true
        // (e.g. ANT-USD at 0.00 / 1.12 bps) require per-market lookup via /v1/markets/feeSchedules.
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "arcus",
            liquidity_domain: "arcus",
            settlement_currency: "USDG",
            tier: "level_0",
            asset_scope: Equity,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 0,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 0,
            maker_fee_bps: dec("0.00"),
            taker_fee_bps: dec("2.25"),
            batch_quota_semantics: RateLimitedApi,
            grouped_orders_semantics: GroupedOrdersSemantics::Unsupported,
            scheduled_cancel_support: Supported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: None,
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: Some(1_500),
            ip_bucket_refill_per_sec: Some(25),
            primary_source: "arcus_v1_feetiers_20261117.json#sha256=0d608aa1",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "arcus",
            liquidity_domain: "arcus",
            settlement_currency: "USDG",
            tier: "level_4",
            asset_scope: Crypto,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 0,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 0,
            maker_fee_bps: dec("0.00"),
            taker_fee_bps: dec("2.30"),
            batch_quota_semantics: RateLimitedApi,
            grouped_orders_semantics: GroupedOrdersSemantics::Unsupported,
            scheduled_cancel_support: Supported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: None,
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: Some(1_500),
            ip_bucket_refill_per_sec: Some(25),
            primary_source: "arcus_v1_feetiers_20261117.json#sha256=0d608aa1",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "arcus",
            liquidity_domain: "arcus",
            settlement_currency: "USDG",
            tier: "level_4",
            asset_scope: Equity,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 0,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 0,
            maker_fee_bps: dec("0.00"),
            taker_fee_bps: dec("1.15"),
            batch_quota_semantics: RateLimitedApi,
            grouped_orders_semantics: GroupedOrdersSemantics::Unsupported,
            scheduled_cancel_support: Supported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: None,
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: Some(1_500),
            ip_bucket_refill_per_sec: Some(25),
            primary_source: "arcus_v1_feetiers_20261117.json#sha256=0d608aa1",
        },
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: "hyperliquid",
            liquidity_domain: "hyperliquid:core",
            settlement_currency: "USDC",
            tier: "base",
            asset_scope: All,
            maker_post_only_delay_ms: 0,
            non_post_only_limit_delay_ms: 0,
            cancel_delay_ms: 0,
            modify_delay_ms: 0,
            taker_delay_ms: 0,
            maker_fee_bps: dec("1.50"),
            taker_fee_bps: dec("4.50"),
            batch_quota_semantics: RateLimitedApi,
            grouped_orders_semantics: ConditionalAttachedOnly,
            scheduled_cancel_support: Supported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: Some(1_200),
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees",
        },
    ]
}

/// Audit readiness status for a venue's execution capability and fee schedule (`OPT-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAuditStatus {
    Audited,
    AccountEvidenceRequired,
}

/// Onboarding capability profile across all configured or onboarded venues (`OPT-01`).
/// Unaudited venues remain explicit rather than defaulting unknown fees or delays to zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VenueOnboardingProfile {
    pub venue_id: &'static str,
    pub liquidity_domain: &'static str,
    pub settlement_currency: &'static str,
    pub audit_status: CapabilityAuditStatus,
    pub missing_evidence: &'static str,
}

/// Returns the onboarding capability catalog for all 12 configured or onboarded venues (`OPT-01`).
pub fn audited_onboarding_profiles() -> Vec<VenueOnboardingProfile> {
    use CapabilityAuditStatus::{AccountEvidenceRequired, Audited};
    vec![
        VenueOnboardingProfile {
            venue_id: "lighter",
            liquidity_domain: "lighter",
            settlement_currency: "USDC",
            audit_status: Audited,
            missing_evidence: "",
        },
        VenueOnboardingProfile {
            venue_id: "lighter_robinhood",
            liquidity_domain: "lighter:robinhood",
            settlement_currency: "USDG",
            audit_status: Audited,
            missing_evidence: "",
        },
        VenueOnboardingProfile {
            venue_id: "arcus",
            liquidity_domain: "arcus",
            settlement_currency: "USDG",
            audit_status: Audited,
            missing_evidence: "",
        },
        VenueOnboardingProfile {
            venue_id: "hyperliquid",
            liquidity_domain: "hyperliquid:core",
            settlement_currency: "USDC",
            audit_status: Audited,
            missing_evidence: "",
        },
        VenueOnboardingProfile {
            venue_id: "trade_xyz",
            liquidity_domain: "hyperliquid:xyz",
            settlement_currency: "USDC",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "per-asset HIP-3 deployerFeeScale, growthMode, collateralToken, and fees",
        },
        VenueOnboardingProfile {
            venue_id: "entropy",
            liquidity_domain: "hyperliquid:io",
            settlement_currency: "USDC",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "per-asset HIP-3 deployerFeeScale, growthMode, and account fee tier",
        },
        VenueOnboardingProfile {
            venue_id: "backpack",
            liquidity_domain: "backpack",
            settlement_currency: "USDC",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "account fee tier, speed-bump/cancel-quota, and settled funding terms",
        },
        VenueOnboardingProfile {
            venue_id: "extended",
            liquidity_domain: "extended",
            settlement_currency: "USDC",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "account fee/rebate tier, speed-bump/quota, and execution gateway audit",
        },
        VenueOnboardingProfile {
            venue_id: "bulk",
            liquidity_domain: "bulk",
            settlement_currency: "USDC",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "account fee tier, precision/time units, trade queue, and funding terms",
        },
        VenueOnboardingProfile {
            venue_id: "okx",
            liquidity_domain: "okx",
            settlement_currency: "USDT",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "account VIP/fee tier, rate/cancel-quota, latency, and USDT contract",
        },
        VenueOnboardingProfile {
            venue_id: "binance",
            liquidity_domain: "binance",
            settlement_currency: "USDT",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "account VIP/fee tier, USD-M quota, execution gateway, and latency",
        },
        VenueOnboardingProfile {
            venue_id: "coinbase",
            liquidity_domain: "coinbase",
            settlement_currency: "USD",
            audit_status: AccountEvidenceRequired,
            missing_evidence: "reference-only spot ticker; account fee, gateway, and settlement audit",
        },
    ]
}

const ASYMMETRIC_TAKER_DELAY_MS: u64 = 100;
const CONCURRENT_MAX_TAKER_DELAY_MS: u64 = 20;
pub const MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS: f64 = 30.0;
pub const MAX_CROSS_STABLECOIN_DEPEG_HALT_BPS: f64 = 75.0;
pub const MIN_CROSS_STABLECOIN_PEG_SOURCES: usize = 2;

/// Latency-driven execution topology for a two-leg cross-venue strategy (`ARB-IMP-07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "topology", rename_all = "snake_case")]
pub enum ExecutionTopology {
    MakerFirst { maker_leg: usize, hedge_leg: usize },
    SlowLegFirst { first_leg: usize, second_leg: usize },
    ConcurrentProtectedIoc,
}

fn select_execution_topology_by_latency(
    leg_a: &VenueExecutionCapability,
    leg_b: &VenueExecutionCapability,
    dual_taker_required: bool,
) -> Result<ExecutionTopology> {
    let a_delay = leg_a.taker_delay_ms;
    let b_delay = leg_b.taker_delay_ms;
    let (slower_idx, faster_idx, slower_delay, faster_delay) = if a_delay >= b_delay {
        (0, 1, a_delay, b_delay)
    } else {
        (1, 0, b_delay, a_delay)
    };

    if dual_taker_required {
        if slower_delay <= CONCURRENT_MAX_TAKER_DELAY_MS {
            return Ok(ExecutionTopology::ConcurrentProtectedIoc);
        }
        if slower_delay > faster_delay && faster_delay <= CONCURRENT_MAX_TAKER_DELAY_MS {
            return Ok(ExecutionTopology::SlowLegFirst {
                first_leg: slower_idx,
                second_leg: faster_idx,
            });
        }
        bail!(
            "no fast hedge leg available for dual-taker execution ({} taker_delay={}ms, {} taker_delay={}ms)",
            leg_a.venue_id,
            a_delay,
            leg_b.venue_id,
            b_delay
        );
    }

    if slower_delay >= ASYMMETRIC_TAKER_DELAY_MS {
        if faster_delay < ASYMMETRIC_TAKER_DELAY_MS {
            return Ok(ExecutionTopology::MakerFirst {
                maker_leg: slower_idx,
                hedge_leg: faster_idx,
            });
        }
        bail!(
            "no fast hedge leg available ({} taker_delay={}ms, {} taker_delay={}ms)",
            leg_a.venue_id,
            a_delay,
            leg_b.venue_id,
            b_delay
        );
    }

    if slower_delay <= CONCURRENT_MAX_TAKER_DELAY_MS {
        if leg_a.maker_fee_bps < leg_b.maker_fee_bps {
            return Ok(ExecutionTopology::MakerFirst {
                maker_leg: 0,
                hedge_leg: 1,
            });
        }
        if leg_b.maker_fee_bps < leg_a.maker_fee_bps {
            return Ok(ExecutionTopology::MakerFirst {
                maker_leg: 1,
                hedge_leg: 0,
            });
        }
        return Ok(ExecutionTopology::ConcurrentProtectedIoc);
    }

    Ok(ExecutionTopology::MakerFirst {
        maker_leg: slower_idx,
        hedge_leg: faster_idx,
    })
}

/// Selects a causal execution topology from venue speed-bump and settlement contracts.
/// Rejects identical liquidity domains, mismatched settlement assets (`USDC` vs `USDG`),
/// and dual-slow pairs with no fast IOC hedge leg.
pub fn select_execution_topology(
    leg_a: &VenueExecutionCapability,
    leg_b: &VenueExecutionCapability,
    dual_taker_required: bool,
) -> Result<ExecutionTopology> {
    ensure!(
        leg_a.settlement_currency == leg_b.settlement_currency,
        "settlement currency mismatch ({} != {}): cross-stablecoin hedge requires explicit FX ledger",
        leg_a.settlement_currency,
        leg_b.settlement_currency
    );
    ensure!(
        leg_a.liquidity_domain != leg_b.liquidity_domain,
        "legs share liquidity domain {}",
        leg_a.liquidity_domain
    );
    select_execution_topology_by_latency(leg_a, leg_b, dual_taker_required)
}

/// Explicit opt-in policy authorizing cross-stablecoin hedges (e.g. `USDC` vs `USDG`)
/// only when bounded by strict multi-source depeg circuit breakers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossStablecoinHedgePolicy {
    pub allowed_pairs: Vec<(String, String)>,
    pub tail_risk: TailRiskConfig,
    pub min_fresh_peg_sources_per_asset: usize,
}

impl Default for CrossStablecoinHedgePolicy {
    fn default() -> Self {
        Self {
            allowed_pairs: Vec::new(),
            tail_risk: TailRiskConfig::default(),
            min_fresh_peg_sources_per_asset: MIN_CROSS_STABLECOIN_PEG_SOURCES,
        }
    }
}

fn normalize_currency_code(raw: &str) -> String {
    raw.trim().to_ascii_uppercase()
}

fn canonical_currency_pair(a: &str, b: &str) -> (String, String) {
    let na = normalize_currency_code(a);
    let nb = normalize_currency_code(b);
    if na <= nb { (na, nb) } else { (nb, na) }
}

impl CrossStablecoinHedgePolicy {
    pub fn validate(&self) -> Result<()> {
        self.tail_risk.validate()?;
        ensure!(
            self.tail_risk.depeg_reduce_only_bps <= MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS,
            "cross-stablecoin depeg_reduce_only_bps ({}) exceeds max {} bps",
            self.tail_risk.depeg_reduce_only_bps,
            MAX_CROSS_STABLECOIN_DEPEG_REDUCE_ONLY_BPS
        );
        ensure!(
            self.tail_risk.depeg_halt_bps <= MAX_CROSS_STABLECOIN_DEPEG_HALT_BPS,
            "cross-stablecoin depeg_halt_bps ({}) exceeds max {} bps",
            self.tail_risk.depeg_halt_bps,
            MAX_CROSS_STABLECOIN_DEPEG_HALT_BPS
        );
        ensure!(
            self.min_fresh_peg_sources_per_asset >= MIN_CROSS_STABLECOIN_PEG_SOURCES,
            "min_fresh_peg_sources_per_asset must be >= {}",
            MIN_CROSS_STABLECOIN_PEG_SOURCES
        );
        for (idx, (a, b)) in self.allowed_pairs.iter().enumerate() {
            let na = normalize_currency_code(a);
            let nb = normalize_currency_code(b);
            ensure!(
                !na.is_empty() && !nb.is_empty() && na != nb,
                "allowed_pairs[{idx}] must name two distinct non-empty settlement currencies"
            );
        }
        Ok(())
    }

    pub fn allows_pair(&self, a: &str, b: &str) -> bool {
        let target = canonical_currency_pair(a, b);
        self.allowed_pairs
            .iter()
            .any(|(x, y)| canonical_currency_pair(x, y) == target)
    }
}

/// Combined topology and cross-stablecoin tail-risk supervisory verdict.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrossStablecoinTopologyEvaluation {
    pub topology: ExecutionTopology,
    pub action: TailRiskAction,
    pub reasons: Vec<String>,
    pub max_depeg_bps: f64,
}

impl CrossStablecoinTopologyEvaluation {
    pub fn allows_new_entry(&self) -> bool {
        self.action == TailRiskAction::Normal
    }
}

/// Selects a cross-venue topology while allowing explicitly whitelisted cross-stablecoin pairs
/// only under fresh multi-source peg quorum and bounded depeg / venue-health circuit breakers.
pub fn select_execution_topology_with_policy(
    leg_a: &VenueExecutionCapability,
    leg_b: &VenueExecutionCapability,
    dual_taker_required: bool,
    now_ms: u64,
    venues: &[VenueMarginSnapshot],
    pegs: &[StablecoinPegSample],
    policy: &CrossStablecoinHedgePolicy,
) -> Result<CrossStablecoinTopologyEvaluation> {
    policy.validate()?;
    ensure!(
        leg_a.liquidity_domain != leg_b.liquidity_domain,
        "legs share liquidity domain {}",
        leg_a.liquidity_domain
    );

    let asset_a = normalize_currency_code(leg_a.settlement_currency);
    let asset_b = normalize_currency_code(leg_b.settlement_currency);
    let cross_stablecoin = asset_a != asset_b;
    if cross_stablecoin {
        ensure!(
            policy.allows_pair(&asset_a, &asset_b),
            "settlement currency mismatch ({} != {}) is not authorized by CrossStablecoinHedgePolicy",
            leg_a.settlement_currency,
            leg_b.settlement_currency
        );
    }

    let topology = select_execution_topology_by_latency(leg_a, leg_b, dual_taker_required)?;
    let assessment = evaluate_tail_risk(now_ms, venues, pegs, &policy.tail_risk)?;
    let mut action = assessment.action;
    let mut reasons: BTreeSet<String> = assessment.reasons.into_iter().collect();

    if cross_stablecoin {
        let future_limit_ms = now_ms.saturating_add(policy.tail_risk.max_future_skew_ms);
        for asset in [asset_a, asset_b] {
            let fresh_sources = pegs
                .iter()
                .filter(|sample| {
                    normalize_currency_code(&sample.asset) == asset
                        && sample.available_at_ms <= future_limit_ms
                        && now_ms.saturating_sub(sample.available_at_ms)
                            <= policy.tail_risk.max_peg_age_ms
                })
                .count();
            if fresh_sources < policy.min_fresh_peg_sources_per_asset {
                action = action.max(TailRiskAction::ReduceOnly);
                reasons.insert(format!("insufficient_peg_quorum:{asset}"));
            }
        }
    }

    Ok(CrossStablecoinTopologyEvaluation {
        topology,
        action,
        reasons: reasons.into_iter().collect(),
        max_depeg_bps: assessment.max_depeg_bps,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderSupport {
    ExistingGateway,
    RestClient,
    SignedRequests,
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketDataSupport {
    LimitOrderBook,
    Indicative,
}

#[derive(Debug, Clone, Serialize)]
pub struct Venue {
    pub id: String,
    pub liquidity_domain: String,
    pub risk_domain: String,
    pub hyperliquid_dex: Option<String>,
    pub order_support: OrderSupport,
    pub market_data: MarketDataSupport,
}

impl Venue {
    pub fn has_order_book(&self) -> bool {
        self.market_data == MarketDataSupport::LimitOrderBook
    }
}

#[derive(Debug)]
pub struct VenueRegistry(BTreeMap<String, Venue>);

impl Default for VenueRegistry {
    fn default() -> Self {
        use MarketDataSupport::*;
        use OrderSupport::*;
        Self(
            [
                (
                    "lighter",
                    "lighter",
                    "lighter",
                    None,
                    ExistingGateway,
                    LimitOrderBook,
                ),
                (
                    "lighter_robinhood",
                    "lighter:robinhood",
                    "lighter",
                    None,
                    ExistingGateway,
                    LimitOrderBook,
                ),
                (
                    "hyperliquid",
                    "hyperliquid:core",
                    "hyperliquid",
                    Some(""),
                    RestClient,
                    LimitOrderBook,
                ),
                (
                    "entropy",
                    "hyperliquid:io",
                    "hyperliquid",
                    Some("io"),
                    RestClient,
                    LimitOrderBook,
                ),
                (
                    "trade_xyz",
                    "hyperliquid:xyz",
                    "hyperliquid",
                    Some("xyz"),
                    RestClient,
                    LimitOrderBook,
                ),
                ("arcus", "arcus", "arcus", None, RestClient, LimitOrderBook),
                (
                    "backpack",
                    "backpack",
                    "backpack",
                    None,
                    ReadOnly,
                    LimitOrderBook,
                ),
                ("bulk", "bulk", "bulk", None, ReadOnly, LimitOrderBook),
                (
                    "extended",
                    "extended",
                    "extended",
                    None,
                    ReadOnly,
                    LimitOrderBook,
                ),
                (
                    "variational",
                    "variational",
                    "variational",
                    None,
                    ReadOnly,
                    Indicative,
                ),
            ]
            .into_iter()
            .map(|(id, liquidity, risk, dex, order_support, market_data)| {
                (
                    id.into(),
                    Venue {
                        id: id.into(),
                        liquidity_domain: liquidity.into(),
                        risk_domain: risk.into(),
                        hyperliquid_dex: dex.map(str::to_owned),
                        order_support,
                        market_data,
                    },
                )
            })
            .collect(),
        )
    }
}

impl VenueRegistry {
    pub fn get(&self, id: &str) -> Result<&Venue> {
        self.0
            .get(id)
            .with_context(|| format!("Unregistered venue {id}"))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Venue> {
        self.0.values()
    }

    /// Register another verified HIP-3 namespace without allocating a SHM slot.
    /// Aliases resolve to the same liquidity domain as the original book.
    pub fn register_hip3(&mut self, id: &str, dex: &str) -> Result<()> {
        let valid = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        ensure!(
            valid(id) && valid(dex) && dex != "core",
            "Invalid venue or deployer name"
        );
        ensure!(!self.0.contains_key(id), "Venue {id} is already registered");
        self.0.insert(
            id.into(),
            Venue {
                id: id.into(),
                liquidity_domain: format!("hyperliquid:{dex}"),
                risk_domain: "hyperliquid".into(),
                hyperliquid_dex: Some(dex.into()),
                order_support: OrderSupport::RestClient,
                market_data: MarketDataSupport::LimitOrderBook,
            },
        );
        Ok(())
    }

    pub fn validate_snapshot(&self, snapshot: &VenueSnapshot) -> Result<&Venue> {
        let venue = self.get(&snapshot.venue)?;
        ensure!(
            snapshot.liquidity_domain == venue.liquidity_domain,
            "Liquidity domain for {} must be {}",
            venue.id,
            venue.liquidity_domain
        );
        if !venue.has_order_book() {
            ensure!(
                snapshot.quote_kind == QuoteKind::Indicative,
                "{} only publishes indicative quotes",
                venue.id
            );
        }
        Ok(venue)
    }

    /// Resolve the versioned execution capability (`OPT-01`) for `(venue_id, tier, asset_class)`.
    /// Rejects unregistered or unverified venues/tiers rather than defaulting unknown delays or fees to zero.
    pub fn resolve_execution_capability(
        &self,
        venue_id: &str,
        tier: &str,
        asset_class: &str,
    ) -> Result<VenueExecutionCapability> {
        let venue = self.get(venue_id)?;
        ensure!(
            matches!(asset_class, "crypto" | "equity"),
            "Unsupported capability asset_class {asset_class:?} for venue {venue_id}"
        );
        for cap in audited_execution_capabilities() {
            if cap.venue_id == venue.id && cap.tier == tier && cap.asset_scope.matches(asset_class)
            {
                return Ok(cap);
            }
        }
        bail!(
            "Unverified execution capability for venue={venue_id} tier={tier} asset_class={asset_class} (snapshot={VENUE_CAPABILITY_SNAPSHOT_VERSION})"
        )
    }

    /// Return onboarding capability profiles across all 12 configured/onboarded venues (`OPT-01`).
    pub fn onboarding_profiles(&self) -> Vec<VenueOnboardingProfile> {
        audited_onboarding_profiles()
    }

    /// Look up a venue's onboarding profile by canonical ID, known alias,
    /// or registered HIP-3 liquidity domain (`OPT-01`).
    pub fn lookup_onboarding_profile(&self, venue_id: &str) -> Option<VenueOnboardingProfile> {
        let canonical = match venue_id {
            "lighter_core" => "lighter",
            "lighter_rh" | "lighter-robinhood" => "lighter_robinhood",
            "tradexyz" | "trade-xyz" => "trade_xyz",
            other => other,
        };
        let profiles = self.onboarding_profiles();
        if let Some(profile) = profiles.iter().find(|p| p.venue_id == canonical) {
            return Some(profile.clone());
        }
        let venue = self.get(venue_id).ok()?;
        profiles
            .into_iter()
            .find(|p| p.liquidity_domain == venue.liquidity_domain)
    }
}

/// Effective per-asset HIP-3 fee and volume credit terms (`OPT-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Hip3AssetFeeSchedule {
    #[serde(with = "rust_decimal::serde::str")]
    pub effective_maker_fee_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub effective_taker_fee_bps: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub tier_volume_credit_weight: Decimal,
    pub growth_mode_enabled: bool,
}

/// Compute effective HIP-3 fee schedule from native Hyperliquid base fees,
/// deployer fee scale, growth-mode status, and asset disjointness.
///
/// Fails closed if `growth_mode_enabled` is requested for a verified core
/// crypto asset or if `deployer_fee_scale` falls outside `[0, 5]`.
pub fn compute_hip3_execution_fees(
    base_maker_bps: Decimal,
    base_taker_bps: Decimal,
    deployer_fee_scale: Decimal,
    growth_mode_enabled: bool,
    is_verified_core_crypto_asset: bool,
) -> Result<Hip3AssetFeeSchedule> {
    ensure!(
        base_maker_bps >= Decimal::ZERO && base_taker_bps >= Decimal::ZERO,
        "HIP-3 base fees must be nonnegative"
    );
    ensure!(
        deployer_fee_scale >= Decimal::ZERO && deployer_fee_scale <= Decimal::from(5),
        "HIP-3 deployer_fee_scale must lie in [0, 5]"
    );
    ensure!(
        !(growth_mode_enabled && is_verified_core_crypto_asset),
        "HIP-3 growth mode excludes verified core crypto assets"
    );
    // Above a 100% deployer fee scale, the protocol share rises to match the deployer share.
    let scale_factor = if deployer_fee_scale < Decimal::ONE {
        Decimal::ONE + deployer_fee_scale
    } else {
        Decimal::TWO * deployer_fee_scale
    };
    let growth_factor = if growth_mode_enabled {
        dec("0.10")
    } else {
        Decimal::ONE
    };
    Ok(Hip3AssetFeeSchedule {
        effective_maker_fee_bps: (base_maker_bps * scale_factor * growth_factor).normalize(),
        effective_taker_fee_bps: (base_taker_bps * scale_factor * growth_factor).normalize(),
        tier_volume_credit_weight: growth_factor.normalize(),
        growth_mode_enabled,
    })
}

/// Scope of a published WebSocket limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WsLimitScope {
    /// Enforced separately for each socket.
    PerConnection,
    /// One budget per source IP, summed across every connection from that IP and, when
    /// [`VenueTransportProfile::ws_ip_budget_group`] is set, across every venue in the group.
    PerIp,
}

/// A published WebSocket limit together with the scope it is enforced over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WsLimit {
    pub value: u32,
    pub scope: WsLimitScope,
}

impl WsLimit {
    pub const fn per_connection(value: u32) -> Self {
        Self {
            value,
            scope: WsLimitScope::PerConnection,
        }
    }

    pub const fn per_ip(value: u32) -> Self {
        Self {
            value,
            scope: WsLimitScope::PerIp,
        }
    }
}

/// Transport, WS lifecycle, rate-limit, and client-order-ID profile for a venue (§2.1).
///
/// Values are the venue's published limits at `primary_source`, not measured headroom.
/// Per-IP limits are shared by every process on the host, so a budget guard must be keyed by
/// [`Self::ws_ip_budget_group`] (or `venue_id` when `None`), never by connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct VenueTransportProfile {
    pub venue_id: &'static str,
    pub ws_endpoint: Option<&'static str>,
    pub ws_testnet_endpoint: Option<&'static str>,
    pub supports_ws_write: bool,
    pub supports_modify_order: bool,
    /// Same vocabulary as [`VenueExecutionCapability::scheduled_cancel_support`]. The
    /// registries agree except where the pinned capability snapshot predates the venue docs
    /// (listed and checked by test).
    pub scheduled_cancel: ScheduledCancelSupport,
    pub supports_disconnect_cancel: bool,
    pub has_private_ws_stream: bool,
    /// Venues that draw from one shared per-IP WS budget (e.g. Hyperliquid core and its HIP-3
    /// dexes on the same API host). `None` means the venue has its own budget.
    pub ws_ip_budget_group: Option<&'static str>,
    pub ws_max_inflight_posts: Option<WsLimit>,
    pub ws_max_subs_per_conn: Option<u32>,
    pub ws_max_subs_per_ip: Option<u32>,
    pub ws_max_connections_per_ip: Option<u32>,
    pub ws_max_new_connections_per_min_per_ip: Option<u32>,
    /// Client-to-server messages per minute per IP (each venue documents what is exempt).
    pub ws_max_client_msgs_per_min_per_ip: Option<u32>,
    pub ws_max_conn_age_secs: Option<u64>,
    pub ws_proactive_reconnect_secs: Option<u64>,
    /// Client keepalive interval chosen by this codebase; must stay below
    /// `ws_server_idle_close_secs` when both are set.
    pub ws_idle_ping_interval_secs: Option<u64>,
    /// The venue closes a connection after this many seconds without the documented
    /// client traffic.
    pub ws_server_idle_close_secs: Option<u64>,
    pub ip_read_bucket_cap: Option<u32>,
    pub ip_read_refill_per_sec: Option<u32>,
    /// REST requests per rolling minute for the venue's Standard account tier only. Higher
    /// tiers use weighted budgets that this profile does not model.
    pub standard_tier_req_per_min_cap: Option<u32>,
    /// Static cooldown after a firewall rate-limit hit. API-server cooldowns are
    /// weight-dependent and not represented here.
    pub firewall_cooldown_ms: Option<u64>,
    /// Sustained WS trading actions per second (actions inside submitted transactions, not
    /// messages), with the scope the venue enforces it over.
    pub ws_trading_actions_per_sec: Option<WsLimit>,
    /// Token-bucket burst capacity for WS trading actions.
    pub ws_trading_action_burst: Option<WsLimit>,
    /// REST request weight per rolling minute per account, shared by all API keys and
    /// subaccounts of the account.
    pub rest_account_weight_per_min_cap: Option<u32>,
    /// REST requests per minute per source IP across all endpoints, public included.
    pub rest_ip_req_per_min_cap: Option<u32>,
    /// Lower per-IP budget shared by the venue's history endpoints:
    /// `rest_history_ip_req_cap` requests per `rest_history_window_secs`.
    pub rest_history_ip_req_cap: Option<u32>,
    pub rest_history_window_secs: Option<u64>,
    pub client_id_scheme: &'static str,
    pub primary_source: &'static str,
}

const HL_RATE_LIMITS_SOURCE: &str = "https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits";

/// Hyperliquid core and HIP-3 dexes served by `api.hyperliquid.xyz` share one per-IP budget:
/// 10 connections, 30 new connections/min, 1000 subscriptions, 2000 messages/min and 100
/// simultaneous inflight posts "across all websocket connections".
const fn hyperliquid_family_profile(
    venue_id: &'static str,
    ws_testnet_endpoint: Option<&'static str>,
) -> VenueTransportProfile {
    VenueTransportProfile {
        venue_id,
        ws_endpoint: Some("wss://api.hyperliquid.xyz/ws"),
        ws_testnet_endpoint,
        supports_ws_write: true,
        supports_modify_order: true,
        scheduled_cancel: ScheduledCancelSupport::Supported,
        supports_disconnect_cancel: false,
        has_private_ws_stream: true,
        ws_ip_budget_group: Some("hyperliquid_api"),
        ws_max_inflight_posts: Some(WsLimit::per_ip(100)),
        ws_max_subs_per_conn: None,
        ws_max_subs_per_ip: Some(1_000),
        ws_max_connections_per_ip: Some(10),
        ws_max_new_connections_per_min_per_ip: Some(30),
        ws_max_client_msgs_per_min_per_ip: Some(2_000),
        ws_max_conn_age_secs: None,
        ws_proactive_reconnect_secs: None,
        ws_idle_ping_interval_secs: Some(45),
        ws_server_idle_close_secs: Some(60),
        ip_read_bucket_cap: None,
        ip_read_refill_per_sec: None,
        standard_tier_req_per_min_cap: None,
        firewall_cooldown_ms: None,
        ws_trading_actions_per_sec: None,
        ws_trading_action_burst: None,
        rest_account_weight_per_min_cap: None,
        rest_ip_req_per_min_cap: None,
        rest_history_ip_req_cap: None,
        rest_history_window_secs: None,
        client_id_scheme: "128-bit hex cloid (0x{epoch:016x}{seq:016x})",
        primary_source: HL_RATE_LIMITS_SOURCE,
    }
}

/// Audited transport profiles for Arcus, Hyperliquid (plus HIP-3 peers), Lighter, Bulk, and Backpack.
pub fn audited_transport_profiles() -> Vec<VenueTransportProfile> {
    vec![
        // https://docs.arcus.xyz/api-reference/rate-limits.md ("WebSocket limits") and
        // websocket.md ("Dead man's switch (scheduleCancel)"; "No cancel-on-disconnect").
        VenueTransportProfile {
            venue_id: "arcus",
            ws_endpoint: Some("wss://api.arcus.xyz/v1/ws"),
            ws_testnet_endpoint: Some("wss://api.testnet.arcus.xyz/v1/ws"),
            supports_ws_write: true,
            supports_modify_order: true,
            scheduled_cancel: ScheduledCancelSupport::Supported,
            supports_disconnect_cancel: false,
            has_private_ws_stream: true,
            ws_ip_budget_group: None,
            ws_max_inflight_posts: Some(WsLimit::per_connection(50)),
            ws_max_subs_per_conn: Some(100),
            ws_max_subs_per_ip: Some(1_000),
            ws_max_connections_per_ip: Some(50),
            ws_max_new_connections_per_min_per_ip: Some(50),
            ws_max_client_msgs_per_min_per_ip: Some(1_000),
            ws_max_conn_age_secs: Some(86_400),
            ws_proactive_reconnect_secs: Some(82_800),
            ws_idle_ping_interval_secs: None,
            ws_server_idle_close_secs: None,
            ip_read_bucket_cap: Some(1_500),
            ip_read_refill_per_sec: Some(25),
            standard_tier_req_per_min_cap: None,
            firewall_cooldown_ms: None,
            ws_trading_actions_per_sec: None,
            ws_trading_action_burst: None,
            rest_account_weight_per_min_cap: None,
            rest_ip_req_per_min_cap: None,
            rest_history_ip_req_cap: None,
            rest_history_window_secs: None,
            client_id_scheme: "1..=36 ASCII (a-{epoch:04x}-{seq:012x})",
            primary_source: "https://docs.arcus.xyz/api-reference/rate-limits.md",
        },
        hyperliquid_family_profile("hyperliquid", Some("wss://api.hyperliquid-testnet.xyz/ws")),
        // HIP-3 peers: no testnet deployment of these specific dexes is documented.
        hyperliquid_family_profile("trade_xyz", None),
        hyperliquid_family_profile("entropy", None),
        // https://docs.lighter.xyz/developers/reference/rate-limits.md (Lighter tab) and
        // https://docs.lighter.xyz/api/websocket.md ("Keepalive Requirements": a client frame
        // at least every 2 minutes). Scheduled cancel-all is cancel-all TIF `1` per
        // https://docs.lighter.xyz/developers/integration-guides/signing-transactions.md,
        // not yet probed on this stack.
        VenueTransportProfile {
            venue_id: "lighter",
            ws_endpoint: Some("wss://mainnet.zklighter.elliot.ai/stream"),
            ws_testnet_endpoint: Some("wss://api.testnet.lighter.xyz/stream"),
            supports_ws_write: true,
            supports_modify_order: true,
            scheduled_cancel: ScheduledCancelSupport::SdkDocumentedProbeRequired,
            supports_disconnect_cancel: false,
            has_private_ws_stream: true,
            ws_ip_budget_group: None,
            // Unauthenticated limits; sendTx/sendTxBatch are not counted in inflight or
            // messages/min.
            ws_max_inflight_posts: Some(WsLimit::per_ip(50)),
            ws_max_subs_per_conn: Some(1_000),
            ws_max_subs_per_ip: Some(1_000),
            ws_max_connections_per_ip: Some(50),
            ws_max_new_connections_per_min_per_ip: None,
            ws_max_client_msgs_per_min_per_ip: Some(200),
            ws_max_conn_age_secs: None,
            ws_proactive_reconnect_secs: None,
            ws_idle_ping_interval_secs: Some(60),
            ws_server_idle_close_secs: Some(120),
            ip_read_bucket_cap: None,
            ip_read_refill_per_sec: None,
            standard_tier_req_per_min_cap: Some(60),
            firewall_cooldown_ms: Some(60_000),
            ws_trading_actions_per_sec: None,
            ws_trading_action_burst: None,
            rest_account_weight_per_min_cap: None,
            rest_ip_req_per_min_cap: None,
            rest_history_ip_req_cap: None,
            rest_history_window_secs: None,
            client_id_scheme: "startup-ms counter 1..=(1<<48)-1",
            primary_source: "https://docs.lighter.xyz/developers/reference/rate-limits.md",
        },
        // Same pages, "Lighter on Robinhood Chain" tab, plus
        // https://docs.lighter.xyz/developers/robinhood-chain/overview.md for endpoints.
        VenueTransportProfile {
            venue_id: "lighter_robinhood",
            ws_endpoint: Some("wss://api.rh.lighter.xyz/stream"),
            ws_testnet_endpoint: Some("wss://api.rh-testnet.lighter.xyz/stream"),
            supports_ws_write: true,
            supports_modify_order: true,
            scheduled_cancel: ScheduledCancelSupport::SdkDocumentedProbeRequired,
            supports_disconnect_cancel: false,
            has_private_ws_stream: true,
            ws_ip_budget_group: None,
            ws_max_inflight_posts: Some(WsLimit::per_ip(50)),
            ws_max_subs_per_conn: Some(500),
            ws_max_subs_per_ip: Some(5_000),
            ws_max_connections_per_ip: Some(255),
            ws_max_new_connections_per_min_per_ip: None,
            ws_max_client_msgs_per_min_per_ip: Some(200),
            ws_max_conn_age_secs: None,
            ws_proactive_reconnect_secs: None,
            ws_idle_ping_interval_secs: Some(60),
            ws_server_idle_close_secs: Some(120),
            ip_read_bucket_cap: None,
            ip_read_refill_per_sec: None,
            standard_tier_req_per_min_cap: Some(60),
            firewall_cooldown_ms: Some(60_000),
            ws_trading_actions_per_sec: None,
            ws_trading_action_burst: None,
            rest_account_weight_per_min_cap: None,
            rest_ip_req_per_min_cap: None,
            rest_history_ip_req_cap: None,
            rest_history_window_secs: None,
            client_id_scheme: "startup-ms counter 1..=(1<<48)-1",
            primary_source: "https://docs.lighter.xyz/developers/reference/rate-limits.md",
        },
        // https://docs.bulk.trade/api-reference/rate-limits.md ("WebSocket"): 15 concurrent
        // connections and 45 new connection attempts/minute per IP; trading actions 32/s
        // with a 96-action burst per connection. Server pings every 30 s, pong within 10 s.
        // WS writes: https://docs.bulk.trade/api-reference/ws-trading.md ("Post Request
        // Format": orders and other actions use the `post` method). This repository has
        // no BULK writer yet; the pinned capability row keeps the venue `ReadOnly` here.
        VenueTransportProfile {
            venue_id: "bulk",
            ws_endpoint: Some("wss://mainnet-ws1.bulk.trade"),
            ws_testnet_endpoint: Some("wss://exchange-ws1.bulk.trade"),
            supports_ws_write: true,
            supports_modify_order: false,
            scheduled_cancel: ScheduledCancelSupport::Unsupported,
            supports_disconnect_cancel: false,
            has_private_ws_stream: true,
            ws_ip_budget_group: None,
            ws_max_inflight_posts: None,
            ws_max_subs_per_conn: None,
            ws_max_subs_per_ip: None,
            ws_max_connections_per_ip: Some(15),
            ws_max_new_connections_per_min_per_ip: Some(45),
            ws_max_client_msgs_per_min_per_ip: None,
            ws_max_conn_age_secs: None,
            ws_proactive_reconnect_secs: None,
            ws_idle_ping_interval_secs: None,
            ws_server_idle_close_secs: None,
            ip_read_bucket_cap: None,
            ip_read_refill_per_sec: None,
            standard_tier_req_per_min_cap: None,
            firewall_cooldown_ms: None,
            ws_trading_actions_per_sec: Some(WsLimit::per_connection(32)),
            ws_trading_action_burst: Some(WsLimit::per_connection(96)),
            rest_account_weight_per_min_cap: None,
            rest_ip_req_per_min_cap: None,
            rest_history_ip_req_cap: None,
            rest_history_window_secs: None,
            client_id_scheme: "read_only",
            primary_source: "https://docs.bulk.trade/api-reference/rate-limits.md",
        },
        // https://docs.backpack.exchange ("Keeping the connection alive": server Ping every
        // 60 s; closes after 120 s with no Ping or Pong from the client). No published WS
        // connection or subscription limits. REST ("Rate limits"): 1,000 request weight per
        // minute per account (shared by all API keys and subaccounts), 2,000 requests per
        // minute per IP across all endpoints, and 60 requests per 2 minutes per IP shared by
        // the order, fill and trade history endpoints. A request over a limit gets a 429.
        VenueTransportProfile {
            venue_id: "backpack",
            ws_endpoint: Some("wss://ws.backpack.exchange"),
            ws_testnet_endpoint: None,
            supports_ws_write: false,
            supports_modify_order: false,
            scheduled_cancel: ScheduledCancelSupport::Unsupported,
            supports_disconnect_cancel: false,
            has_private_ws_stream: true,
            ws_ip_budget_group: None,
            ws_max_inflight_posts: None,
            ws_max_subs_per_conn: None,
            ws_max_subs_per_ip: None,
            ws_max_connections_per_ip: None,
            ws_max_new_connections_per_min_per_ip: None,
            ws_max_client_msgs_per_min_per_ip: None,
            ws_max_conn_age_secs: None,
            ws_proactive_reconnect_secs: None,
            ws_idle_ping_interval_secs: Some(20),
            ws_server_idle_close_secs: Some(120),
            ip_read_bucket_cap: None,
            ip_read_refill_per_sec: None,
            standard_tier_req_per_min_cap: None,
            firewall_cooldown_ms: None,
            ws_trading_actions_per_sec: None,
            ws_trading_action_burst: None,
            rest_account_weight_per_min_cap: Some(1_000),
            rest_ip_req_per_min_cap: Some(2_000),
            rest_history_ip_req_cap: Some(60),
            rest_history_window_secs: Some(120),
            client_id_scheme: "uint32 clientId",
            primary_source: "https://docs.backpack.exchange",
        },
    ]
}

/// Look up a venue's transport profile by canonical ID or known alias.
pub fn lookup_venue_transport_profile(venue_id: &str) -> Option<VenueTransportProfile> {
    let canonical = match venue_id {
        "lighter_core" | "lighter-core" => "lighter",
        "lighter_rh" | "lighter-robinhood" => "lighter_robinhood",
        "hl" => "hyperliquid",
        "tradexyz" | "trade-xyz" | "xyz" => "trade_xyz",
        "io" => "entropy",
        "bp" => "backpack",
        other => other,
    };
    audited_transport_profiles()
        .into_iter()
        .find(|profile| profile.venue_id == canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::cross_venue::tests::market;

    #[test]
    fn hip3_aliases_share_books_but_core_has_a_distinct_book() {
        let mut registry = VenueRegistry::default();
        registry.register_hip3("entropy-alias", "io").unwrap();
        let alias = registry.get("entropy-alias").unwrap();
        let entropy = registry.get("entropy").unwrap();
        let core = registry.get("hyperliquid").unwrap();
        assert_eq!(alias.liquidity_domain, entropy.liquidity_domain);
        assert_ne!(core.liquidity_domain, entropy.liquidity_domain);
        assert_eq!(core.risk_domain, entropy.risk_domain);
        assert!(registry.register_hip3("lighter", "io").is_err());
    }

    #[test]
    fn readonly_and_liquidity_domain_cannot_be_overridden_by_replay() {
        let registry = VenueRegistry::default();
        let mut snapshot = market("variational", 99.0, 100.0);
        snapshot.liquidity_domain = "variational".into();
        assert!(registry.validate_snapshot(&snapshot).is_err());
        snapshot.quote_kind = QuoteKind::Indicative;
        assert!(registry.validate_snapshot(&snapshot).is_ok());
        snapshot.liquidity_domain = "independent".into();
        assert!(registry.validate_snapshot(&snapshot).is_err());
    }

    #[test]
    fn execution_capability_separates_lighter_core_and_robinhood_and_rejects_unverified() {
        let registry = VenueRegistry::default();
        let core_std = registry
            .resolve_execution_capability("lighter", "standard", "crypto")
            .unwrap();
        let rh_std = registry
            .resolve_execution_capability("lighter_robinhood", "standard", "equity")
            .unwrap();
        assert_eq!(core_std.settlement_currency, "USDC");
        assert_eq!(rh_std.settlement_currency, "USDG");
        assert_eq!(core_std.maker_post_only_delay_ms, 0);
        assert_eq!(rh_std.maker_post_only_delay_ms, 200);
        assert_eq!(core_std.cancel_delay_ms, 300);
        assert_eq!(rh_std.cancel_delay_ms, 200);

        let core_prem = registry
            .resolve_execution_capability("lighter", "premium", "crypto")
            .unwrap();
        let rh_prem = registry
            .resolve_execution_capability("lighter_robinhood", "premium", "equity")
            .unwrap();
        assert_eq!(core_prem.taker_delay_ms, 140);
        assert_eq!(core_prem.maker_fee_bps, dec("0.4"));
        assert_eq!(core_prem.taker_fee_bps, dec("2.8"));
        assert_eq!(rh_prem.taker_delay_ms, 200);
        assert_eq!(rh_prem.maker_fee_bps, dec("1.20"));
        assert_eq!(rh_prem.taker_fee_bps, dec("3.50"));
        assert_ne!(rh_prem.maker_fee_bps, core_prem.maker_fee_bps);
        assert_ne!(rh_prem.taker_fee_bps, core_prem.taker_fee_bps);

        let core_plus = registry
            .resolve_execution_capability("lighter", "plus", "crypto")
            .unwrap();
        let rh_plus = registry
            .resolve_execution_capability("lighter_robinhood", "plus", "equity")
            .unwrap();
        assert_eq!(core_plus.maker_post_only_delay_ms, 0);
        assert_eq!(core_plus.cancel_delay_ms, 300);
        assert_eq!(core_plus.taker_delay_ms, 300);
        assert_eq!(core_plus.maker_fee_bps, dec("0.50"));
        assert_eq!(core_plus.taker_fee_bps, dec("0.50"));
        assert_eq!(rh_plus.maker_post_only_delay_ms, 200);
        assert_eq!(rh_plus.cancel_delay_ms, 200);
        assert_eq!(rh_plus.taker_delay_ms, 300);
        assert_eq!(rh_plus.maker_fee_bps, dec("1.50"));
        assert_eq!(rh_plus.taker_fee_bps, dec("1.50"));
        assert_eq!(
            core_prem.batch_quota_semantics,
            BatchQuotaSemantics::PerTransaction
        );
        assert_eq!(
            core_prem.grouped_orders_semantics,
            GroupedOrdersSemantics::ConditionalAttachedOnly
        );

        let arcus_crypto = registry
            .resolve_execution_capability("arcus", "level_0", "crypto")
            .unwrap();
        let arcus_rwa = registry
            .resolve_execution_capability("arcus", "level_0", "equity")
            .unwrap();
        assert_eq!(arcus_crypto.settlement_currency, "USDG");
        assert_eq!(arcus_rwa.settlement_currency, "USDG");
        assert_eq!(arcus_crypto.maker_fee_bps, dec("1.50"));
        assert_eq!(arcus_crypto.taker_fee_bps, dec("4.50"));
        assert_eq!(arcus_rwa.maker_fee_bps, dec("0.00"));
        assert_eq!(arcus_rwa.taker_fee_bps, dec("2.25"));

        // Level 4 (Platinum) per the public /v1/feetiers (230 ppm) and per-market
        // /v1/markets (RWA custom schedule 115 ppm) snapshots, sha256=0d608aa1.
        let arcus_crypto_l4 = registry
            .resolve_execution_capability("arcus", "level_4", "crypto")
            .unwrap();
        let arcus_rwa_l4 = registry
            .resolve_execution_capability("arcus", "level_4", "equity")
            .unwrap();
        assert_eq!(arcus_crypto_l4.settlement_currency, "USDG");
        assert_eq!(arcus_rwa_l4.settlement_currency, "USDG");
        assert_eq!(arcus_crypto_l4.maker_fee_bps, dec("0.00"));
        assert_eq!(arcus_crypto_l4.taker_fee_bps, dec("2.30"));
        assert_eq!(arcus_rwa_l4.maker_fee_bps, dec("0.00"));
        assert_eq!(arcus_rwa_l4.taker_fee_bps, dec("1.15"));

        // Data discovery remains supported, but HIP-3 execution economics need
        // asset-specific evidence instead of inheriting native perp base fees.
        for venue in ["entropy", "trade_xyz"] {
            assert!(registry.get(venue).is_ok());
            for asset_class in ["crypto", "equity"] {
                assert!(
                    registry
                        .resolve_execution_capability(venue, "base", asset_class)
                        .is_err()
                );
            }
        }

        // Unverified or read-only venues fail closed rather than defaulting to zero delay/fee.
        assert!(
            registry
                .resolve_execution_capability("edgex", "standard", "crypto")
                .is_err()
        );
        assert!(
            registry
                .resolve_execution_capability("bulk", "base", "crypto")
                .is_err()
        );
        assert!(
            registry
                .resolve_execution_capability("lighter", "unknown_tier", "crypto")
                .is_err()
        );
    }

    #[test]
    fn hip3_execution_fees_enforce_growth_mode_cuts_and_core_crypto_disjointness() {
        let base_maker = dec("1.50");
        let base_taker = dec("4.50");
        let regular =
            compute_hip3_execution_fees(base_maker, base_taker, Decimal::ONE, false, false)
                .unwrap();
        assert_eq!(regular.effective_maker_fee_bps, dec("3"));
        assert_eq!(regular.effective_taker_fee_bps, dec("9"));
        assert_eq!(regular.tier_volume_credit_weight, Decimal::ONE);

        let high_scale =
            compute_hip3_execution_fees(base_maker, base_taker, dec("2"), false, false).unwrap();
        assert_eq!(high_scale.effective_maker_fee_bps, dec("6"));
        assert_eq!(high_scale.effective_taker_fee_bps, dec("18"));

        let growth =
            compute_hip3_execution_fees(base_maker, base_taker, Decimal::ONE, true, false).unwrap();
        assert_eq!(growth.effective_maker_fee_bps, dec("0.3"));
        assert_eq!(growth.effective_taker_fee_bps, dec("0.9"));
        assert_eq!(growth.tier_volume_credit_weight, dec("0.1"));

        // Core crypto asset disjointness fails closed under HIP-3 growth mode.
        assert!(
            compute_hip3_execution_fees(base_maker, base_taker, Decimal::ONE, true, true).is_err()
        );
        assert!(
            compute_hip3_execution_fees(base_maker, base_taker, dec("-0.1"), false, false).is_err()
        );
    }

    #[test]
    fn execution_topology_router_respects_speed_bumps_fees_and_settlement_domains() {
        let registry = VenueRegistry::default();
        let core_std = registry
            .resolve_execution_capability("lighter", "standard", "equity")
            .unwrap();
        let rh_std = registry
            .resolve_execution_capability("lighter_robinhood", "standard", "equity")
            .unwrap();
        let arcus_eq = registry
            .resolve_execution_capability("arcus", "level_0", "equity")
            .unwrap();
        let hl_base = registry
            .resolve_execution_capability("hyperliquid", "base", "crypto")
            .unwrap();

        // Lighter RH (USDG, 300ms taker, 200ms post-only) <-> Arcus Equity (USDG, 0ms) is same-currency.
        assert_eq!(
            select_execution_topology(&rh_std, &arcus_eq, false).unwrap(),
            ExecutionTopology::MakerFirst {
                maker_leg: 0,
                hedge_leg: 1
            }
        );
        // Dual taker across Lighter RH (300ms) vs Arcus Equity (0ms) enforces SlowLegFirst.
        assert_eq!(
            select_execution_topology(&rh_std, &arcus_eq, true).unwrap(),
            ExecutionTopology::SlowLegFirst {
                first_leg: 0,
                second_leg: 1
            }
        );
        // Core Standard (USDC, 300ms taker, 0ms PostOnly) <-> HL Base (USDC, 0ms) is same-currency.
        assert_eq!(
            select_execution_topology(&core_std, &hl_base, false).unwrap(),
            ExecutionTopology::MakerFirst {
                maker_leg: 0,
                hedge_leg: 1
            }
        );
        assert_eq!(
            select_execution_topology(&core_std, &hl_base, true).unwrap(),
            ExecutionTopology::SlowLegFirst {
                first_leg: 0,
                second_leg: 1
            }
        );
        // Fast <-> Fast same-currency routes MakerFirst onto lower maker fee leg (Arcus USDG 0bp vs same-currency peer).
        let fast_usdg_peer = VenueExecutionCapability {
            venue_id: "fast_usdg_peer",
            liquidity_domain: "fast_usdg_peer",
            settlement_currency: "USDG",
            ..hl_base
        };
        assert_eq!(
            select_execution_topology(&arcus_eq, &fast_usdg_peer, false).unwrap(),
            ExecutionTopology::MakerFirst {
                maker_leg: 0,
                hedge_leg: 1
            }
        );
        assert_eq!(
            select_execution_topology(&arcus_eq, &fast_usdg_peer, true).unwrap(),
            ExecutionTopology::ConcurrentProtectedIoc
        );
        // Cross-settlement (USDC vs USDG) fails closed without explicit CrossStablecoinHedgePolicy
        assert!(select_execution_topology(&core_std, &rh_std, false).is_err());
        assert!(select_execution_topology(&core_std, &arcus_eq, false).is_err());
        assert!(select_execution_topology(&arcus_eq, &hl_base, false).is_err());
        // Dual-slow fails closed without a fast hedge leg
        let core_slow = VenueExecutionCapability {
            venue_id: "lighter_b",
            liquidity_domain: "lighter_b",
            settlement_currency: "USDG",
            ..core_std
        };
        assert!(select_execution_topology(&core_slow, &rh_std, false).is_err());
        // Same liquidity domain fails closed
        assert!(select_execution_topology(&core_std, &core_std, false).is_err());
    }

    #[test]
    fn onboarding_profiles_cover_all_twelve_venues_and_fail_closed_unverified_capabilities() {
        let mut registry = VenueRegistry::default();
        let profiles = registry.onboarding_profiles();
        assert_eq!(profiles.len(), 12);

        let expected = [
            ("lighter", "lighter", "USDC", CapabilityAuditStatus::Audited),
            (
                "lighter_robinhood",
                "lighter:robinhood",
                "USDG",
                CapabilityAuditStatus::Audited,
            ),
            ("arcus", "arcus", "USDG", CapabilityAuditStatus::Audited),
            (
                "hyperliquid",
                "hyperliquid:core",
                "USDC",
                CapabilityAuditStatus::Audited,
            ),
            (
                "trade_xyz",
                "hyperliquid:xyz",
                "USDC",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "entropy",
                "hyperliquid:io",
                "USDC",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "backpack",
                "backpack",
                "USDC",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "extended",
                "extended",
                "USDC",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "bulk",
                "bulk",
                "USDC",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "okx",
                "okx",
                "USDT",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "binance",
                "binance",
                "USDT",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
            (
                "coinbase",
                "coinbase",
                "USD",
                CapabilityAuditStatus::AccountEvidenceRequired,
            ),
        ];

        let audited_caps = audited_execution_capabilities();
        for (venue_id, domain, currency, status) in expected {
            let profile = registry
                .lookup_onboarding_profile(venue_id)
                .expect("expected onboarding profile");
            assert_eq!(profile.venue_id, venue_id);
            assert_eq!(profile.liquidity_domain, domain);
            assert_eq!(profile.settlement_currency, currency);
            assert_eq!(profile.audit_status, status);
            match status {
                CapabilityAuditStatus::Audited => {
                    assert!(profile.missing_evidence.is_empty());
                    assert!(audited_caps.iter().any(|cap| cap.venue_id == venue_id));
                }
                CapabilityAuditStatus::AccountEvidenceRequired => {
                    assert!(!profile.missing_evidence.is_empty());
                    assert!(!audited_caps.iter().any(|cap| cap.venue_id == venue_id));
                }
            }
        }

        // Canonical aliases and registered HIP-3 aliases resolve; unknown venues stay None.
        registry.register_hip3("entropy-alias", "io").unwrap();
        let resolved = |id| {
            registry
                .lookup_onboarding_profile(id)
                .map(|profile| profile.venue_id)
        };
        assert_eq!(resolved("lighter_core"), Some("lighter"));
        assert_eq!(resolved("lighter_rh"), Some("lighter_robinhood"));
        assert_eq!(resolved("lighter-robinhood"), Some("lighter_robinhood"));
        assert_eq!(resolved("tradexyz"), Some("trade_xyz"));
        assert_eq!(resolved("trade-xyz"), Some("trade_xyz"));
        assert_eq!(resolved("entropy-alias"), Some("entropy"));
        assert_eq!(resolved("edgex"), None);
        assert_eq!(resolved("variational"), None);

        // Newly onboarded and unverified venues still fail closed on execution capability lookup.
        for venue in [
            "trade_xyz",
            "entropy",
            "backpack",
            "extended",
            "bulk",
            "okx",
            "binance",
            "coinbase",
        ] {
            for tier in ["base", "standard"] {
                for asset_class in ["crypto", "equity"] {
                    assert!(
                        registry
                            .resolve_execution_capability(venue, tier, asset_class)
                            .is_err(),
                        "{venue}/{tier}/{asset_class} unexpectedly resolved capability"
                    );
                }
            }
        }

        assert_eq!(
            serde_json::to_string(&CapabilityAuditStatus::AccountEvidenceRequired).unwrap(),
            "\"account_evidence_required\""
        );
    }

    #[test]
    fn cross_stablecoin_policy_enforces_explicit_pair_quorum_depeg_breaker_and_fast_hedge_leg() {
        use crate::strategy::tail_risk::AdlRiskLevel;

        let registry = VenueRegistry::default();
        let core_std = registry
            .resolve_execution_capability("lighter", "standard", "equity")
            .unwrap();
        let rh_std = registry
            .resolve_execution_capability("lighter_robinhood", "standard", "equity")
            .unwrap();
        let arcus_eq = registry
            .resolve_execution_capability("arcus", "level_0", "equity")
            .unwrap();

        let now_ms = 1_795_200_000_000_u64;
        let venues = [
            VenueMarginSnapshot {
                venue: "lighter".into(),
                collateral_asset: "USDC".into(),
                equity_usd: 1_000.0,
                margin_used_usd: 200.0,
                liquidation_distance_bps: Some(1_000.0),
                adl_level: AdlRiskLevel::Low,
            },
            VenueMarginSnapshot {
                venue: "arcus".into(),
                collateral_asset: "USDG".into(),
                equity_usd: 1_000.0,
                margin_used_usd: 200.0,
                liquidation_distance_bps: Some(1_000.0),
                adl_level: AdlRiskLevel::Low,
            },
        ];
        let peg = |asset: &str, price_usd: f64, at_ms: u64| StablecoinPegSample {
            asset: asset.into(),
            price_usd,
            available_at_ms: at_ms,
        };
        let healthy_pegs = [
            peg("USDC", 1.0001, now_ms - 1_000),
            peg("USDC", 0.9999, now_ms - 500),
            peg("USDG", 1.0002, now_ms - 1_000),
            peg("USDG", 0.9998, now_ms - 500),
        ];
        let policy = CrossStablecoinHedgePolicy {
            allowed_pairs: vec![("USDG".into(), "USDC".into())],
            tail_risk: TailRiskConfig::default(),
            min_fresh_peg_sources_per_asset: 2,
        };

        // 1. Unauthorized pair (e.g. USDG/USDT) rejected fail-closed.
        let mut usdt_leg = arcus_eq.clone();
        usdt_leg.settlement_currency = "USDT";
        assert!(
            select_execution_topology_with_policy(
                &rh_std,
                &usdt_leg,
                false,
                now_ms,
                &venues,
                &healthy_pegs,
                &policy,
            )
            .is_err()
        );

        // 2. Weak thresholds or insufficient quorum rejected in policy validation.
        let mut loose_ro = policy.clone();
        loose_ro.tail_risk.depeg_reduce_only_bps = 35.0;
        assert!(
            select_execution_topology_with_policy(
                &core_std,
                &arcus_eq,
                false,
                now_ms,
                &venues,
                &healthy_pegs,
                &loose_ro,
            )
            .is_err()
        );
        let mut loose_halt = policy.clone();
        loose_halt.tail_risk.depeg_halt_bps = 80.0;
        assert!(
            select_execution_topology_with_policy(
                &core_std,
                &arcus_eq,
                false,
                now_ms,
                &venues,
                &healthy_pegs,
                &loose_halt,
            )
            .is_err()
        );
        let mut single_source = policy.clone();
        single_source.min_fresh_peg_sources_per_asset = 1;
        assert!(
            select_execution_topology_with_policy(
                &core_std,
                &arcus_eq,
                false,
                now_ms,
                &venues,
                &healthy_pegs,
                &single_source,
            )
            .is_err()
        );

        // 3. Dual-slow Core (300ms) <-> RH (300ms) STILL fails closed even when cross-stablecoin authorized.
        assert!(
            select_execution_topology_with_policy(
                &core_std,
                &rh_std,
                false,
                now_ms,
                &venues,
                &healthy_pegs,
                &policy,
            )
            .is_err()
        );

        // 4. Core (USDC, 300ms taker, 0ms PostOnly) <-> Arcus (USDG, 0ms) resolves MakerFirst and checks quorum + depeg.
        let one_usdg_source = [
            peg("USDC", 1.0, now_ms - 500),
            peg("USDC", 1.0, now_ms - 100),
            peg("USDG", 1.0, now_ms - 500),
        ];
        let quorum_eval = select_execution_topology_with_policy(
            &core_std,
            &arcus_eq,
            false,
            now_ms,
            &venues,
            &one_usdg_source,
            &policy,
        )
        .unwrap();
        assert_eq!(
            quorum_eval.topology,
            ExecutionTopology::MakerFirst {
                maker_leg: 0,
                hedge_leg: 1,
            }
        );
        assert_eq!(quorum_eval.action, TailRiskAction::ReduceOnly);
        assert!(!quorum_eval.allows_new_entry());
        assert!(
            quorum_eval
                .reasons
                .contains(&"insufficient_peg_quorum:USDG".to_string())
        );

        // Healthy dual-source quorum opens entries.
        let ok_eval = select_execution_topology_with_policy(
            &core_std,
            &arcus_eq,
            false,
            now_ms,
            &venues,
            &healthy_pegs,
            &policy,
        )
        .unwrap();
        assert_eq!(ok_eval.action, TailRiskAction::Normal);
        assert!(ok_eval.allows_new_entry());

        // 32 bps USDG depeg escalates to ReduceOnly.
        let mild_depeg = [
            peg("USDC", 1.0, now_ms - 500),
            peg("USDC", 1.0, now_ms - 100),
            peg("USDG", 0.9968, now_ms - 500),
            peg("USDG", 1.0, now_ms - 100),
        ];
        let ro_eval = select_execution_topology_with_policy(
            &core_std,
            &arcus_eq,
            false,
            now_ms,
            &venues,
            &mild_depeg,
            &policy,
        )
        .unwrap();
        assert_eq!(ro_eval.action, TailRiskAction::ReduceOnly);
        assert!(!ro_eval.allows_new_entry());
        assert!(
            ro_eval
                .reasons
                .contains(&"stablecoin_depeg_reduce_only:USDG".to_string())
        );

        // 80 bps USDG depeg escalates to HaltAndFlatten.
        let severe_depeg = [
            peg("USDC", 1.0, now_ms - 500),
            peg("USDC", 1.0, now_ms - 100),
            peg("USDG", 0.9920, now_ms - 500),
            peg("USDG", 0.9999, now_ms - 100),
        ];
        let halt_eval = select_execution_topology_with_policy(
            &core_std,
            &arcus_eq,
            false,
            now_ms,
            &venues,
            &severe_depeg,
            &policy,
        )
        .unwrap();
        assert_eq!(halt_eval.action, TailRiskAction::HaltAndFlatten);
        assert!(
            halt_eval
                .reasons
                .contains(&"stablecoin_depeg_halt:USDG".to_string())
        );

        // 5. RH (USDG) <-> Arcus (USDG) is same-currency and succeeds without cross-stablecoin pair authorization.
        let same_ccy_venues = [
            VenueMarginSnapshot {
                venue: "lighter_robinhood".into(),
                collateral_asset: "USDG".into(),
                equity_usd: 1_000.0,
                margin_used_usd: 200.0,
                liquidation_distance_bps: Some(1_000.0),
                adl_level: AdlRiskLevel::Low,
            },
            VenueMarginSnapshot {
                venue: "arcus".into(),
                collateral_asset: "USDG".into(),
                equity_usd: 1_000.0,
                margin_used_usd: 200.0,
                liquidation_distance_bps: Some(1_000.0),
                adl_level: AdlRiskLevel::Low,
            },
        ];
        let same_ccy_pegs = [
            peg("USDG", 1.0, now_ms - 500),
            peg("USDG", 1.0, now_ms - 100),
        ];
        let same_ccy_eval = select_execution_topology_with_policy(
            &rh_std,
            &arcus_eq,
            false,
            now_ms,
            &same_ccy_venues,
            &same_ccy_pegs,
            &CrossStablecoinHedgePolicy::default(),
        )
        .unwrap();
        assert_eq!(same_ccy_eval.action, TailRiskAction::Normal);
        assert!(same_ccy_eval.allows_new_entry());
    }

    #[test]
    fn transport_profiles_cover_eight_venues_and_aliases() {
        let profiles = audited_transport_profiles();
        assert_eq!(profiles.len(), 8);

        let arcus = lookup_venue_transport_profile("arcus").unwrap();
        assert_eq!(arcus.ws_endpoint, Some("wss://api.arcus.xyz/v1/ws"));
        assert_eq!(
            arcus.ws_max_inflight_posts,
            Some(WsLimit::per_connection(50))
        );
        assert_eq!(arcus.scheduled_cancel, ScheduledCancelSupport::Supported);
        assert_eq!(arcus.ws_max_conn_age_secs, Some(86_400));
        assert_eq!(arcus.ws_proactive_reconnect_secs, Some(82_800));
        assert_eq!(arcus.ip_read_bucket_cap, Some(1_500));
        assert_eq!(arcus.ip_read_refill_per_sec, Some(25));
        assert!(!arcus.supports_disconnect_cancel);

        let hl = lookup_venue_transport_profile("hl").unwrap();
        assert_eq!(hl.venue_id, "hyperliquid");
        assert_eq!(hl.ws_max_inflight_posts, Some(WsLimit::per_ip(100)));
        assert_eq!(hl.ws_max_subs_per_ip, Some(1_000));
        assert_eq!(hl.ws_max_subs_per_conn, None);
        assert_eq!(hl.ws_max_connections_per_ip, Some(10));
        assert_eq!(hl.ws_max_client_msgs_per_min_per_ip, Some(2_000));
        assert_eq!(hl.ws_ip_budget_group, Some("hyperliquid_api"));
        assert_eq!(
            hl.ws_testnet_endpoint,
            Some("wss://api.hyperliquid-testnet.xyz/ws")
        );
        assert_eq!(hl.ws_idle_ping_interval_secs, Some(45));

        let core = lookup_venue_transport_profile("lighter_core").unwrap();
        assert_eq!(core.venue_id, "lighter");
        assert_eq!(core.standard_tier_req_per_min_cap, Some(60));
        assert_eq!(core.firewall_cooldown_ms, Some(60_000));
        assert_eq!(core.ws_max_inflight_posts, Some(WsLimit::per_ip(50)));
        assert_eq!(core.ws_max_subs_per_conn, Some(1_000));
        assert_eq!(core.ws_server_idle_close_secs, Some(120));
        assert_eq!(
            core.scheduled_cancel,
            ScheduledCancelSupport::SdkDocumentedProbeRequired
        );

        let rh = lookup_venue_transport_profile("lighter_rh").unwrap();
        assert_eq!(rh.venue_id, "lighter_robinhood");
        assert_eq!(rh.ws_endpoint, Some("wss://api.rh.lighter.xyz/stream"));
        assert_eq!(
            rh.ws_testnet_endpoint,
            Some("wss://api.rh-testnet.lighter.xyz/stream")
        );
        assert_eq!(rh.standard_tier_req_per_min_cap, Some(60));
        assert_eq!(rh.ws_max_subs_per_conn, Some(500));
        assert_eq!(rh.ws_max_inflight_posts, Some(WsLimit::per_ip(50)));

        let bulk = lookup_venue_transport_profile("bulk").unwrap();
        assert_eq!(bulk.ws_endpoint, Some("wss://mainnet-ws1.bulk.trade"));
        assert_eq!(
            bulk.ws_testnet_endpoint,
            Some("wss://exchange-ws1.bulk.trade")
        );
        // ws-trading.md documents `post` order actions over the socket.
        assert!(bulk.supports_ws_write);
        assert!(bulk.has_private_ws_stream);
        assert_eq!(bulk.ws_max_new_connections_per_min_per_ip, Some(45));
        assert_eq!(
            bulk.ws_trading_actions_per_sec,
            Some(WsLimit::per_connection(32))
        );
        assert_eq!(
            bulk.ws_trading_action_burst,
            Some(WsLimit::per_connection(96))
        );

        let backpack = lookup_venue_transport_profile("bp").unwrap();
        assert_eq!(backpack.venue_id, "backpack");
        assert_eq!(backpack.ws_endpoint, Some("wss://ws.backpack.exchange"));
        assert!(!backpack.supports_ws_write);
        assert!(backpack.has_private_ws_stream);
        assert_eq!(backpack.rest_account_weight_per_min_cap, Some(1_000));
        assert_eq!(backpack.rest_ip_req_per_min_cap, Some(2_000));
        assert_eq!(backpack.rest_history_ip_req_cap, Some(60));
        assert_eq!(backpack.rest_history_window_secs, Some(120));

        for (alias, canonical) in [
            ("tradexyz", "trade_xyz"),
            ("trade-xyz", "trade_xyz"),
            ("xyz", "trade_xyz"),
            ("io", "entropy"),
        ] {
            let peer = lookup_venue_transport_profile(alias).unwrap();
            assert_eq!(peer.venue_id, canonical);
            assert_eq!(peer.ws_endpoint, hl.ws_endpoint);
            assert_eq!(peer.supports_ws_write, hl.supports_ws_write);
            assert_eq!(peer.has_private_ws_stream, hl.has_private_ws_stream);
            assert_eq!(peer.ws_max_inflight_posts, hl.ws_max_inflight_posts);
            assert_eq!(peer.ws_ip_budget_group, hl.ws_ip_budget_group);
            assert_eq!(
                peer.ws_idle_ping_interval_secs,
                hl.ws_idle_ping_interval_secs
            );
        }

        assert!(lookup_venue_transport_profile("unknown").is_none());
    }

    #[test]
    fn transport_profiles_are_internally_consistent_and_sourced() {
        for p in audited_transport_profiles() {
            assert!(
                p.primary_source.starts_with("https://"),
                "{} missing primary_source",
                p.venue_id
            );
            if let (Some(ping), Some(idle)) =
                (p.ws_idle_ping_interval_secs, p.ws_server_idle_close_secs)
            {
                assert!(
                    ping < idle,
                    "{}: ping {ping}s >= idle close {idle}s",
                    p.venue_id
                );
            }
            if let (Some(age), Some(roll)) = (p.ws_max_conn_age_secs, p.ws_proactive_reconnect_secs)
            {
                assert!(roll < age, "{}", p.venue_id);
            }
            if let (Some(per_conn), Some(per_ip)) = (p.ws_max_subs_per_conn, p.ws_max_subs_per_ip) {
                assert!(per_conn <= per_ip, "{}", p.venue_id);
            }
            // A trading-action budget implies WS writes, and burst covers the sustained rate.
            if let Some(rate) = p.ws_trading_actions_per_sec {
                assert!(p.supports_ws_write, "{}", p.venue_id);
                let burst = p.ws_trading_action_burst.expect("burst with rate");
                assert_eq!(burst.scope, rate.scope, "{}", p.venue_id);
                assert!(burst.value >= rate.value, "{}", p.venue_id);
            }
            // History cap and window are published together.
            assert_eq!(
                p.rest_history_ip_req_cap.is_some(),
                p.rest_history_window_secs.is_some(),
                "{}",
                p.venue_id
            );
        }
        // Venues sharing a per-IP budget group must publish identical per-IP limits.
        let hl_group: Vec<_> = audited_transport_profiles()
            .into_iter()
            .filter(|p| p.ws_ip_budget_group == Some("hyperliquid_api"))
            .collect();
        assert_eq!(hl_group.len(), 3);
        for p in &hl_group {
            assert_eq!(p.ws_max_subs_per_ip, hl_group[0].ws_max_subs_per_ip);
            assert_eq!(
                p.ws_max_connections_per_ip,
                hl_group[0].ws_max_connections_per_ip
            );
            assert_eq!(p.ws_max_inflight_posts.unwrap().scope, WsLimitScope::PerIp);
        }
    }

    /// The capability table and transport registry agree on `scheduled_cancel_support`
    /// across all audited venues.
    #[test]
    fn scheduled_cancel_agrees_between_capability_and_transport_registries() {
        for cap in audited_execution_capabilities() {
            let profile = lookup_venue_transport_profile(cap.venue_id)
                .unwrap_or_else(|| panic!("no transport profile for {}", cap.venue_id));
            assert_eq!(
                cap.scheduled_cancel_support, profile.scheduled_cancel,
                "scheduled cancel disagreement for {} tier {}",
                cap.venue_id, cap.tier
            );
        }
    }

    #[test]
    fn capability_snapshot_exposes_audited_rate_limits_and_rh_gateway_support() {
        assert_eq!(VENUE_CAPABILITY_SNAPSHOT_VERSION, "2026-12-01.v1");
        let registry = VenueRegistry::default();
        for cap in audited_execution_capabilities() {
            assert_eq!(cap.snapshot_version, VENUE_CAPABILITY_SNAPSHOT_VERSION);
        }

        // Lighter Standard (Core & RH): 40 creates/min, 40 cancels/min, 60 REST/min,
        // 30/min soft entry cap, 60s cooldown, PerTransaction batch semantics.
        for venue in ["lighter", "lighter_robinhood"] {
            let std_cap = registry
                .resolve_execution_capability(venue, "standard", "equity")
                .unwrap();
            assert_eq!(std_cap.max_creates_per_min, Some(40));
            assert_eq!(std_cap.max_cancels_per_min, Some(40));
            assert_eq!(std_cap.max_rest_requests_per_min, Some(60));
            assert_eq!(std_cap.soft_entry_cap_per_min, Some(30));
            assert_eq!(std_cap.rate_limit_cooldown_ms, Some(60_000));
            assert_eq!(std_cap.ip_bucket_capacity, None);
            assert_eq!(std_cap.ip_bucket_refill_per_sec, None);
            assert_eq!(
                std_cap.batch_quota_semantics,
                BatchQuotaSemantics::PerTransaction
            );

            for tier in ["plus", "premium"] {
                let tier_cap = registry
                    .resolve_execution_capability(venue, tier, "crypto")
                    .unwrap();
                assert_eq!(tier_cap.max_creates_per_min, Some(4_000));
                assert_eq!(tier_cap.max_cancels_per_min, Some(4_000));
                assert_eq!(tier_cap.max_rest_requests_per_min, Some(24_000));
                assert_eq!(tier_cap.soft_entry_cap_per_min, None);
                assert_eq!(tier_cap.rate_limit_cooldown_ms, Some(60_000));
                assert_eq!(
                    tier_cap.batch_quota_semantics,
                    BatchQuotaSemantics::PerTransaction
                );
            }
        }

        // Arcus: USDG settlement, IP read bucket 1500 @ 25/s, ScheduledCancel Supported.
        for asset_class in ["crypto", "equity"] {
            for tier in ["level_0", "level_4"] {
                let arcus_cap = registry
                    .resolve_execution_capability("arcus", tier, asset_class)
                    .unwrap();
                assert_eq!(arcus_cap.settlement_currency, "USDG");
                assert_eq!(arcus_cap.ip_bucket_capacity, Some(1_500));
                assert_eq!(arcus_cap.ip_bucket_refill_per_sec, Some(25));
                assert_eq!(
                    arcus_cap.scheduled_cancel_support,
                    ScheduledCancelSupport::Supported
                );
                assert_eq!(arcus_cap.max_creates_per_min, None);
                assert_eq!(arcus_cap.max_cancels_per_min, None);
            }
        }

        // Hyperliquid Core: USDC settlement, 1200 REST weight/min.
        let hl_cap = registry
            .resolve_execution_capability("hyperliquid", "base", "crypto")
            .unwrap();
        assert_eq!(hl_cap.settlement_currency, "USDC");
        assert_eq!(hl_cap.max_rest_requests_per_min, Some(1_200));

        // Lighter Robinhood supports live IOC execution via the Lighter gateway.
        let rh = registry.get("lighter_robinhood").unwrap();
        assert_eq!(rh.order_support, OrderSupport::ExistingGateway);
        assert!(rh.has_order_book());
    }
}
